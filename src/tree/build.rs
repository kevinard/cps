//! Source pinning, single-recipe try builds, full tree builds/publishing, and
//! scratch image verification (`cps tree update-pins | try | build | image`).

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, File},
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use kdl::KdlDocument;
use sha2::{Digest, Sha256};

use crate::{
    build::sandbox::remove_tree,
    kdl_format::{document, worker::read_worker_config},
    model::Version,
    orchestrate::{RepinRequest, build_order, repin_recipes},
    repo::{PackageInput, PublishRequest, publish_packages},
    transport::https_client,
    tree::{
        TreeContext, UNPINNED_DIGEST, acquire_lock, acquire_shared_lock,
        bump::{check_newest_first, resolve_recipe_path},
        copy_dir_all, discover_recipe_files, ensure_keypair, ensure_repository, git_ref_exists,
        git_stdout, kdl_quote, parse_manifest_header, read_current_opt, sha256_file,
        write_file_atomic, write_published_tsv,
    },
};

/// Options for `cps tree build`.
#[derive(Clone, Debug, Default)]
pub(crate) struct TreeBuildOptions {
    pub(crate) keep_going: bool,
    pub(crate) check_reproducible: bool,
    pub(crate) jobs: Option<usize>,
    pub(crate) build_jobs: Option<u32>,
    pub(crate) targets: Vec<String>,
}

/// Summary printed at the end of `cps tree build`.
#[derive(Debug, Default)]
pub(crate) struct TreeBuildReport {
    pub(crate) published: Vec<String>,
    pub(crate) up_to_date: Vec<String>,
    pub(crate) skipped: Vec<String>,
    pub(crate) failed: Vec<String>,
    pub(crate) catalog: Option<String>,
}

/// Download missing upstream sources into `.cache/distfiles` and refresh
/// manifest + source pins for `targets` (or all recipes if empty).
pub(crate) fn update_pins(ctx: &TreeContext, targets: &[PathBuf]) -> Result<()> {
    let distfiles = ctx.distfiles_dir();
    fs::create_dir_all(&distfiles)?;

    let paths: Vec<PathBuf> = if targets.is_empty() {
        vec![ctx.recipes_root()]
    } else {
        targets
            .iter()
            .map(|p| {
                if p.exists() {
                    p.clone()
                } else {
                    let in_root = ctx.root.join(p);
                    if in_root.exists() {
                        in_root
                    } else {
                        ctx.recipes_root().join(p)
                    }
                }
            })
            .collect()
    };

    let order = build_order(&paths)?;
    for warning in &order.warnings {
        eprintln!("cps: {warning}");
    }

    let mut http: Option<(tokio::runtime::Runtime, reqwest::Client)> = None;

    for queued in &order.recipes {
        if queued.recipe.extension().is_some_and(|e| e == "in") {
            continue;
        }
        let dir = queued.recipe.parent().unwrap_or(Path::new("."));
        let sources_sh = dir.join("sources.sh");
        if is_executable(&sources_sh) {
            let status = Command::new(&sources_sh)
                .arg(&distfiles)
                .status()
                .with_context(|| format!("running {}", sources_sh.display()))?;
            ensure!(
                status.success(),
                "{} failed with {status}",
                sources_sh.display()
            );
        }

        let sources = extract_recipe_sources(&queued.recipe)?;
        for (name, urls) in &sources {
            if dir.join(name).is_file() || distfiles.join(name).is_file() {
                continue;
            }
            let mut downloaded = false;
            for url in urls {
                eprintln!("==> downloading {url}");
                let (rt, client) = match &http {
                    Some(pair) => pair,
                    None => {
                        let rt = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .context("creating HTTP runtime")?;
                        let client = https_client()
                            .redirect(reqwest::redirect::Policy::limited(10))
                            .build()
                            .context("building HTTPS client")?;
                        http.insert((rt, client))
                    }
                };
                let part = distfiles.join(format!("{name}.part"));
                if download_https(rt, client, url, &part).is_ok() {
                    fs::rename(&part, distfiles.join(name))?;
                    downloaded = true;
                    break;
                }
                let _ = fs::remove_file(&part);
            }
            ensure!(
                downloaded || dir.join(name).is_file() || distfiles.join(name).is_file(),
                "{}: could not download {name} from any URL",
                queued.recipe.display()
            );
        }
    }

    let repin = repin_recipes(
        &paths,
        &RepinRequest {
            catalogs: Vec::new(),
            trust_roots: Vec::new(),
            manifests: true,
            local_sources: true,
            sources: vec![distfiles],
        },
        true,
    )?;
    for warning in &repin.warnings {
        eprintln!("cps: {warning}");
    }
    for rec in &repin.recipes {
        for change in &rec.changes {
            println!(
                "repinned {} {} {} -> {}",
                rec.recipe.display(),
                change.pin,
                change.from,
                change.to
            );
        }
        if let Some(hash) = &rec.recipe_sha256 {
            println!("recipe {} sha256 {hash}", rec.recipe.display());
        }
    }
    Ok(())
}

/// Build and sign one recipe into `.cache/try/` against live upstream + self
/// catalogs without publishing it.
pub(crate) fn try_build(ctx: &TreeContext, target: &str) -> Result<PathBuf> {
    let target = target.trim_end_matches('/');
    let recipe_file = resolve_recipe_path(ctx, Path::new(target))?;
    let recipe_dir = recipe_file
        .parent()
        .context("recipe has no parent directory")?;
    let rel_dir = recipe_dir
        .strip_prefix(ctx.recipes_root())
        .unwrap_or(Path::new(target))
        .to_string_lossy()
        .into_owned();
    let slug = rel_dir.replace('/', "-");

    let publishers = snapshot_toolchain_publishers(ctx)?;
    let work = ctx.try_dir.join(&slug);
    if work.exists() {
        remove_tree(&work)?;
    }
    fs::create_dir_all(work.join("sources"))?;
    copy_dir_all(recipe_dir, &work.join("recipe"))?;
    let staged_recipe = work.join("recipe/build.kdl");

    pin_toolchain(&staged_recipe, &publishers)?;
    let tc_config = write_toolchain_config(&work.join("toolchain.kdl"), &publishers)?;
    let worker_cfg = resolve_worker_config(ctx, &work)?;

    stage_sources(ctx, recipe_dir, &staged_recipe, &work.join("sources"))?;

    let log_path = work.join("build.log");
    let source_cache = ctx.source_cache_dir();
    fs::create_dir_all(&source_cache)?;
    crate::build::sources::cache_sources(
        &staged_recipe,
        &source_cache,
        crate::build::sources::SourceInput::Fetch {
            local: Some(&work.join("sources")),
        },
    )
    .with_context(|| format!("source fetch failed for {rel_dir}"))?;

    let (builder_key, _) = ensure_keypair(&ctx.keys_dir(), "builder")?;
    let scratch = ScratchGuard::new(ctx.scratch_dir.join(format!("try-{slug}")));
    let bundle_out = work.join("bundle");
    let tree = work.join("tree");
    let keep_tree = ctx.config.keep_trees.contains_key(&rel_dir);
    run_cps_build(
        scratch.path(),
        &tc_config,
        &worker_cfg,
        &source_cache,
        &builder_key,
        &bundle_out,
        keep_tree.then_some(&*tree),
        &staged_recipe,
        &log_path,
        false,
    )
    .with_context(|| {
        print_log_tail(&log_path, 25);
        format!("build failed for {rel_dir}; see {}", log_path.display())
    })?;

    let key = compute_build_key(&staged_recipe, &worker_cfg)?;
    fs::write(work.join("bundle.key"), format!("{key}\n"))?;
    eprintln!("==> built {rel_dir} into {}", bundle_out.display());
    Ok(bundle_out)
}

