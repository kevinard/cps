//! Upstream release checking for CPS recipe trees via `nvchecker`
//! (`cps tree check-updates`).
//!
//! Reads `upstream-version` and source URLs from every `recipes/CATEGORY/NAME/build.kdl`,
//! falls back to manifest `source-repo` / `homepage` when the download URL is not a
//! recognized forge or registry, applies global tree policy from `<tree>/updates.kdl`
//! and per-recipe strategies from `recipes/CATEGORY/NAME/updates.kdl`, generates
//! `nvchecker.toml` + `old_ver.json`, invokes `nvchecker`, and reports available updates.

use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    env,
    fmt::Write as _,
    fs,
    io::Write as _,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use serde_json::{Map, Value, json};
use url::Url;

use crate::{
    kdl_format::{
        build::{self, BuildRecipe},
        updates::{
            NvValue, RecipeUpdatesConfig, TreeUpdatesConfig, read_recipe_updates_config,
            read_tree_updates_config, toml_quote,
        },
    },
    model::Version,
    tree::{TreeContext, discover_recipe_files},
};

const DEFAULT_EXCLUDE_REGEX: &str = "(?i).*(alpha|beta|rc|pre|dev|nightly|snapshot).*";

/// Output format for `cps tree check-updates`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UpdateFormat {
    Text,
    Markdown,
    Json,
}

/// Options for `cps tree check-updates`.
#[derive(Clone, Debug)]
pub(crate) struct CheckUpdatesOptions {
    pub(crate) policy: Option<PathBuf>,
    pub(crate) keyfile: Option<PathBuf>,
    pub(crate) watchlist_only: bool,
    pub(crate) check_coverage: bool,
    pub(crate) export_config: Option<PathBuf>,
    pub(crate) jobs: usize,
    pub(crate) timeout: Option<u64>,
    pub(crate) recipes: Vec<String>,
}

impl Default for CheckUpdatesOptions {
    fn default() -> Self {
        Self {
            policy: None,
            keyfile: None,
            watchlist_only: false,
            check_coverage: false,
            export_config: None,
            jobs: 20,
            timeout: None,
            recipes: Vec::new(),
        }
    }
}

/// One package with a newer upstream release available.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct PackageUpdate {
    pub(crate) recipe: String,
    pub(crate) current: String,
    pub(crate) latest: String,
    pub(crate) source: String,
}

/// One recipe whose upstream check failed in `nvchecker`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct CheckError {
    pub(crate) recipe: String,
    pub(crate) message: String,
}

/// One recipe with a remote source URL that could not be mapped to an `nvchecker` source.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct UnmappedRecipe {
    pub(crate) recipe: String,
    pub(crate) current: String,
    pub(crate) url: String,
    pub(crate) reason: String,
}

/// Structured result of `cps tree check-updates`.
#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct UpdateReport {
    pub(crate) publisher: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) track: Option<String>,
    pub(crate) total_recipes: usize,
    pub(crate) checked: usize,
    pub(crate) up_to_date: usize,
    pub(crate) ignored: usize,
    pub(crate) no_remote_source: usize,
    pub(crate) watchlist_updates: Vec<PackageUpdate>,
    pub(crate) updates: Vec<PackageUpdate>,
    pub(crate) errors: Vec<CheckError>,
    pub(crate) unmapped: Vec<UnmappedRecipe>,
}

struct PlannedChecks {
    total_recipes: usize,
    ignored: usize,
    no_remote_source: usize,
    entries: BTreeMap<String, PlannedEntry>,
    unmapped: Vec<UnmappedRecipe>,
}

struct PlannedEntry {
    current: String,
    watchlist: bool,
    props: BTreeMap<String, NvValue>,
}

struct ManifestHints {
    source_repo: Option<Url>,
    homepage: Option<Url>,
}

/// Validate `<tree>/updates.kdl` and every `recipes/*/*/updates.kdl` if present:
/// check syntax, verify every recipe referenced in tree policy exists, and reject
/// recipes that are both in `watchlist` and marked `ignore=#true`. Called by `cps tree lint`.
pub(crate) fn validate_updates_config(ctx: &TreeContext) -> Result<Vec<String>> {
    let mut errors = Vec::new();
    let recipes_root = ctx.recipes_root();
    let recipe_files = discover_recipe_files(&recipes_root)?;
    let mut known = BTreeSet::new();
    let mut recipe_dirs = Vec::new();
    for file in recipe_files {
        if file.extension().is_some_and(|e| e == "in") {
            continue;
        }
        if let Some(id) = recipe_id_from_path(&recipes_root, &file) {
            known.insert(id.clone());
            if let Some(dir) = file.parent() {
                recipe_dirs.push((id, dir.to_path_buf()));
            }
        }
    }

    let tree_path = ctx.root.join("updates.kdl");
    let tree_cfg = if tree_path.is_file() {
        match read_tree_updates_config(&tree_path) {
            Ok(cfg) => {
                for id in cfg.watchlist.iter().chain(cfg.ignore.iter()) {
                    if !known.contains(id) {
                        errors.push(format!("updates.kdl: unknown recipe {id:?}"));
                    }
                }
                Some(cfg)
            }
            Err(err) => {
                errors.push(format!("updates.kdl: {err:#}"));
                None
            }
        }
    } else {
        None
    };

    for (id, dir) in recipe_dirs {
        let per_recipe = dir.join("updates.kdl");
        if !per_recipe.is_file() {
            continue;
        }
        let rel = per_recipe
            .strip_prefix(&ctx.root)
            .unwrap_or(&per_recipe)
            .display()
            .to_string();
        match read_recipe_updates_config(&per_recipe) {
            Ok(rcfg) => {
                if rcfg.ignore
                    && tree_cfg
                        .as_ref()
                        .is_some_and(|t| t.watchlist.contains(&id))
                {
                    errors.push(format!(
                        "{rel}: recipe {id:?} is ignored here but listed in updates.kdl watchlist"
                    ));
                }
            }
            Err(err) => errors.push(format!("{rel}: {err:#}")),
        }
    }

    Ok(errors)
}

/// Check recipes in `ctx` for newer upstream releases using `nvchecker`.
pub(crate) fn check_updates(
    ctx: &TreeContext,
    opts: &CheckUpdatesOptions,
) -> Result<UpdateReport> {
    let cfg = load_tree_policy(ctx, opts.policy.as_deref())?;
    let planned = plan_checks(ctx, &cfg, opts)?;

    let mut report = UpdateReport {
        publisher: ctx.config.publisher.clone(),
        track: ctx.track.clone(),
        total_recipes: planned.total_recipes,
        checked: planned.entries.len(),
        up_to_date: 0,
        ignored: planned.ignored,
        no_remote_source: planned.no_remote_source,
        watchlist_updates: Vec::new(),
        updates: Vec::new(),
        errors: Vec::new(),
        unmapped: planned.unmapped,
    };

    if opts.check_coverage {
        return Ok(report);
    }

    let nv_dir = ctx.cache.join("nvchecker");
    let old_ver_path = nv_dir.join("old_ver.json");
    let new_ver_path = nv_dir.join("new_ver.json");

    if let Some(export_path) = &opts.export_config {
        let toml = render_nvchecker_toml(
            &planned.entries,
            &old_ver_path,
            &new_ver_path,
            None,
            opts.jobs,
            opts.timeout,
        );
        if let Some(parent) = export_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        fs::write(export_path, toml)
            .with_context(|| format!("writing {}", export_path.display()))?;
        return Ok(report);
    }

    if planned.entries.is_empty() {
        return Ok(report);
    }

    fs::create_dir_all(&nv_dir).with_context(|| format!("creating {}", nv_dir.display()))?;
    write_old_ver_json(&old_ver_path, &planned.entries)?;
    let _ = fs::remove_file(&new_ver_path);

    let temp_keyfile = if opts.keyfile.is_none() {
        build_env_keyfile()?
    } else {
        None
    };
    let effective_keyfile = opts
        .keyfile
        .as_deref()
        .or_else(|| temp_keyfile.as_ref().map(|f| f.path()));

    let config_path = nv_dir.join("config.toml");
    let toml = render_nvchecker_toml(
        &planned.entries,
        &old_ver_path,
        &new_ver_path,
        effective_keyfile,
        opts.jobs,
        opts.timeout,
    );
    fs::write(&config_path, toml).with_context(|| format!("writing {}", config_path.display()))?;

    let output = Command::new("nvchecker")
        .arg("--logger")
        .arg("json")
        .arg("-c")
        .arg(&config_path)
        // Use Git smart-HTTP protocol v0 so `git ls-remote` reads cached `/info/refs`
        // instead of spawning slow server-side upload-pack v2 on hosts like git.kernel.org.
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "protocol.version")
        .env("GIT_CONFIG_VALUE_0", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                anyhow::anyhow!(
                    "nvchecker is not installed or not on PATH; install nvchecker \
                     (for example `pacman -S nvchecker` or `pip install nvchecker`)"
                )
            } else {
                anyhow::Error::from(err).context("running nvchecker")
            }
        })?;

    let mut logged_errors = parse_nvchecker_json_errors(&output.stdout);
    logged_errors.extend(parse_nvchecker_json_errors(&output.stderr));

    if !new_ver_path.is_file() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        bail!(
            "nvchecker exited with {} without producing {}\n{}{}",
            output.status,
            new_ver_path.display(),
            stderr,
            stdout
        );
    }

    let new_versions = read_new_ver_json(&new_ver_path)?;
    evaluate_results(&planned.entries, &new_versions, &logged_errors, &mut report);

    Ok(report)
}

