//! Source pinning, single-recipe try builds, full tree builds/publishing, and
//! scratch image verification (`cps tree update-pins | try | build | image`).

use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, File},
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{Context, Result, bail, ensure};
use kdl::KdlDocument;
use sha2::{Digest, Sha256};

use crate::{
    kdl_format::document,
    orchestrate::{RepinRequest, build_order, repin_recipes},
    repo::{PackageInput, PublishRequest, publish_packages},
    transport::https_client,
    tree::{
        TreeContext, UNPINNED_DIGEST, acquire_lock,
        bump::{check_newest_first, resolve_recipe_path},
        copy_dir_all, discover_recipe_files, ensure_keypair, ensure_repository, git_ref_exists,
        git_stdout, kdl_quote, parse_manifest_header, read_current_opt, sha256_file,
        write_published_tsv,
    },
};

/// Options for `cps tree build`.
#[derive(Clone, Debug, Default)]
pub(crate) struct TreeBuildOptions {
    pub(crate) keep_going: bool,
    pub(crate) check_reproducible: bool,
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

    let publishers = active_toolchain_publishers(ctx)?;
    let work = ctx.try_dir.join(&slug);
    if work.exists() {
        fs::remove_dir_all(&work)?;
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
    let scratch = ctx.scratch_dir.join(format!("try-{slug}"));
    let bundle_out = work.join("bundle");
    run_cps_build(
        &scratch,
        &tc_config,
        &worker_cfg,
        &source_cache,
        &builder_key,
        &bundle_out,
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
            fs::write(&policy_path, policy)?;
        }
    }

    let newer_repos = collect_newer_track_repos(ctx)?;

    let track_label = ctx
        .track
        .as_deref()
        .map(|t| format!(" track {t}"))
        .unwrap_or_default();
    eprintln!(
        "==> building new and changed recipes for {}{track_label}",
        ctx.config.publisher
    );

    let work_recipes = ctx.work_dir().join("recipes");
    if work_recipes.exists() {
        fs::remove_dir_all(&work_recipes)?;
    }
    copy_dir_all(&recipes_root, &work_recipes)?;
    write_published_tsv(&ctx.state_dir)?;

    let ordered = plan_recipes(&work_recipes, &opts.targets)?;
    ensure!(!ordered.is_empty(), "no recipes to build");

    let worker_cfg = resolve_worker_config(ctx, &ctx.work_dir())?;
    let mut report = TreeBuildReport::default();

    for recipe in ordered {
        let rel = recipe
            .strip_prefix(&work_recipes)
            .unwrap_or(&recipe)
            .to_path_buf();
        let dir_str = rel
            .parent()
            .unwrap_or(Path::new(""))
            .to_string_lossy()
            .into_owned();
        if recipe.extension().is_some_and(|e| e == "in") {
            report.skipped.push(format!("{dir_str} (template)"));
            continue;
        }
        let outcome = build_and_publish_one(
            ctx,
            &recipe,
            &dir_str,
            &newer_repos,
            &worker_cfg,
            &builder_key,
            &builder_pub,
            &pub_key,
            &policy_path,
            opts.check_reproducible,
        );
        match outcome {
            Ok(BuildOneOutcome::UpToDate) => report.up_to_date.push(dir_str),
            Ok(BuildOneOutcome::Published) => report.published.push(dir_str),
            Err(err) => {
                eprintln!("==> {dir_str} failed: {err:#}");
                report.failed.push(dir_str);
                if !opts.keep_going {
                    break;
                }
            }
        }
    }

    report.catalog = read_current_opt(&repo)?;
    Ok(report)
}

enum BuildOneOutcome {
    UpToDate,
    Published,
}