/// Build and publish all new or changed recipes in dependency order.
pub(crate) fn build_tree(ctx: &TreeContext, opts: &TreeBuildOptions) -> Result<TreeBuildReport> {
    ensure!(
        rustix::process::getuid().as_raw() != 0,
        "cps build refuses to run as root; run this as an ordinary user"
    );

    let max_concurrent = resolve_tree_jobs(opts.jobs)?;
    let explicit_build_jobs = resolve_explicit_build_jobs(opts.build_jobs)?;

    let recipes_root = ctx.recipes_root();
    let discovered = discover_recipe_files(&recipes_root)?;
    if discovered.is_empty() {
        eprintln!("==> no recipes in {} yet", recipes_root.display());
        return Ok(TreeBuildReport::default());
    }

    for up in &ctx.upstreams {
        ensure!(
            up.repo.join("current").is_file() && up.trust_root.is_file(),
            "no {} repository at {} (trust root {}); build upstream first or pass --upstream",
            up.publisher,
            up.repo.display(),
            up.trust_root.display()
        );
    }

    let repo = ctx.repo_dir();
    if let Some(track) = &ctx.track {
        ensure!(
            repo.join("current").is_file(),
            "track {track} has no repository at {}; mint it first with cps tree mint-track",
            repo.display()
        );
    }

    let (builder_key, builder_pub) = ensure_keypair(&ctx.keys_dir(), "builder")?;
    let pub_key = if let Some(external) = &ctx.signing_key_override {
        ensure!(
            external.is_file(),
            "no signing key at {}",
            external.display()
        );
        external.clone()
    } else {
        ensure_keypair(&ctx.keys_dir(), &ctx.config.publisher)?.0
    };

    fs::create_dir_all(ctx.source_cache_dir())?;
    fs::create_dir_all(ctx.bundles_dir())?;
    fs::create_dir_all(ctx.logs_dir())?;
    fs::create_dir_all(ctx.work_dir())?;
    fs::create_dir_all(&ctx.scratch_dir)?;

    let policy_path = repo.join("publish-policy.kdl");
    if ctx.track.is_none() {
        ensure_repository(
            &repo,
            &ctx.config.publisher,
            &pub_key,
            &ctx.publisher_trust_root(),
        )?;
        fs::copy(&builder_pub, repo.join("builder-public.der"))?;
        if !policy_path.is_file() {
            let policy = format!(
                "schema-version 1 kind=\"publish-policy\"\npublisher {} archive-build-inputs=#true require-source-archives=#true {{\n    builder-key \"builder-public.der\"\n}}\n",
                kdl_quote(&ctx.config.publisher)
            );
            write_file_atomic(&policy_path, policy.as_bytes())?;
        }
    }

    let newer_repos = collect_newer_track_repos(ctx)?;

    let track_label = ctx
        .track
        .as_deref()
        .map(|t| format!(" track {t}"))
        .unwrap_or_default();
    let jobs_label = if max_concurrent > 1 {
        format!(" (jobs: {max_concurrent})")
    } else {
        String::new()
    };
    eprintln!(
        "==> building new and changed recipes for {}{track_label}{jobs_label}",
        ctx.config.publisher
    );

    let run_work = stage_recipe_tree(&ctx.work_dir(), &recipes_root)?;
    let work_recipes = run_work.path().join("recipes");
    write_published_tsv(&ctx.state_dir)?;

    let plan = plan_recipes(&work_recipes, &opts.targets, &ctx.config.exclusive_recipes)?;
    ensure!(!plan.is_empty(), "no recipes to build");

    let worker_budget =
        resolve_worker_budget(ctx, run_work.path(), max_concurrent, explicit_build_jobs)?;

    let mut report = run_dag_schedule(
        &plan,
        max_concurrent,
        opts.keep_going,
        |idx| check_recipe_ready(ctx, &plan[idx].recipe, &plan[idx].dir),
        |idx, recipe_sha, slot| {
            build_and_publish_one(
                ctx,
                &plan[idx].recipe,
                &plan[idx].dir,
                &recipe_sha,
                &newer_repos,
                &worker_budget,
                slot,
                &builder_key,
                &builder_pub,
                &pub_key,
                &policy_path,
                opts.check_reproducible,
            )
        },
    );

    report.catalog = read_current_opt(&repo)?;
    Ok(report)
}

/// Copy the recipe tree into a new directory under `work_dir` for one tree
/// build, removed when the returned guard drops. Each build plans, pins and
/// writes its worker configuration there, so builds of different checkouts
/// that share a cache cannot replace each other's recipes mid-run; the
/// publish lock still serializes their publications.
fn stage_recipe_tree(work_dir: &Path, recipes_root: &Path) -> Result<tempfile::TempDir> {
    let run_work = tempfile::Builder::new()
        .prefix("build-")
        .tempdir_in(work_dir)
        .with_context(|| format!("creating a build directory in {}", work_dir.display()))?;
    copy_dir_all(recipes_root, &run_work.path().join("recipes"))?;
    Ok(run_work)
}