/// Format an `UpdateReport` as text, GitHub-flavored Markdown, or JSON.
pub(crate) fn render_report(report: &UpdateReport, format: UpdateFormat) -> Result<String> {
    match format {
        UpdateFormat::Json => Ok(serde_json::to_string_pretty(report)?),
        UpdateFormat::Text => Ok(render_text(report)),
        UpdateFormat::Markdown => Ok(render_markdown(report)),
    }
}

fn load_tree_policy(ctx: &TreeContext, explicit: Option<&Path>) -> Result<TreeUpdatesConfig> {
    match explicit {
        Some(path) => read_tree_updates_config(path),
        None => {
            let default = ctx.root.join("updates.kdl");
            if default.is_file() {
                read_tree_updates_config(&default)
            } else {
                Ok(TreeUpdatesConfig::default())
            }
        }
    }
}

fn load_recipe_updates(recipe_dir: &Path) -> Result<Option<RecipeUpdatesConfig>> {
    let path = recipe_dir.join("updates.kdl");
    if path.is_file() {
        Ok(Some(read_recipe_updates_config(&path)?))
    } else {
        Ok(None)
    }
}

fn recipe_id_from_path(recipes_root: &Path, build_kdl: &Path) -> Option<String> {
    let dir = build_kdl.parent()?;
    let rel = dir.strip_prefix(recipes_root).ok()?;
    let text = rel.to_string_lossy().replace('\\', "/");
    if text.contains('/') { Some(text) } else { None }
}

fn plan_checks(
    ctx: &TreeContext,
    cfg: &TreeUpdatesConfig,
    opts: &CheckUpdatesOptions,
) -> Result<PlannedChecks> {
    let recipes_root = ctx.recipes_root();
    let files = discover_recipe_files(&recipes_root)?;
    let filter: BTreeSet<String> = opts
        .recipes
        .iter()
        .map(|r| r.trim_matches('/').to_owned())
        .collect();

    let mut known = BTreeSet::new();
    let mut planned = PlannedChecks {
        total_recipes: 0,
        ignored: 0,
        no_remote_source: 0,
        entries: BTreeMap::new(),
        unmapped: Vec::new(),
    };

    for file in files {
        if file.extension().is_some_and(|e| e == "in") {
            continue;
        }
        let Some(id) = recipe_id_from_path(&recipes_root, &file) else {
            continue;
        };
        known.insert(id.clone());

        if !filter.is_empty() && !filter.contains(&id) {
            continue;
        }
        let is_watchlist = cfg.watchlist.contains(&id);
        if opts.watchlist_only && !is_watchlist {
            continue;
        }

        planned.total_recipes += 1;

        let recipe_dir = file.parent().unwrap_or(&recipes_root);
        let recipe_updates = load_recipe_updates(recipe_dir)?;

        if cfg.ignore.contains(&id) || recipe_updates.as_ref().is_some_and(|u| u.ignore) {
            planned.ignored += 1;
            continue;
        }

        let (_, recipe) =
            build::read(&file).with_context(|| format!("reading recipe {}", file.display()))?;
        let current = current_upstream_version(&recipe, &id)?;

        let override_props = recipe_updates.as_ref().map(|u| &u.props);
        let override_has_source = override_props.is_some_and(|p| p.contains_key("source"));

        if override_has_source {
            let mut props = override_props.cloned().unwrap_or_default();
            apply_default_prerelease_filter(&mut props, &current, false);
            planned.entries.insert(
                id,
                PlannedEntry {
                    current,
                    watchlist: is_watchlist,
                    props,
                },
            );
            continue;
        }

        let primary = select_primary_remote_source(&recipe, &id, &current);
        let Some((source_name, primary_url)) = primary else {
            planned.no_remote_source += 1;
            continue;
        };

        let inferred = if is_git_commit_url(&primary_url) {
            Err("source URL is pinned to a Git commit SHA; add updates.kdl in the recipe directory or ignore it"
                .to_owned())
        } else if let Some(props) = infer_from_download_url(
            &primary_url,
            &source_name,
            &current,
            &cfg.directory_hosts,
        ) {
            Ok((props, true))
        } else {
            let hints = read_primary_manifest_hints(recipe_dir, &recipe, &id);
            if let Some(props) = infer_from_manifest_hints(&hints) {
                Ok((props, false))
            } else {
                Err(format!(
                    "unrecognized upstream host {}; add updates.kdl in the recipe directory, directory-host in updates.kdl, or source-repo in the manifest",
                    primary_url.host_str().unwrap_or("<none>")
                ))
            }
        };

        match inferred {
            Ok((mut props, tag_known)) => {
                if let Some(extra) = override_props {
                    for (k, v) in extra {
                        props.insert(k.clone(), v.clone());
                    }
                }
                apply_default_prerelease_filter(&mut props, &current, tag_known);
                planned.entries.insert(
                    id,
                    PlannedEntry {
                        current,
                        watchlist: is_watchlist,
                        props,
                    },
                );
            }
            Err(reason) => {
                planned.unmapped.push(UnmappedRecipe {
                    recipe: id,
                    current,
                    url: primary_url.to_string(),
                    reason,
                });
            }
        }
    }

    for target in &filter {
        ensure!(known.contains(target), "unknown recipe {target:?}");
    }

    Ok(planned)
}

fn current_upstream_version(recipe: &BuildRecipe, id: &str) -> Result<String> {
    let rv = recipe
        .version
        .as_ref()
        .with_context(|| format!("recipe {id} has no version node"))?;
    if let Some(up) = &rv.upstream {
        return Ok(up.clone());
    }
    let full = rv.version.to_string();
    let without_epoch = full.split_once(':').map_or(full.as_str(), |(_, r)| r);
    let upstream = without_epoch
        .rsplit_once('-')
        .map_or(without_epoch, |(u, _)| u);
    Ok(upstream.to_owned())
}

/// Choose the primary upstream tarball/archive source from a recipe's `sources` map.
///
/// `BuildRecipe::sources` is a `BTreeMap` (alphabetical), so recipes with multiple
/// remote sources (such as `system/kernel-unsigned` with `linux-*.tar.xz` and
/// `rust-src-*.tar.xz`, or `library/glib` with `glib-*` and `gobject-introspection-*`)
/// need ranking rather than taking the first alphabetical entry.
fn select_primary_remote_source(
    recipe: &BuildRecipe,
    recipe_id: &str,
    current_version: &str,
) -> Option<(String, Url)> {
    let short_name = recipe_id
        .rsplit_once('/')
        .map_or(recipe_id, |(_, name)| name)
        .to_ascii_lowercase();
    let mut candidates: Vec<(i32, &str, &Url)> = Vec::new();

    for (name, src) in &recipe.sources {
        let Some(url) = src.urls.first() else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        let mut score = 0i32;

        // Demote auxiliary artifacts.
        if lower.ends_with(".patch")
            || lower.contains(".patch.")
            || lower.ends_with(".diff")
            || lower.contains(".diff.")
            || lower.ends_with(".asc")
            || lower.ends_with(".sig")
            || lower.ends_with(".sign")
            || lower.contains("-tests.")
            || lower.contains("-docs.")
            || lower.contains("-doc.")
            || lower.contains("_docs.")
            || lower.contains("_doc.")
        {
            score -= 100;
        }
        if lower.contains("vendor") {
            score -= 50;
        }

        if !current_version.is_empty() && name.contains(current_version) {
            score += 30;
        }
        if lower.starts_with(&short_name) {
            score += 20;
        } else if lower.contains(&short_name) {
            score += 10;
        }

        candidates.push((score, name.as_str(), url));
    }

    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    candidates
        .first()
        .map(|(_, name, url)| ((*name).to_owned(), (*url).clone()))
}