#[allow(clippy::too_many_arguments)]
fn build_and_publish_one(
    ctx: &TreeContext,
    recipe: &Path,
    dir_str: &str,
    newer_repos: &[PathBuf],
    worker_cfg: &Path,
    builder_key: &Path,
    builder_pub: &Path,
    pub_key: &Path,
    policy_path: &Path,
    check_reproducible: bool,
) -> Result<BuildOneOutcome> {
    let slug = dir_str.replace('/', "-");
    let bundle = ctx.bundles_dir().join(&slug);
    let next = ctx.bundles_dir().join(format!("{slug}.next"));
    let published_stamp = ctx.bundles_dir().join(format!("{slug}.published"));
    let recipe_stamp = ctx.bundles_dir().join(format!("{slug}.recipe"));
    let log_path = ctx.logs_dir().join(format!("{slug}.log"));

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
        return Ok(BuildOneOutcome::UpToDate);
    }

    if ctx.track.is_some() {
        let problems = check_newest_first(recipe, newer_repos)?;
        ensure!(
            problems.is_empty(),
            "newest-first check failed (publish a higher version in rolling/newer tracks first):\n  {}",
            problems.join("\n  ")
        );
    }

    let publishers = active_toolchain_publishers(ctx)?;
    pin_toolchain(recipe, &publishers)?;

    let try_dir = ctx.try_dir.join(&slug);
    let try_key_path = try_dir.join("bundle.key");
    let adopted = if !check_reproducible
        && try_key_path.is_file()
        && fs::read_to_string(&try_key_path)?.trim() == compute_build_key(recipe, worker_cfg)?
    {
        eprintln!("==> adopting the cps tree try build of {dir_str}");
        if try_dir.join("build.log").is_file() {
            fs::copy(try_dir.join("build.log"), &log_path)?;
        }
        if next.exists() {
            fs::remove_dir_all(&next)?;
        }
        fs::rename(try_dir.join("bundle"), &next)?;
        let _ = fs::remove_file(&try_key_path);
        true
    } else {
        false
    };

    if !adopted {
        eprintln!("==> building {dir_str} (log: {})", log_path.display());
        let staging = tempfile::tempdir_in(ctx.work_dir())?;
        let orig_dir = ctx.recipes_root().join(dir_str);
        stage_sources(ctx, &orig_dir, recipe, staging.path())?;

        crate::build::sources::cache_sources(
            recipe,
            &ctx.source_cache_dir(),
            crate::build::sources::SourceInput::Fetch {
                local: Some(staging.path()),
            },
        )
        .with_context(|| format!("source fetch failed for {dir_str}"))?;

        if next.exists() {
            fs::remove_dir_all(&next)?;
        }
        let tc_name = format!(
            "toolchain-{}.kdl",
            &hex::encode(Sha256::digest(
                publishers
                    .iter()
                    .map(|p| format!("{}={}", p.publisher, p.catalog))
                    .collect::<Vec<_>>()
                    .join(" ")
                    .as_bytes()
            ))[..16]
        );
        let tc_config = write_toolchain_config(&ctx.work_dir().join(tc_name), &publishers)?;
        let scratch = ctx.scratch_dir.join("build");
        run_cps_build(
            &scratch,
            &tc_config,
            worker_cfg,
            &ctx.source_cache_dir(),
            builder_key,
            &next,
            recipe,
            &log_path,
            check_reproducible,
        )
        .with_context(|| {
            print_log_tail(&log_path, 25);
            format!("build failed for {dir_str}; see {}", log_path.display())
        })?;
    }

    let manifests_dir = next.join("manifests");
    let mut built_packages = Vec::new();
    for entry in fs::read_dir(&manifests_dir)
        .with_context(|| format!("reading {}", manifests_dir.display()))?
    {
        let path = entry?.path();
        if path.extension().is_none_or(|e| e != "kdl") {
            continue;
        }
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
    Ok(BuildOneOutcome::Published)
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
            for entry in fs::read_dir(&mdir)? {
                let path = entry?.path();
                if path.extension().is_none_or(|e| e != "kdl") {
                    continue;
                }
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
    fs::write(dest, cfg)?;
    Ok(dest.to_path_buf())
}

fn resolve_worker_config(ctx: &TreeContext, work_dir: &Path) -> Result<PathBuf> {
    if let Some(env_cfg) = env::var_os("CPS_WORKER_CONFIG").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(env_cfg));
    }
    let path = work_dir.join("worker.kdl");
    let mut body = String::from("schema-version 1 kind=\"build-worker\"\nworker {\n");
    if let Some(env_pkg) = &ctx.config.worker_environment {
        body.push_str(&format!("    environment {}\n", kdl_quote(env_pkg)));
    }
    body.push_str("}\n");
    fs::create_dir_all(work_dir)?;
    fs::write(&path, body)?;
    Ok(path)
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
    cmd.arg(recipe)
        .env("TMPDIR", scratch)
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));

    let status = cmd.status().context("spawning cps build")?;
    ensure!(status.success(), "cps build exited with {status}");
    Ok(())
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
    fs::write(policy_path, out)?;
    Ok(())
}

fn plan_recipes(work_recipes: &Path, targets: &[String]) -> Result<Vec<PathBuf>> {
    let order = build_order(&[work_recipes.to_path_buf()])?;
    if targets.is_empty() {
        return Ok(order.recipes.into_iter().map(|q| q.recipe).collect());
    }
    let canonical_work = work_recipes.canonicalize()?;
    let rel_dir = |p: &Path| -> String {
        p.canonicalize()
            .unwrap_or_else(|_| p.to_path_buf())
            .parent()
            .unwrap_or(Path::new(""))
            .strip_prefix(&canonical_work)
            .unwrap_or(Path::new(""))
            .to_string_lossy()
            .into_owned()
    };

    let mut after_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for q in &order.recipes {
        let key = rel_dir(&q.recipe);
        let deps = q.after.iter().map(|(dep, _)| rel_dir(dep)).collect();
        after_map.insert(key, deps);
    }

    let mut wanted = BTreeSet::new();
    let mut pending: Vec<String> = targets
        .iter()
        .map(|t| t.trim_end_matches('/').to_owned())
        .collect();
    for t in &pending {
        ensure!(after_map.contains_key(t), "no recipe {t}");
    }
    while let Some(cur) = pending.pop() {
        if !wanted.insert(cur.clone()) {
            continue;
        }
        if let Some(deps) = after_map.get(&cur) {
            pending.extend(deps.iter().cloned());
        }
    }
    Ok(order
        .recipes
        .into_iter()
        .filter(|q| wanted.contains(&rel_dir(&q.recipe)))
        .map(|q| q.recipe)
        .collect())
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
        for line in &all[start..] {
            eprintln!("{line}");
        }
    }
}