#[derive(Clone, Debug)]
struct PlannedRecipe {
    recipe: PathBuf,
    dir: String,
    is_template: bool,
    exclusive: bool,
    deps: Vec<usize>,
    dependents: Vec<usize>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BuildSlot {
    Concurrent,
    Exclusive,
}

enum ReadyCheck<T> {
    UpToDate,
    NeedsBuild(T),
}

struct BuildFailure {
    error: anyhow::Error,
    log_tail: Option<PathBuf>,
}

impl From<anyhow::Error> for BuildFailure {
    fn from(error: anyhow::Error) -> Self {
        Self {
            error,
            log_tail: None,
        }
    }
}

/// Remove a recipe's per-build scratch directory when the build finishes.
struct ScratchGuard(PathBuf);

impl ScratchGuard {
    fn new(path: PathBuf) -> Self {
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Effective worker configuration and per-slot CPU job budgeting for a tree build.
struct WorkerBudget {
    base_config: PathBuf,
    environment: Option<String>,
    concurrent_jobs: Option<u32>,
    exclusive_jobs: Option<u32>,
}

impl WorkerBudget {
    fn jobs_for(&self, slot: BuildSlot) -> Option<u32> {
        match slot {
            BuildSlot::Concurrent => self.concurrent_jobs,
            BuildSlot::Exclusive => self.exclusive_jobs,
        }
    }
}

/// Schedule and execute planned recipes across their dependency DAG.
fn run_dag_schedule<T, C, B>(
    plan: &[PlannedRecipe],
    max_concurrent: usize,
    keep_going: bool,
    mut on_ready_check: C,
    build_worker: B,
) -> TreeBuildReport
where
    T: Send,
    C: FnMut(usize) -> Result<ReadyCheck<T>>,
    B: Fn(usize, T, BuildSlot) -> std::result::Result<(), BuildFailure> + Sync,
{
    struct WorkerDone {
        idx: usize,
        result: std::result::Result<(), BuildFailure>,
    }

    struct PanicGuard {
        idx: usize,
        tx: Option<mpsc::Sender<WorkerDone>>,
    }

    impl PanicGuard {
        fn finish(mut self, result: std::result::Result<(), BuildFailure>) {
            if let Some(tx) = self.tx.take() {
                let _ = tx.send(WorkerDone {
                    idx: self.idx,
                    result,
                });
            }
        }
    }

    impl Drop for PanicGuard {
        fn drop(&mut self) {
            if let Some(tx) = self.tx.take() {
                let _ = tx.send(WorkerDone {
                    idx: self.idx,
                    result: Err(BuildFailure::from(anyhow!("build worker thread panicked"))),
                });
            }
        }
    }

    let n = plan.len();
    let heights = compute_dag_heights(plan);
    let priority = |idx: usize| -> (usize, usize, Reverse<usize>) {
        if max_concurrent <= 1 {
            (0, 0, Reverse(idx))
        } else {
            (heights[idx], plan[idx].dependents.len(), Reverse(idx))
        }
    };

    let mut remaining_deps: Vec<usize> = plan.iter().map(|p| p.deps.len()).collect();
    let mut skipped = vec![false; n];
    let mut newly_ready: BTreeSet<usize> = (0..n).filter(|&i| remaining_deps[i] == 0).collect();
    let mut ready_normal: BTreeMap<(usize, usize, Reverse<usize>), (usize, T)> = BTreeMap::new();
    let mut ready_exclusive: BTreeMap<(usize, usize, Reverse<usize>), (usize, T)> = BTreeMap::new();
    let mut report = TreeBuildReport::default();

    let mut running = 0usize;
    let mut running_exclusive = false;
    let mut aborted = false;

    std::thread::scope(|scope| {
        let (tx, rx) = mpsc::channel::<WorkerDone>();

        let spawn_one = |idx: usize, payload: T, slot: BuildSlot| {
            let guard = PanicGuard {
                idx,
                tx: Some(tx.clone()),
            };
            let worker = &build_worker;
            scope.spawn(move || {
                let result = worker(idx, payload, slot);
                guard.finish(result);
            });
        };

        loop {
            while !aborted {
                let Some(idx) = newly_ready.pop_first() else {
                    break;
                };
                if skipped[idx] {
                    continue;
                }
                if plan[idx].is_template {
                    skipped[idx] = true;
                    report.skipped.push(format!("{} (template)", plan[idx].dir));
                    unblock_dependents(idx, plan, &skipped, &mut remaining_deps, &mut newly_ready);
                    continue;
                }
                match on_ready_check(idx) {
                    Ok(ReadyCheck::UpToDate) => {
                        report.up_to_date.push(plan[idx].dir.clone());
                        unblock_dependents(
                            idx,
                            plan,
                            &skipped,
                            &mut remaining_deps,
                            &mut newly_ready,
                        );
                    }
                    Ok(ReadyCheck::NeedsBuild(payload)) => {
                        let key = priority(idx);
                        if plan[idx].exclusive {
                            ready_exclusive.insert(key, (idx, payload));
                        } else {
                            ready_normal.insert(key, (idx, payload));
                        }
                    }
                    Err(err) => {
                        eprintln!("==> {} failed: {err:#}", plan[idx].dir);
                        report.failed.push(plan[idx].dir.clone());
                        if keep_going {
                            skip_dependents(plan, idx, &mut skipped, &mut report);
                        } else {
                            aborted = true;
                            break;
                        }
                    }
                }
            }

            if !aborted && !running_exclusive {
                if !ready_exclusive.is_empty() {
                    if running == 0
                        && let Some((_, (idx, payload))) = ready_exclusive.pop_last()
                    {
                        running = 1;
                        running_exclusive = true;
                        spawn_one(idx, payload, BuildSlot::Exclusive);
                    }
                } else {
                    while running < max_concurrent {
                        let lone_bottleneck = running == 0 && ready_normal.len() == 1;
                        let Some((_, (idx, payload))) = ready_normal.pop_last() else {
                            break;
                        };
                        let slot = if max_concurrent <= 1 || lone_bottleneck {
                            BuildSlot::Exclusive
                        } else {
                            BuildSlot::Concurrent
                        };
                        running += 1;
                        if lone_bottleneck {
                            running_exclusive = true;
                        }
                        spawn_one(idx, payload, slot);
                    }
                }
            }

            if running == 0 {
                break;
            }

            let done = rx.recv().expect("running worker must send completion");
            running -= 1;
            if running_exclusive {
                running_exclusive = false;
            }
            match done.result {
                Ok(()) => {
                    report.published.push(plan[done.idx].dir.clone());
                    unblock_dependents(
                        done.idx,
                        plan,
                        &skipped,
                        &mut remaining_deps,
                        &mut newly_ready,
                    );
                }
                Err(failure) => {
                    if let Some(log) = &failure.log_tail {
                        print_log_tail(log, 25);
                    }
                    eprintln!("==> {} failed: {:#}", plan[done.idx].dir, failure.error);
                    report.failed.push(plan[done.idx].dir.clone());
                    if keep_going {
                        skip_dependents(plan, done.idx, &mut skipped, &mut report);
                    } else {
                        aborted = true;
                    }
                }
            }
        }
    });

    report
}

fn compute_dag_heights(plan: &[PlannedRecipe]) -> Vec<usize> {
    fn visit(idx: usize, plan: &[PlannedRecipe], memo: &mut [Option<usize>]) -> usize {
        if let Some(h) = memo[idx] {
            return h;
        }
        let h = plan[idx]
            .dependents
            .iter()
            .map(|&d| visit(d, plan, memo) + 1)
            .max()
            .unwrap_or(0);
        memo[idx] = Some(h);
        h
    }
    let mut memo = vec![None; plan.len()];
    for i in 0..plan.len() {
        visit(i, plan, &mut memo);
    }
    memo.into_iter().map(|h| h.unwrap_or(0)).collect()
}

fn unblock_dependents(
    done_idx: usize,
    plan: &[PlannedRecipe],
    skipped: &[bool],
    remaining_deps: &mut [usize],
    newly_ready: &mut BTreeSet<usize>,
) {
    for &dep in &plan[done_idx].dependents {
        if skipped[dep] {
            continue;
        }
        remaining_deps[dep] -= 1;
        if remaining_deps[dep] == 0 {
            newly_ready.insert(dep);
        }
    }
}

fn skip_dependents(
    plan: &[PlannedRecipe],
    failed_idx: usize,
    skipped: &mut [bool],
    report: &mut TreeBuildReport,
) {
    let failed_dir = &plan[failed_idx].dir;
    let mut stack: Vec<usize> = plan[failed_idx].dependents.clone();
    let mut newly_skipped = BTreeSet::new();
    while let Some(dep) = stack.pop() {
        if !skipped[dep] {
            skipped[dep] = true;
            newly_skipped.insert(dep);
            stack.extend_from_slice(&plan[dep].dependents);
        }
    }
    for idx in newly_skipped {
        if plan[idx].is_template {
            report.skipped.push(format!("{} (template)", plan[idx].dir));
        } else {
            report
                .skipped
                .push(format!("{} (after failed {failed_dir})", plan[idx].dir));
        }
    }
}

fn check_recipe_ready(
    ctx: &TreeContext,
    recipe: &Path,
    dir_str: &str,
) -> Result<ReadyCheck<String>> {
    let slug = dir_str.replace('/', "-");
    let published_stamp = ctx.bundles_dir().join(format!("{slug}.published"));
    let recipe_stamp = ctx.bundles_dir().join(format!("{slug}.recipe"));

    let pin_check = repin_recipes(
        &[recipe.to_path_buf()],
        &RepinRequest {
            catalogs: Vec::new(),
            trust_roots: Vec::new(),
            manifests: true,
            local_sources: true,
            sources: Vec::new(),
        },
        false,
    )?;
    let stale: usize = pin_check.recipes.iter().map(|r| r.changes.len()).sum();
    ensure!(
        stale == 0,
        "{dir_str} has {stale} stale pin(s); run cps tree update-pins"
    );

    let recipe_sha = sha256_file(recipe)?;
    if published_stamp.is_file()
        && recipe_stamp.is_file()
        && fs::read_to_string(&recipe_stamp)?.trim() == recipe_sha
    {
        return Ok(ReadyCheck::UpToDate);
    }
    Ok(ReadyCheck::NeedsBuild(recipe_sha))
}

#[allow(clippy::too_many_arguments)]
fn build_and_publish_one(
    ctx: &TreeContext,
    recipe: &Path,
    dir_str: &str,
    recipe_sha: &str,
    newer_repos: &[PathBuf],
    worker_budget: &WorkerBudget,
    slot: BuildSlot,
    builder_key: &Path,
    builder_pub: &Path,
    pub_key: &Path,
    policy_path: &Path,
    check_reproducible: bool,
) -> std::result::Result<(), BuildFailure> {
    let slug = dir_str.replace('/', "-");
    let log_path = ctx.logs_dir().join(format!("{slug}.log"));
    let mut build_failed = false;
    build_and_publish_inner(
        ctx,
        recipe,
        dir_str,
        &slug,
        &log_path,
        recipe_sha,
        newer_repos,
        worker_budget,
        slot,
        builder_key,
        builder_pub,
        pub_key,
        policy_path,
        check_reproducible,
        &mut build_failed,
    )
    .map_err(|error| BuildFailure {
        error,
        log_tail: build_failed.then_some(log_path),
    })
}

#[allow(clippy::too_many_arguments)]
fn build_and_publish_inner(
    ctx: &TreeContext,
    recipe: &Path,
    dir_str: &str,
    slug: &str,
    log_path: &Path,
    recipe_sha: &str,
    newer_repos: &[PathBuf],
    worker_budget: &WorkerBudget,
    slot: BuildSlot,
    builder_key: &Path,
    builder_pub: &Path,
    pub_key: &Path,
    policy_path: &Path,
    check_reproducible: bool,
    build_failed: &mut bool,
) -> Result<()> {
    let bundle = ctx.bundles_dir().join(slug);
    let next = ctx.bundles_dir().join(format!("{slug}.next"));
    let published_stamp = ctx.bundles_dir().join(format!("{slug}.published"));
    let recipe_stamp = ctx.bundles_dir().join(format!("{slug}.recipe"));

    if ctx.track.is_some() {
        let problems = check_newest_first(recipe, newer_repos)?;
        ensure!(
            problems.is_empty(),
            "newest-first check failed (publish a higher version in rolling/newer tracks first):\n  {}",
            problems.join("\n  ")
        );
    }

    let publishers = snapshot_toolchain_publishers(ctx)?;
    pin_toolchain(recipe, &publishers)?;

    let keep_versions = ctx.config.keep_trees.get(dir_str);
    let trees = ctx.trees_dir().join(slug);
    let next_tree = ctx.trees_dir().join(format!("{slug}.next"));
    if next_tree.exists() {
        remove_tree(&next_tree)?;
    }
    if keep_versions.is_some() {
        fs::create_dir_all(&trees)?;
    }

    let try_dir = ctx.try_dir.join(slug);
    let try_tree = try_dir.join("tree");
    let try_key_path = try_dir.join("bundle.key");
    let adopted = if !check_reproducible
        && try_key_path.is_file()
        // A try build from before the recipe's keep-tree node has no tree.
        && (keep_versions.is_none() || try_tree.exists())
        && fs::read_to_string(&try_key_path)?.trim()
            == compute_build_key(recipe, &worker_budget.base_config)?
    {
        eprintln!("==> adopting the cps tree try build of {dir_str}");
        if try_dir.join("build.log").is_file() {
            fs::copy(try_dir.join("build.log"), log_path)?;
        }
        if next.exists() {
            fs::remove_dir_all(&next)?;
        }
        fs::rename(try_dir.join("bundle"), &next)?;
        if keep_versions.is_some() {
            fs::rename(&try_tree, &next_tree)?;
        }
        let _ = fs::remove_file(&try_key_path);
        true
    } else {
        false
    };

    if !adopted {
        eprintln!("==> building {dir_str} (log: {})", log_path.display());
        let build_work = tempfile::tempdir_in(ctx.work_dir())?;
        let staging = build_work.path().join("sources");
        fs::create_dir_all(&staging)?;
        let orig_dir = ctx.recipes_root().join(dir_str);
        stage_sources(ctx, &orig_dir, recipe, &staging)?;

        crate::build::sources::cache_sources(
            recipe,
            &ctx.source_cache_dir(),
            crate::build::sources::SourceInput::Fetch {
                local: Some(&staging),
            },
        )
        .with_context(|| format!("source fetch failed for {dir_str}"))?;

        if next.exists() {
            fs::remove_dir_all(&next)?;
        }
        let tc_config =
            write_toolchain_config(&build_work.path().join("toolchain.kdl"), &publishers)?;
        let effective_worker_cfg = match worker_budget.jobs_for(slot) {
            Some(jobs) => write_worker_config(
                &build_work.path().join("worker.kdl"),
                worker_budget.environment.as_deref(),
                Some(jobs),
            )?,
            None => worker_budget.base_config.clone(),
        };
        let scratch = ScratchGuard::new(ctx.scratch_dir.join(format!("build-{slug}")));
        run_cps_build(
            scratch.path(),
            &tc_config,
            &effective_worker_cfg,
            &ctx.source_cache_dir(),
            builder_key,
            &next,
            keep_versions.map(|_| &*next_tree),
            recipe,
            log_path,
            check_reproducible,
        )
        .inspect_err(|_| *build_failed = true)
        .with_context(|| format!("build failed for {dir_str}; see {}", log_path.display()))?;
    }

    let manifests_dir = next.join("manifests");
    let mut built_packages = Vec::new();
    for path in collect_bundle_manifests(&manifests_dir)? {
        let text = fs::read_to_string(&path)?;
        for forbidden in &ctx.config.forbid_prefixes {
            for line in text.lines() {
                let trimmed = line.trim_start();
                if let Some(rest) = ["file ", "dir ", "symlink ", "hardlink "]
                    .iter()
                    .find_map(|p| trimmed.strip_prefix(p))
                    && let Some(path_rest) = rest.strip_prefix('"')
                    && let Some(end) = path_rest.find('"')
                {
                    let target = &path_rest[..end];
                    if target == forbidden
                        || target
                            .strip_prefix(forbidden.as_str())
                            .is_some_and(|t| t.starts_with('/'))
                    {
                        bail!("{dir_str} ships forbidden path /{target}");
                    }
                }
            }
        }
        let (name, version) = parse_manifest_header(&text)
            .with_context(|| format!("cannot read package header of {}", path.display()))?;
        built_packages.push((name, version));
    }
    ensure!(
        !built_packages.is_empty(),
        "bundle for {dir_str} contains no package manifests"
    );

    let built_recipe_sha = sha256_file(&next.join("build.kdl"))?;
    let _lock = acquire_lock(&ctx.publish_lock_path(), true)?;
    for (name, version) in &built_packages {
        approve_in_policy(policy_path, name, version, &built_recipe_sha)?;
    }

    let keys = vec![pub_key.to_path_buf()];
    let source_cache = ctx.source_cache_dir();
    publish_packages(PublishRequest {
        repo: &ctx.repo_dir(),
        keys: &keys,
        input: PackageInput::Bundle {
            bundle: &next,
            builder_key: builder_pub,
            reviewed_recipe: &built_recipe_sha,
            witnesses: &[],
            source_cache: Some(&source_cache),
        },
    })
    .with_context(|| format!("publication failed for {dir_str}"))?;

    if bundle.exists() {
        fs::remove_dir_all(&bundle)?;
    }
    let _ = fs::remove_file(&published_stamp);
    let _ = fs::remove_file(&recipe_stamp);
    fs::rename(&next, &bundle)?;
    fs::write(&published_stamp, format!("{built_recipe_sha}\n"))?;
    fs::write(&recipe_stamp, format!("{recipe_sha}\n"))?;
    write_published_tsv(&ctx.state_dir)?;
    if let Some(versions) = keep_versions {
        // The outputs of one recipe normally share its version.
        let (_, version) = &built_packages[0];
        store_tree(&next_tree, &trees, version, versions.get())
            .with_context(|| format!("keeping the build tree of {dir_str}"))?;
    }
    Ok(())
}

/// Move the build tree NEXT to `TREES/VERSION`, and remove all but the
/// newest VERSIONS trees there.
fn store_tree(next: &Path, trees: &Path, version: &str, versions: usize) -> Result<()> {
    let destination = trees.join(version);
    if destination.exists() {
        remove_tree(&destination)?;
    }
    fs::rename(next, &destination)?;
    let mut kept = Vec::new();
    for entry in fs::read_dir(trees)? {
        let entry = entry?;
        if let Some(version) = entry.file_name().to_str()
            && let Ok(version) = version.parse::<Version>()
        {
            kept.push((version, entry.path()));
        }
    }
    kept.sort_unstable_by(|(a, _), (b, _)| b.cmp(a));
    for (_, old) in kept.iter().skip(versions) {
        remove_tree(old).with_context(|| format!("removing {}", old.display()))?;
    }
    Ok(())
}

/// Install published packages into a fresh scratch image under `unshare` and
/// run `cps verify --runtime` and `cps verify --pristine`.
pub(crate) fn build_image(
    ctx: &TreeContext,
    root: Option<&Path>,
    packages: &[String],
) -> Result<()> {
    let image_root = root
        .map(PathBuf::from)
        .unwrap_or_else(|| ctx.cache.join("image"));
    let repo = ctx.repo_dir();
    let self_trust = ctx.publisher_trust_root();
    ensure!(
        repo.join("current").is_file() && self_trust.is_file(),
        "nothing is published in {} yet; run cps tree build",
        ctx.config.publisher
    );
    for up in &ctx.upstreams {
        ensure!(
            up.repo.join("current").is_file() && up.trust_root.is_file(),
            "no {} repository at {}; build upstream first",
            up.publisher,
            up.repo.display()
        );
    }

    let mut install_pkgs: Vec<String> = packages.to_vec();
    if install_pkgs.is_empty() {
        let mut stamps: Vec<PathBuf> = fs::read_dir(ctx.bundles_dir())?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|e| e == "published"))
            .collect();
        stamps.sort();
        for stamp in stamps {
            let bundle = stamp.with_extension("");
            let mdir = bundle.join("manifests");
            if !mdir.is_dir() {
                continue;
            }
            for path in collect_bundle_manifests(&mdir)? {
                let text = fs::read_to_string(&path)?;
                if let Some((name, _)) = parse_manifest_header(&text)
                    && !name.starts_with("build/")
                {
                    install_pkgs.push(name);
                }
            }
        }
    }
    ensure!(!install_pkgs.is_empty(), "no packages to install");