fn read_primary_manifest_hints(
    recipe_dir: &Path,
    recipe: &BuildRecipe,
    recipe_id: &str,
) -> ManifestHints {
    let mut fallback = None;
    for pin in &recipe.manifests {
        let path = recipe_dir.join(&pin.path);
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(tpl) = build::parse_template(&text, recipe) else {
            continue;
        };
        let hints = ManifestHints {
            source_repo: tpl
                .manifest
                .source_repo
                .as_deref()
                .and_then(|u| Url::parse(u).ok()),
            homepage: tpl
                .manifest
                .homepage
                .as_deref()
                .and_then(|u| Url::parse(u).ok()),
        };
        if tpl.manifest.name == recipe_id {
            return hints;
        }
        if fallback.is_none() {
            fallback = Some(hints);
        }
    }
    fallback.unwrap_or(ManifestHints {
        source_repo: None,
        homepage: None,
    })
}

fn is_git_commit_url(url: &Url) -> bool {
    url.path_segments().into_iter().flatten().any(|seg| {
        let stem = strip_archive_ext(seg);
        stem.len() == 40 && stem.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

fn strip_archive_ext(name: &str) -> &str {
    for ext in [
        ".tar.xz",
        ".tar.gz",
        ".tar.bz2",
        ".tar.zst",
        ".tar.lz",
        ".tgz",
        ".tbz2",
        ".txz",
        ".zip",
        ".gem",
        ".whl",
    ] {
        if let Some(stem) = name.strip_suffix(ext) {
            return stem;
        }
    }
    name
}

/// Infer an `nvchecker` table from a recipe's primary download URL using only
/// generic forge, package registry, Git snapshot, and repo-configured directory rules.
fn infer_from_download_url(
    url: &Url,
    source_name: &str,
    current_version: &str,
    directory_hosts: &BTreeSet<String>,
) -> Option<BTreeMap<String, NvValue>> {
    let host = url.host_str()?.to_ascii_lowercase();
    let path = url.path();

    // 1. GitHub / codeload.github.com
    if matches!(host.as_str(), "github.com" | "codeload.github.com") {
        return infer_github(url, current_version);
    }

    // 2. GitLab instances (known hosts or self-hosted GitLab `/-/archive/` / `/-/releases/` URLs)
    if is_gitlab_host(&host)
        || path.contains("/-/archive/")
        || path.contains("/-/releases/")
    {
        return infer_gitlab(url, &host, current_version);
    }

    // 3. Codeberg (Gitea)
    if host == "codeberg.org" {
        return infer_codeberg(url, current_version);
    }

    // 4. SourceHut git archives (`https://git.sr.ht/~user/repo/archive/<tag>.tar.gz`)
    if host == "git.sr.ht" {
        return infer_sourcehut(url, current_version);
    }

    // 5. cgit / gitweb snapshot URLs (`https://.../repo.git/snapshot/...`)
    if let Some(props) = infer_git_snapshot(url, source_name, current_version) {
        return Some(props);
    }

    // 6. PyPI (`files.pythonhosted.org` or `pypi.org/packages/...`)
    if host == "files.pythonhosted.org"
        || (host == "pypi.org" && path.starts_with("/packages/"))
    {
        let dist = extract_dist_name(source_name, current_version)?;
        let mut p = BTreeMap::new();
        p.insert("source".into(), NvValue::String("pypi".into()));
        p.insert("pypi".into(), NvValue::String(dist));
        return Some(p);
    }

    // 7. CPAN
    if matches!(host.as_str(), "cpan.metacpan.org" | "www.cpan.org") {
        let dist = extract_dist_name(source_name, current_version)?;
        let mut p = BTreeMap::new();
        p.insert("source".into(), NvValue::String("cpan".into()));
        p.insert("cpan".into(), NvValue::String(dist));
        return Some(p);
    }

    // 8. RubyGems
    if host == "rubygems.org" {
        let gem = extract_dist_name(source_name, current_version)?;
        let mut p = BTreeMap::new();
        p.insert("source".into(), NvValue::String("gems".into()));
        p.insert("gems".into(), NvValue::String(gem));
        return Some(p);
    }

    // 9. Repo-configured flat HTML directory-listing hosts (`directory-host` in updates.kdl)
    if directory_hosts.contains(&host) {
        return infer_directory_regex(url, source_name, current_version);
    }

    None
}

fn infer_from_manifest_hints(hints: &ManifestHints) -> Option<BTreeMap<String, NvValue>> {
    if let Some(repo_url) = &hints.source_repo
        && let Some(props) = infer_from_repo_url(repo_url, true)
    {
        return Some(props);
    }
    if let Some(hp_url) = &hints.homepage
        && let Some(props) = infer_from_repo_url(hp_url, false)
    {
        return Some(props);
    }
    None
}

/// Infer an `nvchecker` table from a canonical repository URL (`source-repo` or forge `homepage`).
fn infer_from_repo_url(url: &Url, allow_generic_git: bool) -> Option<BTreeMap<String, NvValue>> {
    let host = url.host_str()?.to_ascii_lowercase();
    let segs: Vec<&str> = url
        .path_segments()?
        .filter(|s| !s.is_empty())
        .collect();

    if host == "github.com" && segs.len() >= 2 {
        let owner = segs[0];
        let repo = segs[1].strip_suffix(".git").unwrap_or(segs[1]);
        if !matches!(owner, "orgs" | "topics" | "collections" | "sponsors") {
            let mut p = BTreeMap::new();
            p.insert("source".into(), NvValue::String("github".into()));
            p.insert("github".into(), NvValue::String(format!("{owner}/{repo}")));
            p.insert("use_max_tag".into(), NvValue::Bool(true));
            return Some(p);
        }
    }

    if is_gitlab_host(&host) && segs.len() >= 2 {
        let proj = extract_gitlab_project(&segs)?;
        let mut p = BTreeMap::new();
        p.insert("source".into(), NvValue::String("gitlab".into()));
        p.insert("gitlab".into(), NvValue::String(proj));
        if host != "gitlab.com" {
            p.insert("host".into(), NvValue::String(host));
        }
        p.insert("use_max_tag".into(), NvValue::Bool(true));
        return Some(p);
    }

    if host == "codeberg.org" && segs.len() >= 2 {
        let owner = segs[0];
        let repo = segs[1].strip_suffix(".git").unwrap_or(segs[1]);
        let mut p = BTreeMap::new();
        p.insert("source".into(), NvValue::String("gitea".into()));
        p.insert("host".into(), NvValue::String("codeberg.org".into()));
        p.insert("gitea".into(), NvValue::String(format!("{owner}/{repo}")));
        p.insert("use_max_tag".into(), NvValue::Bool(true));
        return Some(p);
    }

    if allow_generic_git {
        let mut p = BTreeMap::new();
        p.insert("source".into(), NvValue::String("git".into()));
        p.insert("git".into(), NvValue::String(url.to_string()));
        p.insert("use_max_tag".into(), NvValue::Bool(true));
        return Some(p);
    }

    None
}

fn infer_github(url: &Url, current_version: &str) -> Option<BTreeMap<String, NvValue>> {
    let segs: Vec<&str> = url
        .path_segments()?
        .filter(|s| !s.is_empty())
        .collect();
    if segs.len() < 2 {
        return None;
    }
    let owner = segs[0];
    let repo = segs[1].strip_suffix(".git").unwrap_or(segs[1]);
    let mut p = BTreeMap::new();
    p.insert("source".into(), NvValue::String("github".into()));
    p.insert("github".into(), NvValue::String(format!("{owner}/{repo}")));

    // /owner/repo/releases/download/<tag>/<asset>
    if segs.len() >= 5 && segs[2] == "releases" && segs[3] == "download" {
        p.insert("use_latest_release".into(), NvValue::Bool(true));
        apply_tag_transform(&mut p, segs[4], current_version);
        return Some(p);
    }

    // /owner/repo/archive/refs/tags/<tag>.tar.gz  or  /owner/repo/archive/<tag>.tar.gz
    // codeload: /owner/repo/tar.gz/refs/tags/<tag>  or  /owner/repo/tar.gz/<tag>
    p.insert("use_max_tag".into(), NvValue::Bool(true));
    let tag = if segs.len() >= 6 && segs[2] == "archive" && segs[3] == "refs" && segs[4] == "tags"
    {
        Some(strip_archive_ext(segs[5]))
    } else if segs.len() >= 4 && segs[2] == "archive" {
        Some(strip_archive_ext(segs[3]))
    } else if segs.len() >= 6
        && matches!(segs[2], "tar.gz" | "zip")
        && segs[3] == "refs"
        && segs[4] == "tags"
    {
        Some(segs[5])
    } else if segs.len() >= 4 && matches!(segs[2], "tar.gz" | "zip") {
        Some(segs[3])
    } else {
        None
    };
    if let Some(tag) = tag {
        apply_tag_transform(&mut p, tag, current_version);
    }
    Some(p)
}

fn is_gitlab_host(host: &str) -> bool {
    host == "gitlab.com" || host.starts_with("gitlab.")
}

fn extract_gitlab_project(segs: &[&str]) -> Option<String> {
    // GitLab API generic package URLs: `/api/v4/projects/<id-or-encoded-path>/packages/...`
    if segs.len() >= 4 && segs[0] == "api" && segs[1] == "v4" && segs[2] == "projects" {
        return Some(segs[3].replace("%2F", "/").replace("%2f", "/"));
    }
    if let Some(pos) = segs.iter().position(|s| *s == "-")
        && pos >= 2
    {
        return Some(segs[..pos].join("/"));
    }
    if let Some(pos) = segs.iter().position(|s| *s == "uploads")
        && pos >= 2
    {
        return Some(segs[..pos].join("/"));
    }
    if segs.len() >= 2 {
        let last = segs[1].strip_suffix(".git").unwrap_or(segs[1]);
        return Some(format!("{}/{last}", segs[0]));
    }
    None
}

fn infer_gitlab(url: &Url, host: &str, current_version: &str) -> Option<BTreeMap<String, NvValue>> {
    let segs: Vec<&str> = url
        .path_segments()?
        .filter(|s| !s.is_empty())
        .collect();
    let proj = extract_gitlab_project(&segs)?;
    let mut p = BTreeMap::new();
    p.insert("source".into(), NvValue::String("gitlab".into()));
    p.insert("gitlab".into(), NvValue::String(proj));
    if host != "gitlab.com" {
        p.insert("host".into(), NvValue::String(host.to_owned()));
    }
    p.insert("use_max_tag".into(), NvValue::Bool(true));

    if let Some(dash) = segs.iter().position(|s| *s == "-")
        && segs.len() > dash + 2
        && matches!(segs[dash + 1], "archive" | "releases")
    {
        apply_tag_transform(&mut p, segs[dash + 2], current_version);
    } else if segs.len() >= 8
        && segs[0] == "api"
        && segs[1] == "v4"
        && segs[2] == "projects"
        && segs[4] == "packages"
        && segs[5] == "generic"
    {
        apply_tag_transform(&mut p, segs[7], current_version);
    }
    Some(p)
}

fn infer_codeberg(url: &Url, current_version: &str) -> Option<BTreeMap<String, NvValue>> {
    let segs: Vec<&str> = url
        .path_segments()?
        .filter(|s| !s.is_empty())
        .collect();
    if segs.len() < 2 {
        return None;
    }
    let owner = segs[0];
    let repo = segs[1].strip_suffix(".git").unwrap_or(segs[1]);
    let mut p = BTreeMap::new();
    p.insert("source".into(), NvValue::String("gitea".into()));
    p.insert("host".into(), NvValue::String("codeberg.org".into()));
    p.insert("gitea".into(), NvValue::String(format!("{owner}/{repo}")));
    p.insert("use_max_tag".into(), NvValue::Bool(true));

    if segs.len() >= 5 && segs[2] == "releases" && segs[3] == "download" {
        apply_tag_transform(&mut p, segs[4], current_version);
    } else if segs.len() >= 4 && segs[2] == "archive" {
        apply_tag_transform(&mut p, strip_archive_ext(segs[3]), current_version);
    }
    Some(p)
}

fn infer_sourcehut(url: &Url, current_version: &str) -> Option<BTreeMap<String, NvValue>> {
    let segs: Vec<&str> = url
        .path_segments()?
        .filter(|s| !s.is_empty())
        .collect();
    if segs.len() < 2 || !segs[0].starts_with('~') {
        return None;
    }
    let repo_url = format!("https://git.sr.ht/{}/{}", segs[0], segs[1]);
    let mut p = BTreeMap::new();
    p.insert("source".into(), NvValue::String("git".into()));
    p.insert("git".into(), NvValue::String(repo_url));
    p.insert("use_max_tag".into(), NvValue::Bool(true));
    if segs.len() >= 4 && segs[2] == "archive" {
        apply_tag_transform(&mut p, strip_archive_ext(segs[3]), current_version);
    }
    Some(p)
}

fn infer_git_snapshot(
    url: &Url,
    source_name: &str,
    current_version: &str,
) -> Option<BTreeMap<String, NvValue>> {
    let path = url.path();
    let idx = path.find(".git/snapshot/")?;
    let mut repo_url = url.clone();
    repo_url.set_path(&path[..idx + 4]);
    repo_url.set_query(None);
    repo_url.set_fragment(None);

    let mut p = BTreeMap::new();
    p.insert("source".into(), NvValue::String("git".into()));
    p.insert("git".into(), NvValue::String(repo_url.to_string()));
    p.insert("use_max_tag".into(), NvValue::Bool(true));
    let stem = strip_archive_ext(source_name);
    if stem.ends_with(current_version) && stem.len() > current_version.len() {
        let before = &stem[..stem.len() - current_version.len()];
        if before.ends_with('v') && !before.ends_with("-v") {
            p.insert("prefix".into(), NvValue::String("v".into()));
        }
    }
    Some(p)
}

/// Detect tag prefix (e.g. `v`, `openssl-`, `R_`) and separator rewriting (`_` -> `.`)
/// by matching the exact tag used in `build.kdl`'s URL against `current_version`.
fn apply_tag_transform(props: &mut BTreeMap<String, NvValue>, tag: &str, current_version: &str) {
    if tag.is_empty() || current_version.is_empty() || tag == current_version {
        return;
    }
    if let Some(prefix) = tag.strip_suffix(current_version) {
        if !prefix.is_empty() {
            props.insert("prefix".into(), NvValue::String(prefix.to_owned()));
        }
        return;
    }
    if current_version.contains('.') {
        let underscored = current_version.replace('.', "_");
        if let Some(prefix) = tag.strip_suffix(&underscored) {
            if !prefix.is_empty() {
                props.insert("prefix".into(), NvValue::String(prefix.to_owned()));
            }
            props.insert("from_pattern".into(), NvValue::String("_".into()));
            props.insert("to_pattern".into(), NvValue::String(".".into()));
            return;
        }
        let dashed = current_version.replace('.', "-");
        if let Some(prefix) = tag.strip_suffix(&dashed) {
            if !prefix.is_empty() {
                props.insert("prefix".into(), NvValue::String(prefix.to_owned()));
            }
            props.insert("from_pattern".into(), NvValue::String("-".into()));
            props.insert("to_pattern".into(), NvValue::String(".".into()));
        }
    }
}

fn extract_dist_name(filename: &str, current_version: &str) -> Option<String> {
    let base = strip_archive_ext(filename);
    if !current_version.is_empty() {
        for sep in ["-", "_", "-v", "_v"] {
            let needle = format!("{sep}{current_version}");
            if let Some(idx) = base.rfind(&needle)
                && idx > 0
            {
                return Some(base[..idx].to_owned());
            }
        }
    }
    // Fallback: strip trailing -<digit>...
    let bytes = base.as_bytes();
    for i in 1..bytes.len().saturating_sub(1) {
        if matches!(bytes[i], b'-' | b'_') && bytes[i + 1].is_ascii_digit() {
            return Some(base[..i].to_owned());
        }
    }
    None
}

fn infer_directory_regex(
    url: &Url,
    source_name: &str,
    current_version: &str,
) -> Option<BTreeMap<String, NvValue>> {
    let path = url.path();
    let slash = path.rfind('/')?;
    let parent_path = &path[..=slash];
    let parent_seg = parent_path.trim_end_matches('/').rsplit('/').next()?;

    // If the parent directory itself is a version or series directory (e.g. /6.11/ or /161.0.1/),
    // scraping the parent directory would miss newer series; leave it for an explicit override.
    if looks_like_version_segment(parent_seg) {
        return None;
    }

    let base = strip_archive_ext(source_name);
    let idx = base.rfind(current_version)?;
    if idx == 0 {
        return None;
    }
    let stem = &base[..idx];
    let escaped_stem = regex_escape(stem);
    let ver_re = if current_version.len() == 8
        && current_version.bytes().all(|b| b.is_ascii_digit())
    {
        r"\d{8}"
    } else if current_version.len() >= 5
        && current_version.as_bytes()[..4]
            .iter()
            .all(u8::is_ascii_digit)
        && current_version.as_bytes()[4..]
            .iter()
            .all(u8::is_ascii_lowercase)
    {
        r"\d{4}[a-z]+"
    } else if current_version.contains('.') && has_patch_suffix(current_version) {
        r"\d+(?:\.\d+)+p\d+"
    } else if current_version.contains('.') {
        r"\d+(?:\.\d+)+(?:-?\d+)?"
    } else {
        r"\d+"
    };

    let mut parent_url = url.clone();
    parent_url.set_path(parent_path);
    parent_url.set_query(None);
    parent_url.set_fragment(None);

    let mut p = BTreeMap::new();
    p.insert("source".into(), NvValue::String("regex".into()));
    p.insert("url".into(), NvValue::String(parent_url.to_string()));
    p.insert(
        "regex".into(),
        NvValue::String(format!(
            r"{escaped_stem}({ver_re})\.(?:tar\.(?:xz|gz|bz2|zst|lz)|tgz|tbz2|txz|zip)"
        )),
    );
    Some(p)
}

fn has_patch_suffix(version: &str) -> bool {
    let Some((_, tail)) = version.rsplit_once('p') else {
        return false;
    };
    !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit())
}

fn looks_like_version_segment(seg: &str) -> bool {
    let s = seg.strip_prefix('v').unwrap_or(seg);
    !s.is_empty()
        && s.as_bytes()[0].is_ascii_digit()
        && s.bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'_'))
}