    let arch = env::consts::ARCH;
    let track_attr = ctx
        .track
        .as_deref()
        .map(|t| format!(" track={}", kdl_quote(t)))
        .unwrap_or_default();

    let mut cfg = format!(
        "schema-version 1 kind=\"image-config\"\narchitecture {}\n",
        kdl_quote(arch)
    );
    for up in &ctx.upstreams {
        cfg.push_str(&format!(
            "publisher {}{track_attr} {{\n    repository {}\n    trust-root {}\n}}\n",
            kdl_quote(&up.publisher),
            kdl_quote(&up.repo.to_string_lossy()),
            kdl_quote(&up.trust_root.to_string_lossy())
        ));
    }
    cfg.push_str(&format!(
        "publisher {}{track_attr} {{\n    repository {}\n    trust-root {}\n}}\n",
        kdl_quote(&ctx.config.publisher),
        kdl_quote(&repo.to_string_lossy()),
        kdl_quote(&self_trust.to_string_lossy())
    ));

    let config_path = ctx.state_dir.join("image.kdl");
    fs::create_dir_all(&ctx.state_dir)?;
    fs::write(&config_path, cfg)?;

    let exe = env::current_exe().context("locating current cps executable")?;
    if image_root.exists() {
        run_unshare(&["rm", "-rf", "--", &image_root.to_string_lossy()])?;
    }

    let root_s = image_root.to_string_lossy().into_owned();
    let cfg_s = config_path.to_string_lossy().into_owned();
    let exe_s = exe.to_string_lossy().into_owned();

    run_unshare(&[
        &exe_s, "image", "create", "--root", &root_s, "--config", &cfg_s,
    ])?;
    let mut install_args: Vec<&str> = vec![&exe_s, "install", "--root", &root_s, "-y"];
    install_args.extend(install_pkgs.iter().map(String::as_str));
    run_unshare(&install_args)?;
    run_unshare(&[&exe_s, "verify", "--root", &root_s, "--runtime"])?;
    run_unshare(&[&exe_s, "verify", "--root", &root_s, "--pristine"])?;
    run_unshare(&[&exe_s, "list", "--root", &root_s])?;
    eprintln!(
        "==> installed and verified {} package(s) in {}",
        install_pkgs.len(),
        image_root.display()
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

struct ActivePublisher {
    publisher: String,
    repo: PathBuf,
    trust_root: PathBuf,
    catalog: String,
}

/// Snapshot active upstream and self catalogs while holding a shared lock on
/// `publish.lock`, so concurrent publications cannot race with catalog discovery.
fn snapshot_toolchain_publishers(ctx: &TreeContext) -> Result<Vec<ActivePublisher>> {
    let _lock = acquire_shared_lock(&ctx.publish_lock_path())?;
    active_toolchain_publishers(ctx)
}

fn active_toolchain_publishers(ctx: &TreeContext) -> Result<Vec<ActivePublisher>> {
    let mut out = Vec::new();
    for up in &ctx.upstreams {
        let cat = read_current_opt(&up.repo)?.with_context(|| {
            format!(
                "no {} catalog at {}; build upstream first",
                up.publisher,
                up.repo.display()
            )
        })?;
        ensure!(
            up.trust_root.is_file(),
            "missing {} trust root at {}",
            up.publisher,
            up.trust_root.display()
        );
        out.push(ActivePublisher {
            publisher: up.publisher.clone(),
            repo: up.repo.clone(),
            trust_root: up.trust_root.clone(),
            catalog: cat,
        });
    }

    let self_repo = ctx.repo_dir();
    let self_trust = ctx.publisher_trust_root();
    if let Some(cat) = read_current_opt(&self_repo)?
        && self_trust.is_file()
    {
        out.push(ActivePublisher {
            publisher: ctx.config.publisher.clone(),
            repo: self_repo,
            trust_root: self_trust,
            catalog: cat,
        });
    }

    ensure!(
        !out.is_empty(),
        "no published toolchain catalogs available for {}",
        ctx.config.publisher
    );
    Ok(out)
}

fn pin_toolchain(recipe: &Path, publishers: &[ActivePublisher]) -> Result<()> {
    let text = fs::read_to_string(recipe)?;
    let mut rewritten = String::with_capacity(text.len() + 256);
    for line in text.split_inclusive('\n') {
        if line.starts_with("        publisher \"") && line.contains("catalog-sha256=") {
            continue;
        }
        rewritten.push_str(line);
        if line.trim_end() == "    toolchain solver=\"sat-v2\" {" {
            for p in publishers {
                rewritten.push_str(&format!(
                    "        publisher \"{}\" catalog-sha256=\"{UNPINNED_DIGEST}\" key-sha256=\"{UNPINNED_DIGEST}\"\n",
                    p.publisher
                ));
            }
        }
    }
    fs::write(recipe, rewritten)?;

    let catalogs = publishers
        .iter()
        .map(|p| format!("{}={}", p.publisher, p.catalog))
        .collect();
    let trust_roots = publishers.iter().map(|p| p.trust_root.clone()).collect();
    repin_recipes(
        &[recipe.to_path_buf()],
        &RepinRequest {
            catalogs,
            trust_roots,
            manifests: false,
            local_sources: false,
            sources: Vec::new(),
        },
        true,
    )?;
    Ok(())
}

fn write_toolchain_config(dest: &Path, publishers: &[ActivePublisher]) -> Result<PathBuf> {
    let mut cfg = String::from("schema-version 1 kind=\"toolchain-config\"\n");
    for p in publishers {
        cfg.push_str(&format!(
            "publisher {} {{\n    repository {}\n    trust-root {}\n}}\n",
            kdl_quote(&p.publisher),
            kdl_quote(&p.repo.to_string_lossy()),
            kdl_quote(&p.trust_root.to_string_lossy())
        ));
    }
    write_file_atomic(dest, cfg.as_bytes())?;
    Ok(dest.to_path_buf())
}

fn resolve_worker_config(ctx: &TreeContext, work_dir: &Path) -> Result<PathBuf> {
    if let Some(env_cfg) = env::var_os("CPS_WORKER_CONFIG").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(env_cfg));
    }
    write_worker_config(
        &work_dir.join("worker.kdl"),
        ctx.config.worker_environment.as_deref(),
        None,
    )
}

fn write_worker_config(
    dest: &Path,
    environment: Option<&str>,
    jobs: Option<u32>,
) -> Result<PathBuf> {
    let mut body = String::from("schema-version 1 kind=\"build-worker\"\nworker");
    if let Some(jobs) = jobs {
        body.push_str(&format!(" jobs={jobs}"));
    }
    body.push_str(" {\n");
    if let Some(env_pkg) = environment {
        body.push_str(&format!("    environment {}\n", kdl_quote(env_pkg)));
    }
    body.push_str("}\n");
    write_file_atomic(dest, body.as_bytes())?;
    Ok(dest.to_path_buf())
}

fn resolve_tree_jobs(cli: Option<usize>) -> Result<usize> {
    let n = match cli {
        Some(n) => n,
        None => match env::var("CPS_TREE_JOBS") {
            Ok(raw) if !raw.trim().is_empty() => {
                raw.trim().parse::<usize>().with_context(|| {
                    format!("invalid CPS_TREE_JOBS {raw:?}: expected an integer between 1 and 1024")
                })?
            }
            _ => 1,
        },
    };
    ensure!(
        (1..=1024).contains(&n),
        "concurrent recipe jobs must be between 1 and 1024, got {n}"
    );
    Ok(n)
}

fn resolve_explicit_build_jobs(cli: Option<u32>) -> Result<Option<u32>> {
    let jobs = match cli {
        Some(n) => Some(n),
        None => match env::var("CPS_TREE_BUILD_JOBS") {
            Ok(raw) if !raw.trim().is_empty() => Some(raw.trim().parse::<u32>().with_context(|| {
                format!(
                    "invalid CPS_TREE_BUILD_JOBS {raw:?}: expected an integer between 1 and 1024"
                )
            })?),
            _ => None,
        },
    };
    if let Some(n) = jobs {
        ensure!(
            (1..=1024).contains(&n),
            "build jobs must be between 1 and 1024, got {n}"
        );
    }
    Ok(jobs)
}

fn available_cpus() -> u32 {
    let cpus = std::thread::available_parallelism().map_or(1, |count| count.get());
    u32::try_from(cpus.clamp(1, 1024)).unwrap_or(1)
}

/// Compute `(concurrent_jobs, exclusive_jobs)` overrides for per-build worker
/// configs. `None` means reuse the base worker configuration unchanged.
fn compute_slot_jobs(
    total_cpus: u32,
    worker_jobs: Option<u32>,
    max_concurrent: usize,
    explicit_build_jobs: Option<u32>,
) -> (Option<u32>, Option<u32>) {
    let total_budget = worker_jobs.unwrap_or(total_cpus).clamp(1, 1024);
    let exclusive_jobs = explicit_build_jobs;
    let concurrent_jobs = match explicit_build_jobs {
        Some(j) => Some(j),
        None if max_concurrent <= 1 => None,
        None => Some((total_budget as usize / max_concurrent).max(1) as u32),
    };
    (concurrent_jobs, exclusive_jobs)
}

fn resolve_worker_budget(
    ctx: &TreeContext,
    work_dir: &Path,
    max_concurrent: usize,
    explicit_build_jobs: Option<u32>,
) -> Result<WorkerBudget> {
    let base_config = resolve_worker_config(ctx, work_dir)?;
    let parsed = read_worker_config(&base_config)?;
    let (concurrent_jobs, exclusive_jobs) = compute_slot_jobs(
        available_cpus(),
        parsed.jobs,
        max_concurrent,
        explicit_build_jobs,
    );
    Ok(WorkerBudget {
        base_config,
        environment: parsed.environment,
        concurrent_jobs,
        exclusive_jobs,
    })
}

fn stage_sources(ctx: &TreeContext, orig_dir: &Path, recipe: &Path, staging: &Path) -> Result<()> {
    let sources = extract_recipe_sources(recipe)?;
    let dist_dirs = ctx.distfile_search_dirs();
    for (name, _) in &sources {
        let local = orig_dir.join(name);
        if local.is_file() {
            fs::copy(&local, staging.join(name))?;
            continue;
        }
        for dir in &dist_dirs {
            let candidate = dir.join(name);
            if candidate.is_file() {
                fs::copy(&candidate, staging.join(name))?;
                break;
            }
        }
    }
    let sources_sh = orig_dir.join("sources.sh");
    if is_executable(&sources_sh) {
        let status = Command::new(&sources_sh)
            .arg(staging)
            .status()
            .with_context(|| format!("running {}", sources_sh.display()))?;
        ensure!(status.success(), "{} failed", sources_sh.display());
    }
    Ok(())
}

fn extract_recipe_sources(recipe: &Path) -> Result<Vec<(String, Vec<String>)>> {
    let text = fs::read_to_string(recipe)?;
    let doc = document(&text)?;
    let mut out = Vec::new();
    for node in doc.nodes() {
        if node.name().value() != "build" {
            continue;
        }
        for child in node.children().into_iter().flat_map(KdlDocument::nodes) {
            if child.name().value() != "source" {
                continue;
            }
            let Some(name) = child.entries().first().and_then(|e| e.value().as_string()) else {
                continue;
            };
            let mut urls = Vec::new();
            for sub in child.children().into_iter().flat_map(KdlDocument::nodes) {
                if sub.name().value() == "url"
                    && let Some(u) = sub.entries().first().and_then(|e| e.value().as_string())
                {
                    urls.push(u.to_owned());
                }
            }
            out.push((name.to_owned(), urls));
        }
    }
    Ok(out)
}

fn download_https(
    rt: &tokio::runtime::Runtime,
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
) -> Result<()> {
    ensure!(
        url.starts_with("https://"),
        "source URL must use HTTPS: {url}"
    );
    rt.block_on(async {
        let resp = client.get(url).send().await?.error_for_status()?;
        let bytes = resp.bytes().await?;
        let mut f = File::create(dest)?;
        f.write_all(&bytes)?;
        Ok(())
    })
}

fn compute_build_key(recipe: &Path, worker_cfg: &Path) -> Result<String> {
    let exe = env::current_exe().context("locating current cps executable")?;
    let mut hasher = Sha256::new();
    for line in [
        sha256_file(recipe)?,
        sha256_file(&exe)?,
        sha256_file(worker_cfg)?,
    ] {
        hasher.update(line.as_bytes());
        hasher.update(b"\n");
    }
    Ok(hex::encode(hasher.finalize()))
}

#[allow(clippy::too_many_arguments)]
fn run_cps_build(
    scratch: &Path,
    toolchain_config: &Path,
    worker_config: &Path,
    source_cache: &Path,
    builder_key: &Path,
    output: &Path,
    keep_tree: Option<&Path>,
    recipe: &Path,
    log_path: &Path,
    check_reproducible: bool,
) -> Result<()> {
    if scratch.exists() {
        let _ = fs::remove_dir_all(scratch);
    }
    fs::create_dir_all(scratch)?;
    if let Some(parent) = log_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let log = File::create(log_path)?;
    let log_err = log.try_clone()?;

    let exe = env::current_exe().context("locating current cps executable")?;
    let mut cmd = Command::new(&exe);
    cmd.arg("build")
        .arg("--toolchain-config")
        .arg(toolchain_config)
        .arg("--worker-config")
        .arg(worker_config)
        .arg("--source-cache")
        .arg(source_cache)
        .arg("--key")
        .arg(builder_key)
        .arg("--output")
        .arg(output);
    if check_reproducible {
        cmd.arg("--check-reproducible");
    }
    if let Some(tree) = keep_tree {
        cmd.arg("--keep-tree").arg(tree);
    }
    cmd.arg(recipe)
        .env("TMPDIR", scratch)
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));

    let status = cmd.status().context("spawning cps build")?;
    ensure!(status.success(), "cps build exited with {status}");
    Ok(())
}