fn regex_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(
            ch,
            '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn is_prerelease_version(ver: &str) -> bool {
    let lower = ver.to_ascii_lowercase();
    ["alpha", "beta", "rc", "pre", "dev", "nightly", "snapshot"]
        .iter()
        .any(|tok| lower.contains(tok))
}

fn apply_default_prerelease_filter(
    props: &mut BTreeMap<String, NvValue>,
    current_version: &str,
    tag_known: bool,
) {
    if props.contains_key("exclude_regex")
        || props.contains_key("include_regex")
        || props.contains_key("branch")
        || is_prerelease_version(current_version)
    {
        return;
    }

    // For tag-scraping forge sources whose exact tag prefix came from `build.kdl`'s URL
    // (`tag_known`), constrain tags to match the recipe's version shape so unrelated
    // historical tags (e.g. 8-digit dates or internal CI tags) are ignored automatically.
    let is_forge_max_tag = tag_known
        && props.get("use_max_tag") == Some(&NvValue::Bool(true))
        && !props.contains_key("from_pattern")
        && matches!(
            props.get("source"),
            Some(NvValue::String(s)) if matches!(s.as_str(), "github" | "gitlab" | "gitea")
        );
    if is_forge_max_tag
        && let Some(include) = build_tag_include_regex(props, current_version)
    {
        props.insert("include_regex".into(), NvValue::String(include));
        return;
    }

    props.insert(
        "exclude_regex".into(),
        NvValue::String(DEFAULT_EXCLUDE_REGEX.to_owned()),
    );
}