/// Recursively collect every `.kdl` manifest file under a bundle's `manifests/`
/// directory (bundles nest manifests by package name, e.g. `system/cps.kdl`).
fn collect_bundle_manifests(dir: &Path) -> Result<Vec<PathBuf>> {
    fn visit(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
        for entry in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
            let entry = entry?;
            let path = entry.path();
            let ft = entry.file_type()?;
            if ft.is_dir() {
                visit(&path, out)?;
            } else if ft.is_file() && path.extension().is_some_and(|e| e == "kdl") {
                out.push(path);
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    visit(dir, &mut out)?;
    out.sort();
    Ok(out)
}

fn approve_in_policy(policy_path: &Path, name: &str, version: &str, sha: &str) -> Result<()> {
    let text = fs::read_to_string(policy_path)
        .with_context(|| format!("reading {}", policy_path.display()))?;
    let prefix = format!("    approve \"{name}\" version=\"{version}\" ");
    let mut lines: Vec<String> = text
        .lines()
        .filter(|line| !line.starts_with(&prefix))
        .map(str::to_owned)
        .collect();
    let new_line = format!("    approve \"{name}\" version=\"{version}\" sha256=\"{sha}\"");
    if let Some(last) = lines.last()
        && last.trim() == "}"
    {
        let idx = lines.len() - 1;
        lines.insert(idx, new_line);
    } else {
        lines.push(new_line);
    }
    let mut out = lines.join("\n");
    out.push('\n');
    write_file_atomic(policy_path, out.as_bytes())?;
    Ok(())
}

fn plan_recipes(
    work_recipes: &Path,
    targets: &[String],
    exclusive_recipes: &BTreeSet<String>,
) -> Result<Vec<PlannedRecipe>> {
    let order = build_order(&[work_recipes.to_path_buf()])?;
    let canonical_work = work_recipes.canonicalize()?;
    let canon = |p: &Path| -> PathBuf { p.canonicalize().unwrap_or_else(|_| p.to_path_buf()) };
    let rel_dir = |canonical_recipe: &Path| -> String {
        canonical_recipe
            .parent()
            .unwrap_or(Path::new(""))
            .strip_prefix(&canonical_work)
            .unwrap_or(Path::new(""))
            .to_string_lossy()
            .into_owned()
    };

    let all_canon: Vec<PathBuf> = order.recipes.iter().map(|q| canon(&q.recipe)).collect();
    let all_dirs: Vec<String> = all_canon.iter().map(|p| rel_dir(p)).collect();
    let all_path_to_idx: BTreeMap<PathBuf, usize> = all_canon
        .iter()
        .enumerate()
        .map(|(i, p)| (p.clone(), i))
        .collect();

    let wanted: Vec<bool> = if targets.is_empty() {
        vec![true; order.recipes.len()]
    } else {
        let mut dir_to_indices: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for (i, dir) in all_dirs.iter().enumerate() {
            dir_to_indices.entry(dir.as_str()).or_default().push(i);
        }
        let mut pending = Vec::new();
        for target in targets {
            let trimmed = target.trim_end_matches('/');
            let indices = dir_to_indices
                .get(trimmed)
                .with_context(|| format!("no recipe {trimmed}"))?;
            pending.extend_from_slice(indices);
        }
        let mut mask = vec![false; order.recipes.len()];
        while let Some(cur) = pending.pop() {
            if mask[cur] {
                continue;
            }
            mask[cur] = true;
            for (dep, _) in &order.recipes[cur].after {
                if let Some(&dep_idx) = all_path_to_idx.get(&canon(dep)) {
                    pending.push(dep_idx);
                }
            }
        }
        mask
    };

    let mut old_to_new: Vec<Option<usize>> = vec![None; order.recipes.len()];
    let mut planned = Vec::new();
    for (old_idx, q) in order.recipes.iter().enumerate() {
        if !wanted[old_idx] {
            continue;
        }
        let new_idx = planned.len();
        old_to_new[old_idx] = Some(new_idx);
        let dir = all_dirs[old_idx].clone();
        let is_template = q.recipe.extension().is_some_and(|e| e == "in");
        let exclusive = exclusive_recipes.contains(&dir);
        planned.push(PlannedRecipe {
            recipe: q.recipe.clone(),
            dir,
            is_template,
            exclusive,
            deps: Vec::new(),
            dependents: Vec::new(),
        });
    }

    for (old_idx, q) in order.recipes.iter().enumerate() {
        let Some(new_idx) = old_to_new[old_idx] else {
            continue;
        };
        let mut deps = BTreeSet::new();
        for (dep, _) in &q.after {
            if let Some(&dep_old) = all_path_to_idx.get(&canon(dep))
                && let Some(dep_new) = old_to_new[dep_old]
                && dep_new != new_idx
            {
                deps.insert(dep_new);
            }
        }
        planned[new_idx].deps = deps.into_iter().collect();
    }

    for idx in 0..planned.len() {
        let deps = planned[idx].deps.clone();
        for dep in deps {
            planned[dep].dependents.push(idx);
        }
    }

    Ok(planned)
}

fn collect_newer_track_repos(ctx: &TreeContext) -> Result<Vec<PathBuf>> {
    let Some(name) = ctx.track.as_deref() else {
        return Ok(Vec::new());
    };
    let tag = format!("refs/tags/track/{name}");
    ensure!(
        git_ref_exists(&ctx.root, &tag),
        "no tag track/{name}; fetch the tags"
    );
    let mut newer = vec![ctx.cache.join("rolling/repo")];
    let tags_out = git_stdout(
        &ctx.root,
        &[
            "for-each-ref",
            "--sort=creatordate",
            "--format=%(refname:lstrip=3)",
            "refs/tags/track/",
        ],
    )?;
    let mut after_self = false;
    for line in tags_out.lines() {
        if after_self && !line.is_empty() {
            newer.push(ctx.cache.join("tracks").join(line).join("repo"));
        } else if line == name {
            after_self = true;
        }
    }
    Ok(newer)
}

fn run_unshare(args: &[&str]) -> Result<()> {
    let status = Command::new("unshare")
        .args(["--map-root-user", "--map-auto"])
        .args(args)
        .status()
        .with_context(|| format!("running unshare {}", args.join(" ")))?;
    ensure!(status.success(), "unshare {} failed ({status})", args[0]);
    Ok(())
}

fn is_executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
}

fn print_log_tail(path: &Path, lines: usize) {
    if let Ok(text) = fs::read_to_string(path) {
        let all: Vec<&str> = text.lines().collect();
        let start = all.len().saturating_sub(lines);
        let mut stderr = std::io::stderr().lock();
        for line in &all[start..] {
            let _ = writeln!(stderr, "{line}");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Condvar, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use tempfile::TempDir;

    use super::*;
    use crate::tree::TreeOverrides;

    fn make_plan(spec: &[(&str, bool, bool, &[usize])]) -> Vec<PlannedRecipe> {
        let mut plan: Vec<PlannedRecipe> = spec
            .iter()
            .map(|&(dir, is_template, exclusive, deps)| PlannedRecipe {
                recipe: PathBuf::from(format!("{dir}/build.kdl")),
                dir: dir.to_owned(),
                is_template,
                exclusive,
                deps: deps.to_vec(),
                dependents: Vec::new(),
            })
            .collect();
        for i in 0..plan.len() {
            let deps = plan[i].deps.clone();
            for dep in deps {
                plan[dep].dependents.push(i);
            }
        }
        plan
    }

    #[test]
    fn dag_runs_independent_branches_concurrently_and_respects_deps() {
        // 0:a, 1:b -> 2:c -> 4:e; 0:a -> 3:d
        let plan = make_plan(&[
            ("apps/a", false, false, &[]),
            ("apps/b", false, false, &[]),
            ("apps/c", false, false, &[0, 1]),
            ("apps/d", false, false, &[0]),
            ("apps/e", false, false, &[2]),
        ]);

        let pair = (Mutex::new(0usize), Condvar::new());
        let active = AtomicUsize::new(0);
        let max_active = AtomicUsize::new(0);
        let completed = Mutex::new(BTreeSet::new());

        let report = run_dag_schedule(
            &plan,
            2,
            false,
            |_| Ok(ReadyCheck::NeedsBuild(())),
            |idx, (), _slot| {
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_active.fetch_max(now, Ordering::SeqCst);

                // Every dependency must already have completed before idx starts.
                {
                    let done = completed.lock().unwrap();
                    for &dep in &plan[idx].deps {
                        assert!(
                            done.contains(&dep),
                            "recipe {} started before dependency {}",
                            plan[idx].dir,
                            plan[dep].dir
                        );
                    }
                }

                // Prove a and b actually overlap concurrently.
                if idx == 0 || idx == 1 {
                    let (lock, cv) = &pair;
                    let mut arrived = lock.lock().unwrap();
                    *arrived += 1;
                    cv.notify_all();
                    let (guard, timeout) = cv
                        .wait_timeout_while(arrived, Duration::from_secs(5), |count| *count < 2)
                        .unwrap();
                    assert!(
                        !timeout.timed_out() && *guard >= 2,
                        "independent recipes a and b did not run concurrently"
                    );
                }

                completed.lock().unwrap().insert(idx);
                active.fetch_sub(1, Ordering::SeqCst);
                Ok(())
            },
        );

        assert!(report.failed.is_empty());
        assert!(report.skipped.is_empty());
        assert_eq!(report.published.len(), 5);
        assert_eq!(max_active.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn dag_exclusive_recipe_drains_and_runs_alone() {
        // 0:a, 1:b, 2:heavy (exclusive, after a), 3:c (after a), 4:d (after heavy)
        let plan = make_plan(&[
            ("lib/a", false, false, &[]),
            ("lib/b", false, false, &[]),
            ("lib/heavy", false, true, &[0]),
            ("lib/c", false, false, &[0]),
            ("lib/d", false, false, &[2]),
        ]);

        let active = AtomicUsize::new(0);
        let heavy_running = AtomicUsize::new(0);
        let heavy_slot = Mutex::new(None);
        let b_gate = (Mutex::new(false), Condvar::new());

        let report = run_dag_schedule(
            &plan,
            3,
            false,
            |_| Ok(ReadyCheck::NeedsBuild(())),
            |idx, (), slot| {
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                if idx == 2 {
                    assert_eq!(now, 1, "exclusive recipe overlapped with another build");
                    heavy_running.fetch_add(1, Ordering::SeqCst);
                    *heavy_slot.lock().unwrap() = Some(slot);
                    std::thread::sleep(Duration::from_millis(20));
                    assert_eq!(
                        active.load(Ordering::SeqCst),
                        1,
                        "another recipe started while exclusive recipe was running"
                    );
                    heavy_running.fetch_sub(1, Ordering::SeqCst);
                } else {
                    assert_eq!(
                        heavy_running.load(Ordering::SeqCst),
                        0,
                        "normal recipe {} ran while exclusive recipe was active",
                        plan[idx].dir
                    );
                    if idx == 0 {
                        // Let a finish quickly so heavy becomes ready while b is still running.
                        let (lock, cv) = &b_gate;
                        *lock.lock().unwrap() = true;
                        cv.notify_all();
                    } else if idx == 1 {
                        // Wait until a finishes so b tests the drain path before heavy starts.
                        let (lock, cv) = &b_gate;
                        let guard = lock.lock().unwrap();
                        let _ = cv
                            .wait_timeout_while(guard, Duration::from_secs(5), |ready| !*ready)
                            .unwrap();
                        std::thread::sleep(Duration::from_millis(15));
                    }
                }
                active.fetch_sub(1, Ordering::SeqCst);
                Ok(())
            },
        );

        assert!(report.failed.is_empty());
        assert_eq!(report.published.len(), 5);
        assert_eq!(*heavy_slot.lock().unwrap(), Some(BuildSlot::Exclusive));
    }

    #[test]
    fn dag_up_to_date_and_templates_unblock_dependents_without_building() {
        let plan = make_plan(&[
            ("apps/tmpl", true, false, &[]),
            ("lib/heavy", false, true, &[]),
            ("apps/child", false, false, &[0, 1]),
        ]);

        let built = Mutex::new(Vec::new());
        let report = run_dag_schedule(
            &plan,
            4,
            false,
            |idx| {
                if idx == 1 {
                    Ok(ReadyCheck::UpToDate)
                } else {
                    Ok(ReadyCheck::NeedsBuild(()))
                }
            },
            |idx, (), slot| {
                built.lock().unwrap().push((idx, slot));
                Ok(())
            },
        );

        assert_eq!(report.skipped, vec!["apps/tmpl (template)"]);
        assert_eq!(report.up_to_date, vec!["lib/heavy"]);
        assert_eq!(report.published, vec!["apps/child"]);
        assert!(report.failed.is_empty());
        // Lone bottleneck child gets the full exclusive CPU budget.
        assert_eq!(*built.lock().unwrap(), vec![(2, BuildSlot::Exclusive)]);
    }

    #[test]
    fn dag_keep_going_skips_transitive_dependents_and_finishes_unrelated() {
        // 0:fail_root -> 1:mid1 -> 3:diamond; 0:fail_root -> 2:mid2 -> 3:diamond
        // 4:ok_root -> 5:ok_child
        let plan = make_plan(&[
            ("lib/fail-root", false, false, &[]),
            ("lib/mid1", false, false, &[0]),
            ("lib/mid2", false, false, &[0]),
            ("apps/diamond", false, false, &[1, 2]),
            ("lib/ok-root", false, false, &[]),
            ("apps/ok-child", false, false, &[4]),
        ]);

        let ran = Mutex::new(BTreeSet::new());
        let report = run_dag_schedule(
            &plan,
            2,
            true,
            |_| Ok(ReadyCheck::NeedsBuild(())),
            |idx, (), _| {
                ran.lock().unwrap().insert(idx);
                if idx == 0 {
                    Err(BuildFailure::from(anyhow!("boom")))
                } else {
                    Ok(())
                }
            },
        );

        assert_eq!(report.failed, vec!["lib/fail-root"]);
        assert_eq!(
            report.skipped,
            vec![
                "lib/mid1 (after failed lib/fail-root)",
                "lib/mid2 (after failed lib/fail-root)",
                "apps/diamond (after failed lib/fail-root)",
            ]
        );
        let published: BTreeSet<&str> = report.published.iter().map(String::as_str).collect();
        assert_eq!(published, BTreeSet::from(["lib/ok-root", "apps/ok-child"]));
        assert_eq!(*ran.lock().unwrap(), BTreeSet::from([0, 4, 5]));
    }

    #[test]
    fn dag_fail_fast_stops_dispatch_and_drains_inflight() {
        // 0:fail_fast, 1:inflight -> 2:after_inflight, 3:queued_later
        let plan = make_plan(&[
            ("apps/fail-fast", false, false, &[]),
            ("apps/inflight", false, false, &[]),
            ("apps/after-inflight", false, false, &[1]),
            ("apps/queued-later", false, false, &[]),
        ]);

        let started = (Mutex::new(0usize), Condvar::new());
        let ran = Mutex::new(BTreeSet::new());

        let report = run_dag_schedule(
            &plan,
            2,
            false,
            |_| Ok(ReadyCheck::NeedsBuild(())),
            |idx, (), _| {
                ran.lock().unwrap().insert(idx);
                if idx == 0 || idx == 1 {
                    let (lock, cv) = &started;
                    let mut count = lock.lock().unwrap();
                    *count += 1;
                    cv.notify_all();
                    let _ = cv
                        .wait_timeout_while(count, Duration::from_secs(5), |c| *c < 2)
                        .unwrap();
                }
                if idx == 0 {
                    Err(BuildFailure::from(anyhow!("fast failure")))
                } else {
                    std::thread::sleep(Duration::from_millis(25));
                    Ok(())
                }
            },
        );

        assert_eq!(report.failed, vec!["apps/fail-fast"]);
        assert_eq!(report.published, vec!["apps/inflight"]);
        assert!(report.skipped.is_empty());
        assert_eq!(*ran.lock().unwrap(), BTreeSet::from([0, 1]));
    }

    #[test]
    fn slot_job_budgeting_splits_concurrent_and_preserves_exclusive() {
        assert_eq!(compute_slot_jobs(16, None, 1, None), (None, None));
        assert_eq!(compute_slot_jobs(16, None, 4, None), (Some(4), None));
        assert_eq!(compute_slot_jobs(16, Some(8), 4, None), (Some(2), None));
        assert_eq!(compute_slot_jobs(2, None, 4, None), (Some(1), None));
        assert_eq!(compute_slot_jobs(16, None, 4, Some(3)), (Some(3), Some(3)));
        assert_eq!(compute_slot_jobs(16, None, 1, Some(6)), (Some(6), Some(6)));
    }

    fn write_test_recipe(
        recipes_root: &Path,
        rel_dir: &str,
        pkg_name: &str,
        toolchain_pkg: Option<&str>,
        require_pkg: Option<&str>,
    ) -> Result<()> {
        let dir = recipes_root.join(rel_dir);
        fs::create_dir_all(&dir)?;
        let req_line = require_pkg
            .map(|r| format!("    require \"{r}\"\n"))
            .unwrap_or_default();
        let manifest = format!(
            "schema-version 1 kind=\"package-manifest\"\n\
             package \"{pkg_name}\" publisher=\"demo\" version=\"1.0.0-1\" summary=\"test\" license=\"MIT\" homepage=\"https://example.org\" {{\n\
             {req_line}    file \"usr/bin/tool\"\n\
             }}\n"
        );
        let manifest_path = dir.join("package.kdl");
        fs::write(&manifest_path, &manifest)?;
        let manifest_sha = sha256_file(&manifest_path)?;
        let tc_line = toolchain_pkg
            .map(|t| format!("        package \"{t}\"\n"))
            .unwrap_or_else(|| "        package \"build/base\"\n".to_owned());
        let recipe = format!(
            "schema-version 1 kind=\"build-recipe\"\n\
             build architecture=\"x86_64\" epoch=1 {{\n\
                 version \"1.0.0-1\" upstream-version=\"1.0.0\"\n\
                 toolchain solver=\"sat-v2\" {{\n\
                     publisher \"demo\" catalog-sha256=\"{UNPINNED_DIGEST}\" key-sha256=\"{UNPINNED_DIGEST}\"\n\
             {tc_line}    }}\n\
                 manifest \"package.kdl\" sha256=\"{manifest_sha}\"\n\
                 script \"\"\"\n\
                 true\n\
                 \"\"\"\n\
             }}\n"
        );
        fs::write(dir.join("build.kdl"), recipe)?;
        Ok(())
    }

    #[test]
    fn stage_recipe_tree_gives_each_build_its_own_copy() -> Result<()> {
        let dir = TempDir::new()?;
        let work = dir.path().join("work");
        fs::create_dir_all(&work)?;
        let checkout_a = dir.path().join("a");
        let checkout_b = dir.path().join("b");
        write_test_recipe(&checkout_a, "lib/a", "lib/a", None, None)?;
        write_test_recipe(&checkout_b, "lib/b", "lib/b", None, None)?;

        let run_a = stage_recipe_tree(&work, &checkout_a)?;
        let run_b = stage_recipe_tree(&work, &checkout_b)?;
        assert_ne!(run_a.path(), run_b.path());
        assert!(run_a.path().join("recipes/lib/a/build.kdl").is_file());
        assert!(!run_a.path().join("recipes/lib/b").exists());

        let kept = run_a.path().to_path_buf();
        drop(run_b);
        assert!(kept.join("recipes/lib/a/build.kdl").is_file());
        drop(run_a);
        assert_eq!(fs::read_dir(&work)?.count(), 0);
        Ok(())
    }

    #[test]
    fn plan_recipes_keeps_dag_edges_targets_and_exclusive_flags() -> Result<()> {
        let dir = TempDir::new()?;
        let recipes = dir.path().join("recipes");
        write_test_recipe(&recipes, "lib/base", "lib/base", None, None)?;
        write_test_recipe(&recipes, "lib/mid", "lib/mid", Some("lib/base"), None)?;
        write_test_recipe(&recipes, "apps/leaf", "apps/leaf", None, Some("lib/mid"))?;
        write_test_recipe(&recipes, "apps/unrelated", "apps/unrelated", None, None)?;

        let exclusive = BTreeSet::from(["lib/mid".to_owned()]);
        let full = plan_recipes(&recipes, &[], &exclusive)?;
        assert_eq!(full.len(), 4);
        let idx_of = |name: &str| full.iter().position(|r| r.dir == name).unwrap();
        let base = idx_of("lib/base");
        let mid = idx_of("lib/mid");
        let leaf = idx_of("apps/leaf");
        let unrelated = idx_of("apps/unrelated");
        assert!(full[mid].exclusive);
        assert!(!full[base].exclusive);
        assert_eq!(full[base].deps, Vec::<usize>::new());
        assert_eq!(full[mid].deps, vec![base]);
        assert_eq!(full[leaf].deps, vec![mid]);
        assert_eq!(full[unrelated].deps, Vec::<usize>::new());
        assert_eq!(full[base].dependents, vec![mid]);
        assert_eq!(full[mid].dependents, vec![leaf]);

        let subset = plan_recipes(&recipes, &["apps/leaf".to_owned()], &exclusive)?;
        let dirs: Vec<&str> = subset.iter().map(|r| r.dir.as_str()).collect();
        assert_eq!(dirs, vec!["lib/base", "lib/mid", "apps/leaf"]);
        assert_eq!(subset[1].deps, vec![0]);
        assert_eq!(subset[2].deps, vec![1]);
        assert!(subset[1].exclusive);
        Ok(())
    }

    #[test]
    fn concurrent_cache_sources_handles_shared_objects() -> Result<()> {
        let dir = TempDir::new()?;
        let staging = dir.path().join("staging");
        let cache = dir.path().join("sources");
        fs::create_dir_all(&staging)?;

        let payload = b"shared source archive content for concurrent cache test\n";
        let src_path = staging.join("shared.tar");
        fs::write(&src_path, payload)?;
        let src_sha = sha256_file(&src_path)?;

        let recipe_dir = dir.path().join("recipe");
        fs::create_dir_all(&recipe_dir)?;
        let manifest_path = recipe_dir.join("package.kdl");
        fs::write(
            &manifest_path,
            "schema-version 1 kind=\"package-manifest\"\n\
             package \"apps/shared\" publisher=\"demo\" version=\"1.0.0-1\" summary=\"test\" license=\"MIT\" homepage=\"https://example.org\" {\n\
                 file \"usr/bin/shared\"\n\
             }\n",
        )?;
        let manifest_sha = sha256_file(&manifest_path)?;
        let recipe_path = recipe_dir.join("build.kdl");
        fs::write(
            &recipe_path,
            format!(
                "schema-version 1 kind=\"build-recipe\"\n\
                 build architecture=\"x86_64\" epoch=1 {{\n\
                     version \"1.0.0-1\" upstream-version=\"1.0.0\"\n\
                     toolchain solver=\"sat-v2\" {{\n\
                         publisher \"demo\" catalog-sha256=\"{UNPINNED_DIGEST}\" key-sha256=\"{UNPINNED_DIGEST}\"\n\
                         package \"build/base\"\n\
                     }}\n\
                     manifest \"package.kdl\" sha256=\"{manifest_sha}\"\n\
                     source \"shared.tar\" size={} sha256=\"{src_sha}\"\n\
                     script \"\"\"\n\
                     true\n\
                     \"\"\"\n\
                 }}\n",
                payload.len()
            ),
        )?;

        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..8 {
                let recipe = &recipe_path;
                let cache = &cache;
                let staging = &staging;
                handles.push(scope.spawn(move || {
                    crate::build::sources::cache_sources(
                        recipe,
                        cache,
                        crate::build::sources::SourceInput::Fetch {
                            local: Some(staging),
                        },
                    )
                }));
            }
            for handle in handles {
                assert_eq!(handle.join().unwrap()?, 1);
            }
            Ok::<_, anyhow::Error>(())
        })?;

        let cached = cache.join("sha256").join(&src_sha);
        assert_eq!(fs::read(&cached)?, payload);
        Ok(())
    }

    #[test]
    fn concurrent_toolchain_snapshot_and_publish_lock_stay_consistent() -> Result<()> {
        let dir = TempDir::new()?;
        let root = dir.path();
        fs::write(
            root.join("repo.kdl"),
            "schema-version 1 kind=\"recipe-tree\"\ntree publisher=\"demo\" {\n}\n",
        )?;
        let ctx = TreeContext::load(Some(&root.join("repo.kdl")), &TreeOverrides::default())?;
        let (pub_key, _) = ensure_keypair(&ctx.keys_dir(), "demo")?;
        let repo = ctx.repo_dir();
        ensure_repository(&repo, "demo", &pub_key, &ctx.publisher_trust_root())?;
        let initial_cat = "a".repeat(64);
        write_file_atomic(&repo.join("current"), format!("{initial_cat}\n").as_bytes())?;
        let policy = repo.join("publish-policy.kdl");
        write_file_atomic(
            &policy,
            b"schema-version 1 kind=\"publish-policy\"\npublisher \"demo\" {\n}\n",
        )?;

        std::thread::scope(|scope| {
            let mut writers = Vec::new();
            for i in 0..4usize {
                let ctx = &ctx;
                let policy = &policy;
                writers.push(scope.spawn(move || -> Result<()> {
                    for step in 0..5usize {
                        let _lock = acquire_lock(&ctx.publish_lock_path(), true)?;
                        let digest = format!("{:064x}", i * 100 + step + 1);
                        write_file_atomic(
                            &ctx.repo_dir().join("current"),
                            format!("{digest}\n").as_bytes(),
                        )?;
                        approve_in_policy(
                            policy,
                            &format!("apps/p-{i}-{step}"),
                            "1.0.0-1",
                            &digest,
                        )?;
                        write_published_tsv(&ctx.state_dir)?;
                    }
                    Ok(())
                }));
            }

            let mut readers = Vec::new();
            for _ in 0..4usize {
                let ctx = &ctx;
                readers.push(scope.spawn(move || -> Result<()> {
                    for _ in 0..10 {
                        let pubs = snapshot_toolchain_publishers(ctx)?;
                        assert_eq!(pubs.len(), 1);
                        assert_eq!(pubs[0].catalog.len(), 64);
                        let tmp = tempfile::tempdir_in(ctx.work_dir().parent().unwrap())?;
                        let tc = write_toolchain_config(&tmp.path().join("toolchain.kdl"), &pubs)?;
                        assert!(fs::read_to_string(&tc)?.contains("publisher \"demo\""));
                    }
                    Ok(())
                }));
            }

            for h in writers {
                h.join().unwrap()?;
            }
            for h in readers {
                h.join().unwrap()?;
            }
            Ok::<_, anyhow::Error>(())
        })?;

        let policy_text = fs::read_to_string(&policy)?;
        for i in 0..4usize {
            for step in 0..5usize {
                assert!(
                    policy_text.contains(&format!("approve \"apps/p-{i}-{step}\"")),
                    "missing approval for apps/p-{i}-{step}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn store_tree_keeps_the_newest_versions() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let trees = dir.path().join("trees");
        fs::create_dir(&trees)?;
        let store = |version: &str| {
            let next = dir.path().join("next");
            fs::create_dir(&next)?;
            // Build trees may hold directories without write permission.
            fs::create_dir(next.join("sealed"))?;
            fs::write(next.join("sealed/file"), version)?;
            fs::set_permissions(next.join("sealed"), fs::Permissions::from_mode(0o555))?;
            store_tree(&next, &trees, version, 2)
        };
        for version in ["7.3.9-1", "7.3.10-1", "7.3.10-1", "7.3.11-1"] {
            store(version)?;
        }
        let mut kept: Vec<_> = fs::read_dir(&trees)?
            .map(|entry| Ok(entry?.file_name()))
            .collect::<Result<_>>()?;
        kept.sort_unstable();
        assert_eq!(kept, ["7.3.10-1", "7.3.11-1"]);
        remove_tree(&trees)?;
        Ok(())
    }

    #[test]
    fn collect_bundle_manifests_walks_nested_category_dirs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::create_dir_all(root.join("system"))?;
        fs::create_dir_all(root.join("library/sub"))?;
        fs::write(root.join("system/cps.kdl"), "manifest")?;
        fs::write(root.join("library/sub/foo.kdl"), "manifest")?;
        fs::write(root.join("flat.kdl"), "manifest")?;
        fs::write(root.join("system/ignore.txt"), "ignored")?;

        let found = collect_bundle_manifests(root)?;
        let rels: Vec<_> = found
            .iter()
            .map(|p| p.strip_prefix(root).unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(rels, ["flat.kdl", "library/sub/foo.kdl", "system/cps.kdl"]);
        Ok(())
    }
}