/// Build an `include_regex` matching the recipe's tag prefix and numeric version shape.
fn build_tag_include_regex(
    props: &BTreeMap<String, NvValue>,
    current_version: &str,
) -> Option<String> {
    if current_version.is_empty() {
        return None;
    }
    let prefix = match props.get("prefix") {
        Some(NvValue::String(p)) => regex_escape(p),
        _ => String::new(),
    };

    // 8-digit date versions like `20261106`.
    if current_version.len() == 8 && current_version.bytes().all(|b| b.is_ascii_digit()) {
        return Some(format!(r"{prefix}\d{{8}}"));
    }

    // Pure dotted numeric versions (e.g. `2.24.1`, `26.3.5`, `262.2`, `4.6`, `112`).
    let parts: Vec<&str> = current_version.split('.').collect();
    if parts
        .iter()
        .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    {
        let first_len = parts[0].len();
        if first_len > 4 {
            return None;
        }
        let has_leading_zero = parts
            .iter()
            .any(|p| p.len() > 1 && p.starts_with('0'));
        let tail_part = if has_leading_zero {
            r"\d+"
        } else {
            r"(?:0|[1-9]\d*)"
        };
        if parts.len() == 1 {
            return Some(format!(r"{prefix}(?:0|[1-9]\d{{0,3}})"));
        }
        // Require at least one dot when the recipe uses 3+ components (so `2.24.1` never
        // matches a single integer tag), while allowing 2-part versions like `systemd` `262.2`
        // to match the next single-number major (`263`).
        let dot_repeat = if parts.len() >= 3 { "+" } else { "*" };
        return Some(format!(
            r"{prefix}(?:0|[1-9]\d{{0,3}})(?:\.{tail_part}){dot_repeat}"
        ));
    }

    None
}

fn render_nvchecker_toml(
    entries: &BTreeMap<String, PlannedEntry>,
    old_ver: &Path,
    new_ver: &Path,
    keyfile: Option<&Path>,
    jobs: usize,
    timeout: Option<u64>,
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "[__config__]");
    let _ = writeln!(out, "oldver = {}", toml_quote(&old_ver.display().to_string()));
    let _ = writeln!(out, "newver = {}", toml_quote(&new_ver.display().to_string()));
    let _ = writeln!(out, "max_concurrency = {jobs}");
    if let Some(t) = timeout {
        let _ = writeln!(out, "timeout = {t}");
    }
    if let Some(kf) = keyfile {
        let _ = writeln!(out, "keyfile = {}", toml_quote(&kf.display().to_string()));
    }

    for (id, entry) in entries {
        let _ = writeln!(out);
        let _ = writeln!(out, "[{}]", toml_quote(id));
        for (k, v) in &entry.props {
            let _ = writeln!(out, "{k} = {}", v.to_toml());
        }
    }
    out
}

fn write_old_ver_json(path: &Path, entries: &BTreeMap<String, PlannedEntry>) -> Result<()> {
    let mut data = Map::new();
    for (id, entry) in entries {
        data.insert(id.clone(), json!({ "version": entry.current }));
    }
    let doc = json!({
        "version": 2,
        "data": data,
    });
    fs::write(path, serde_json::to_vec_pretty(&doc)?)
        .with_context(|| format!("writing {}", path.display()))
}

fn build_env_keyfile() -> Result<Option<tempfile::NamedTempFile>> {
    let gh = env::var("GITHUB_TOKEN").ok().filter(|v| !v.is_empty());
    let gl = env::var("GITLAB_TOKEN").ok().filter(|v| !v.is_empty());
    if gh.is_none() && gl.is_none() {
        return Ok(None);
    }

    let mut file = tempfile::Builder::new()
        .prefix("cps-nvchecker-keys-")
        .suffix(".toml")
        .tempfile()
        .context("creating temporary nvchecker keyfile")?;
    fs::set_permissions(file.path(), fs::Permissions::from_mode(0o600))?;

    writeln!(file, "[keys]")?;
    if let Some(token) = gh {
        writeln!(file, "github = {}", toml_quote(&token))?;
    }
    if let Some(token) = gl {
        writeln!(file, "gitlab = {}", toml_quote(&token))?;
    }
    file.flush()?;
    Ok(Some(file))
}

fn read_new_ver_json(path: &Path) -> Result<BTreeMap<String, String>> {
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let val: Value =
        serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display()))?;
    let mut out = BTreeMap::new();
    // nvchecker v2 format: {"version": 2, "data": {"name": {"version": "1.2.3"}}}
    // Also tolerate v1 flat map: {"name": "1.2.3"}
    if let Some(data) = val.get("data").and_then(Value::as_object) {
        for (name, entry) in data {
            if let Some(ver) = entry
                .get("version")
                .and_then(Value::as_str)
                .or_else(|| entry.as_str())
            {
                out.insert(name.clone(), ver.to_owned());
            }
        }
    } else if let Some(obj) = val.as_object() {
        for (name, entry) in obj {
            if let Some(ver) = entry.as_str() {
                out.insert(name.clone(), ver.to_owned());
            }
        }
    }
    Ok(out)
}

fn parse_nvchecker_json_errors(raw: &[u8]) -> BTreeMap<String, String> {
    let mut errors = BTreeMap::new();
    let text = String::from_utf8_lossy(raw);
    for line in text.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let level = val.get("level").and_then(Value::as_str).unwrap_or("");
        let event = val.get("event").and_then(Value::as_str).unwrap_or("");
        if level != "error" && event != "no-result" {
            continue;
        }
        let Some(name) = val.get("name").and_then(Value::as_str) else {
            continue;
        };
        let detail = val
            .get("error")
            .and_then(Value::as_str)
            .or_else(|| val.get("exc_info").and_then(Value::as_str))
            .unwrap_or(event);
        let compact = detail
            .split_once(", HTTPResponse(")
            .map_or(detail, |(head, _)| head)
            .lines()
            .next()
            .unwrap_or(detail);
        let msg = if compact.starts_with("HTTPError(") && !compact.ends_with(')') {
            format!("{compact})")
        } else {
            compact.to_owned()
        };
        errors.insert(name.to_owned(), msg);
    }
    errors
}

fn evaluate_results(
    entries: &BTreeMap<String, PlannedEntry>,
    new_versions: &BTreeMap<String, String>,
    logged_errors: &BTreeMap<String, String>,
    report: &mut UpdateReport,
) {
    for (id, entry) in entries {
        let Some(latest) = new_versions.get(id) else {
            let msg = logged_errors
                .get(id)
                .cloned()
                .unwrap_or_else(|| "no version returned by nvchecker".to_owned());
            report.errors.push(CheckError {
                recipe: id.clone(),
                message: msg,
            });
            continue;
        };

        let is_branch_tracked = entry.props.contains_key("branch");
        let is_cpan = entry
            .props
            .get("source")
            .is_some_and(|v| v == &NvValue::String("cpan".into()));
        let newer = if is_branch_tracked {
            latest != &entry.current
        } else if is_cpan && cpan_versions_equal(&entry.current, latest) {
            false
        } else {
            is_newer_version(&entry.current, latest)
        };

        if newer {
            let source = describe_source(&entry.props);
            let item = PackageUpdate {
                recipe: id.clone(),
                current: entry.current.clone(),
                latest: latest.clone(),
                source,
            };
            if entry.watchlist {
                report.watchlist_updates.push(item);
            } else {
                report.updates.push(item);
            }
        } else {
            report.up_to_date += 1;
        }
    }
}

fn describe_source(props: &BTreeMap<String, NvValue>) -> String {
    let src = match props.get("source") {
        Some(NvValue::String(s)) => s.as_str(),
        _ => "custom",
    };
    for key in ["github", "gitlab", "gitea", "pypi", "cpan", "gems", "anitya", "git", "url"] {
        if let Some(NvValue::String(v)) = props.get(key) {
            return format!("{src}:{v}");
        }
    }
    src.to_owned()
}

/// Normalize Perl dotted vs decimal version spellings (e.g. `5.44.0` == `5.044000`, `1.5` == `1.50`).
fn cpan_versions_equal(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    if let (Some(na), Some(nb)) = (parse_perl_tuple(a), parse_perl_tuple(b)) {
        return na == nb;
    }
    false
}

fn parse_perl_tuple(v: &str) -> Option<(u64, u64, u64)> {
    let s = v.strip_prefix('v').unwrap_or(v);
    let parts: Vec<&str> = s.split('.').collect();
    match parts.as_slice() {
        [maj, min, pat] => Some((maj.parse().ok()?, min.parse().ok()?, pat.parse().ok()?)),
        [maj, frac] if frac.len() == 6 && frac.bytes().all(|b| b.is_ascii_digit()) => {
            Some((
                maj.parse().ok()?,
                frac[..3].parse().ok()?,
                frac[3..6].parse().ok()?,
            ))
        }
        [maj, frac] if frac.len() <= 3 && frac.bytes().all(|b| b.is_ascii_digit()) => {
            let scaled = format!("{frac:0<3}").parse::<u64>().ok()?;
            Some((maj.parse().ok()?, scaled, 0))
        }
        _ => None,
    }
}

/// Return `true` if `candidate` is strictly newer than `current`.
pub(crate) fn is_newer_version(current: &str, candidate: &str) -> bool {
    if current == candidate {
        return false;
    }
    if let (Ok(cur_v), Ok(new_v)) = (current.parse::<Version>(), candidate.parse::<Version>()) {
        return new_v.semantic() > cur_v.semantic();
    }
    natural_cmp(candidate, current) == Ordering::Greater
}

fn natural_cmp(a: &str, b: &str) -> Ordering {
    let ta = natural_tokens(a);
    let tb = natural_tokens(b);
    ta.cmp(&tb)
}

#[derive(Eq, PartialEq, Ord, PartialOrd)]
enum NatTok<'a> {
    Alpha(&'a str),
    Num(u128),
}

fn natural_tokens(s: &str) -> Vec<NatTok<'_>> {
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            let num = s[start..i].parse::<u128>().unwrap_or(u128::MAX);
            out.push(NatTok::Num(num));
        } else if bytes[i].is_ascii_alphabetic() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            out.push(NatTok::Alpha(&s[start..i]));
        } else {
            i += 1;
        }
    }
    out
}

fn render_text(report: &UpdateReport) -> String {
    let mut out = String::new();
    let track = report
        .track
        .as_deref()
        .map(|t| format!(" ({t})"))
        .unwrap_or_default();
    let _ = if report.up_to_date == 0
        && report.watchlist_updates.is_empty()
        && report.updates.is_empty()
        && report.errors.is_empty()
    {
        writeln!(
            out,
            "{}{track}: {} mapped, {} unmapped, {} ignored, {} no remote source",
            report.publisher,
            report.checked,
            report.unmapped.len(),
            report.ignored,
            report.no_remote_source,
        )
    } else {
        writeln!(
            out,
            "{}{track}: {} checked, {} up to date, {} updates ({} watchlist), {} errors, {} unmapped",
            report.publisher,
            report.checked,
            report.up_to_date,
            report.watchlist_updates.len() + report.updates.len(),
            report.watchlist_updates.len(),
            report.errors.len(),
            report.unmapped.len(),
        )
    };

    if !report.watchlist_updates.is_empty() {
        let _ = writeln!(out, "\nWatchlist updates:");
        for u in &report.watchlist_updates {
            let _ = writeln!(out, "  {:<36} {:<16} -> {}", u.recipe, u.current, u.latest);
        }
    }
    if !report.updates.is_empty() {
        let _ = writeln!(out, "\nUpdates:");
        for u in &report.updates {
            let _ = writeln!(out, "  {:<36} {:<16} -> {}", u.recipe, u.current, u.latest);
        }
    }
    if !report.errors.is_empty() {
        let _ = writeln!(out, "\nErrors:");
        for e in &report.errors {
            let _ = writeln!(out, "  {:<36} {}", e.recipe, e.message);
        }
    }
    if !report.unmapped.is_empty() {
        let _ = writeln!(out, "\nUnmapped recipes:");
        for u in &report.unmapped {
            let _ = writeln!(out, "  {:<36} {} ({})", u.recipe, u.url, u.reason);
        }
    }
    out
}

fn render_markdown(report: &UpdateReport) -> String {
    let mut out = String::new();
    let track = report
        .track
        .as_deref()
        .map(|t| format!(" (track `{t}`)"))
        .unwrap_or_default();
    let total_updates = report.watchlist_updates.len() + report.updates.len();
    let _ = writeln!(out, "# Upstream updates for `{}`{track}\n", report.publisher);
    let _ = writeln!(
        out,
        "- **Checked:** {} ({} up to date, **{} updates**, {} errors, {} unmapped, {} ignored)",
        report.checked,
        report.up_to_date,
        total_updates,
        report.errors.len(),
        report.unmapped.len(),
        report.ignored,
    );

    if !report.watchlist_updates.is_empty() {
        let _ = writeln!(
            out,
            "\n## Watchlist ({})\n\n| Recipe | Current | Latest | Source |\n| --- | --- | --- | --- |",
            report.watchlist_updates.len()
        );
        for u in &report.watchlist_updates {
            let _ = writeln!(
                out,
                "| `{}` | `{}` | `{}` | `{}` |",
                u.recipe, u.current, u.latest, u.source
            );
        }
    }

    if !report.updates.is_empty() {
        let _ = writeln!(
            out,
            "\n## Updates ({})\n\n| Recipe | Current | Latest | Source |\n| --- | --- | --- | --- |",
            report.updates.len()
        );
        for u in &report.updates {
            let _ = writeln!(
                out,
                "| `{}` | `{}` | `{}` | `{}` |",
                u.recipe, u.current, u.latest, u.source
            );
        }
    }

    if !report.errors.is_empty() {
        let _ = writeln!(
            out,
            "\n## Check errors ({})\n\n| Recipe | Error |\n| --- | --- |",
            report.errors.len()
        );
        for e in &report.errors {
            let msg = e.message.replace('|', "\\|").replace('\n', " ");
            let _ = writeln!(out, "| `{}` | {msg} |", e.recipe);
        }
    }

    if !report.unmapped.is_empty() {
        let _ = writeln!(
            out,
            "\n## Unmapped recipes ({})\n\n| Recipe | URL | Reason |\n| --- | --- | --- |",
            report.unmapped.len()
        );
        for u in &report.unmapped {
            let _ = writeln!(out, "| `{}` | {} | {} |", u.recipe, u.url, u.reason);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infers_github_release_and_tag_prefix() {
        let hosts = BTreeSet::new();
        let url = Url::parse(
            "https://github.com/openssl/openssl/releases/download/openssl-4.1.0/openssl-4.1.0.tar.gz",
        )
        .unwrap();
        let props =
            infer_from_download_url(&url, "openssl-4.1.0.tar.gz", "4.1.0", &hosts).unwrap();
        assert_eq!(props.get("source"), Some(&NvValue::String("github".into())));
        assert_eq!(
            props.get("github"),
            Some(&NvValue::String("openssl/openssl".into()))
        );
        assert_eq!(props.get("use_latest_release"), Some(&NvValue::Bool(true)));
        assert_eq!(
            props.get("prefix"),
            Some(&NvValue::String("openssl-".into()))
        );
    }

    #[test]
    fn infers_github_underscore_tag_transform() {
        let hosts = BTreeSet::new();
        let url = Url::parse(
            "https://github.com/libexpat/libexpat/releases/download/R_2_10_0/expat-2.10.0.tar.xz",
        )
        .unwrap();
        let props = infer_from_download_url(&url, "expat-2.10.0.tar.xz", "2.10.0", &hosts).unwrap();
        assert_eq!(props.get("prefix"), Some(&NvValue::String("R_".into())));
        assert_eq!(
            props.get("from_pattern"),
            Some(&NvValue::String("_".into()))
        );
        assert_eq!(props.get("to_pattern"), Some(&NvValue::String(".".into())));
    }

    #[test]
    fn infers_registries_and_configured_directory_hosts() {
        let empty = BTreeSet::new();

        let pypi = Url::parse(
            "https://files.pythonhosted.org/packages/source/p/packaging/packaging-26.3.tar.gz",
        )
        .unwrap();
        let pp = infer_from_download_url(&pypi, "packaging-26.3.tar.gz", "26.3", &empty).unwrap();
        assert_eq!(pp.get("pypi"), Some(&NvValue::String("packaging".into())));

        let cpan =
            Url::parse("https://cpan.metacpan.org/authors/id/P/PL/PLICEASE/Alien-Build-2.84.tar.gz")
                .unwrap();
        let cp = infer_from_download_url(&cpan, "Alien-Build-2.84.tar.gz", "2.84", &empty).unwrap();
        assert_eq!(cp.get("cpan"), Some(&NvValue::String("Alien-Build".into())));

        let gem = Url::parse("https://rubygems.org/downloads/diff-lcs-1.6.2.gem").unwrap();
        let gp = infer_from_download_url(&gem, "diff-lcs-1.6.2.gem", "1.6.2", &empty).unwrap();
        assert_eq!(gp.get("gems"), Some(&NvValue::String("diff-lcs".into())));

        // Flat directory hosts are opt-in via `directory-host` in updates.kdl, never hardcoded.
        let gnu = Url::parse("https://ftp.gnu.org/gnu/bash/bash-5.3.tar.gz").unwrap();
        assert!(infer_from_download_url(&gnu, "bash-5.3.tar.gz", "5.3", &empty).is_none());

        let mut configured = BTreeSet::new();
        configured.insert("ftp.gnu.org".to_owned());
        let gnup = infer_from_download_url(&gnu, "bash-5.3.tar.gz", "5.3", &configured).unwrap();
        assert_eq!(gnup.get("source"), Some(&NvValue::String("regex".into())));
        assert_eq!(
            gnup.get("url"),
            Some(&NvValue::String("https://ftp.gnu.org/gnu/bash/".into()))
        );
    }

    #[test]
    fn falls_back_to_source_repo_before_homepage() {
        let hints = ManifestHints {
            source_repo: Some(Url::parse("https://gitlab.freedesktop.org/foo/bar").unwrap()),
            homepage: Some(Url::parse("https://github.com/wrong/repo").unwrap()),
        };
        let props = infer_from_manifest_hints(&hints).unwrap();
        assert_eq!(props.get("source"), Some(&NvValue::String("gitlab".into())));
        assert_eq!(
            props.get("gitlab"),
            Some(&NvValue::String("foo/bar".into()))
        );
        assert_eq!(
            props.get("host"),
            Some(&NvValue::String("gitlab.freedesktop.org".into()))
        );
    }

    #[test]
    fn compares_versions_and_cpan_equivalents() {
        assert!(is_newer_version("7.3.8", "7.3.9"));
        assert!(is_newer_version("3.8", "3.8a"));
        assert!(!is_newer_version("7.3.9", "7.3.8"));
        assert!(!is_newer_version("1.2.3", "1.2.3"));
        assert!(cpan_versions_equal("5.44.0", "5.044000"));
        assert!(cpan_versions_equal("1.5", "1.50"));
        assert!(!cpan_versions_equal("2.84", "2.88"));
    }

    #[test]
    fn detects_git_commit_urls() {
        let sha_url = Url::parse(
            "https://codeload.github.com/kevinard/niri/tar.gz/6db15b7150183e114663141418c9e44c0880e0b5",
        )
        .unwrap();
        assert!(is_git_commit_url(&sha_url));
        let tag_url =
            Url::parse("https://github.com/ip7z/7zip/archive/26.06/7zip-26.06.tar.gz").unwrap();
        assert!(!is_git_commit_url(&tag_url));
    }

    #[test]
    fn tag_include_regex_matches_version_shape() {
        let mut props = BTreeMap::new();
        props.insert("source".into(), NvValue::String("github".into()));
        props.insert("use_max_tag".into(), NvValue::Bool(true));

        // 3-part semver without prefix (e.g. libva 2.24.1): rejects 8-digit dates
        let libva_re = build_tag_include_regex(&props, "2.24.1").unwrap();
        assert_eq!(libva_re, r"(?:0|[1-9]\d{0,3})(?:\.(?:0|[1-9]\d*))+");

        // 2-part with prefix (e.g. systemd v262.2): allows v263 as well as v262.3
        props.insert("prefix".into(), NvValue::String("v".into()));
        let systemd_re = build_tag_include_regex(&props, "262.2").unwrap();
        assert_eq!(systemd_re, r"v(?:0|[1-9]\d{0,3})(?:\.(?:0|[1-9]\d*))*");

        // 3-part with custom prefix (e.g. intel-media-26.3.5): rejects leading-zero 600.0132
        props.insert("prefix".into(), NvValue::String("intel-media-".into()));
        let media_re = build_tag_include_regex(&props, "26.3.5").unwrap();
        assert_eq!(
            media_re,
            r"intel-media-(?:0|[1-9]\d{0,3})(?:\.(?:0|[1-9]\d*))+"
        );
    }

    #[test]
    fn tree_coverage_overrides_export_and_lint() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fs::write(
            root.join("repo.kdl"),
            "schema-version 1 kind=\"recipe-tree\"\ntree publisher=\"demo\" {}\n",
        )?;

        // 1. GitHub release recipe (auto-inferred)
        let gh_dir = root.join("recipes/library/foo");
        fs::create_dir_all(&gh_dir)?;
        fs::write(
            gh_dir.join("package.kdl"),
            "schema-version 1 kind=\"package-manifest\"\npackage \"library/foo\" publisher=\"demo\" {}\n",
        )?;
        fs::write(
            gh_dir.join("build.kdl"),
            "schema-version 1 kind=\"build-recipe\"\n\
             build architecture=\"x86_64\" epoch=1700000000 {\n\
                 toolchain solver=\"sat-v2\" {\n\
                     publisher \"demo\" catalog-sha256=\"0000000000000000000000000000000000000000000000000000000000000000\" key-sha256=\"0000000000000000000000000000000000000000000000000000000000000000\"\n\
                     package \"build/base\"\n\
                 }\n\
                 version \"1.2.3-1\" upstream-version=\"1.2.3\"\n\
                 manifest \"package.kdl\" sha256=\"0000000000000000000000000000000000000000000000000000000000000000\"\n\
                 source \"foo-1.2.3.tar.gz\" size=1 sha256=\"0000000000000000000000000000000000000000000000000000000000000000\" {\n\
                     url \"https://github.com/example/foo/releases/download/v1.2.3/foo-1.2.3.tar.gz\"\n\
                 }\n\
                 script \"true\"\n\
             }\n",
        )?;

        // 2. Custom host recipe that falls back to manifest `source-repo`
        let sr_dir = root.join("recipes/apps/bar");
        fs::create_dir_all(&sr_dir)?;
        fs::write(
            sr_dir.join("package.kdl"),
            "schema-version 1 kind=\"package-manifest\"\npackage \"apps/bar\" publisher=\"demo\" source-repo=\"https://codeberg.org/example/bar\" {}\n",
        )?;
        fs::write(
            sr_dir.join("build.kdl"),
            "schema-version 1 kind=\"build-recipe\"\n\
             build architecture=\"x86_64\" epoch=1700000000 {\n\
                 toolchain solver=\"sat-v2\" {\n\
                     publisher \"demo\" catalog-sha256=\"0000000000000000000000000000000000000000000000000000000000000000\" key-sha256=\"0000000000000000000000000000000000000000000000000000000000000000\"\n\
                     package \"build/base\"\n\
                 }\n\
                 version \"2.0.0-1\" upstream-version=\"2.0.0\"\n\
                 manifest \"package.kdl\" sha256=\"0000000000000000000000000000000000000000000000000000000000000000\"\n\
                 source \"bar-2.0.0.tar.gz\" size=1 sha256=\"0000000000000000000000000000000000000000000000000000000000000000\" {\n\
                     url \"https://downloads.custom.invalid/bar-2.0.0.tar.gz\"\n\
                 }\n\
                 script \"true\"\n\
             }\n",
        )?;

        // 3. Ignored recipe in updates.kdl
        let ign_dir = root.join("recipes/system/meta");
        fs::create_dir_all(&ign_dir)?;
        fs::write(
            ign_dir.join("package.kdl"),
            "schema-version 1 kind=\"package-manifest\"\npackage \"system/meta\" publisher=\"demo\" {}\n",
        )?;
        fs::write(
            ign_dir.join("build.kdl"),
            "schema-version 1 kind=\"build-recipe\"\n\
             build architecture=\"x86_64\" epoch=1700000000 {\n\
                 toolchain solver=\"sat-v2\" {\n\
                     publisher \"demo\" catalog-sha256=\"0000000000000000000000000000000000000000000000000000000000000000\" key-sha256=\"0000000000000000000000000000000000000000000000000000000000000000\"\n\
                     package \"build/base\"\n\
                 }\n\
                 version \"1.0.0-1\" upstream-version=\"1.0.0\"\n\
                 manifest \"package.kdl\" sha256=\"0000000000000000000000000000000000000000000000000000000000000000\"\n\
                 source \"meta-1.0.0.tar.gz\" size=1 sha256=\"0000000000000000000000000000000000000000000000000000000000000000\" {\n\
                     url \"https://unknown.invalid/meta-1.0.0.tar.gz\"\n\
                 }\n\
                 script \"true\"\n\
             }\n",
        )?;

        // Per-recipe strategy for library/foo and per-recipe ignore for system/meta
        fs::write(
            gh_dir.join("updates.kdl"),
            "schema-version 1 kind=\"recipe-updates\"\n\
             updates {\n\
                 include_regex \"v1\\\\..*\"\n\
             }\n",
        )?;
        fs::write(
            ign_dir.join("updates.kdl"),
            "schema-version 1 kind=\"recipe-updates\"\n\
             updates ignore=#true\n",
        )?;

        // Repo-level global policy in <tree>/updates.kdl
        fs::write(
            root.join("updates.kdl"),
            "schema-version 1 kind=\"tree-updates\"\n\
             updates {\n\
                 watchlist \"library/foo\"\n\
             }\n",
        )?;

        let ctx = TreeContext::load(Some(&root.join("repo.kdl")), &Default::default())?;
        assert!(validate_updates_config(&ctx)?.is_empty());

        let export = root.join("exported.toml");
        let report = check_updates(
            &ctx,
            &CheckUpdatesOptions {
                export_config: Some(export.clone()),
                ..Default::default()
            },
        )?;
        assert_eq!(report.checked, 2);
        assert_eq!(report.ignored, 1);
        assert!(report.unmapped.is_empty());
        let toml = fs::read_to_string(&export)?;
        assert!(toml.contains("[\"library/foo\"]"));
        assert!(toml.contains("github = \"example/foo\""));
        assert!(toml.contains("include_regex = \"v1\\\\..*\""));
        assert!(toml.contains("[\"apps/bar\"]"));
        assert!(toml.contains("gitea = \"example/bar\""));

        // Watchlist-only filters down to library/foo
        let wl = check_updates(
            &ctx,
            &CheckUpdatesOptions {
                watchlist_only: true,
                check_coverage: true,
                ..Default::default()
            },
        )?;
        assert_eq!(wl.checked, 1);

        // Unknown recipe in tree updates.kdl and conflict with per-recipe ignore are caught by lint
        fs::write(
            root.join("updates.kdl"),
            "schema-version 1 kind=\"tree-updates\"\nupdates {\n    watchlist \"apps/does-not-exist\" \"system/meta\"\n}\n",
        )?;
        let lint_errs = validate_updates_config(&ctx)?;
        assert_eq!(lint_errs.len(), 2);
        assert!(lint_errs.iter().any(|e| e.contains("apps/does-not-exist")));
        assert!(lint_errs.iter().any(|e| e.contains("system/meta")));
        Ok(())
    }
}
