//! Declarative management of CPS recipe repositories driven by `repo.kdl`.
//!
//! Each recipe tree declares its publisher, optional worker environment,
//! upstream caches, forbidden path prefixes, exclusive heavy recipes, and
//! recipes whose build trees are kept in `repo.kdl`. Every tree command uses a fixed `.cache/rolling/` and
//! `.cache/tracks/<TRACK>/` layout, with standard CLI flags (`--cache`,
//! `--key`, `--upstream`, `-j`/`--jobs`, `--build-jobs`) and environment
//! variables (`CPS_TREE_CACHE`, `CPS_TREE_KEY`, `CPS_TREE_UPSTREAM_<PUB>`,
//! `CPS_TREE_JOBS`, `CPS_TREE_BUILD_JOBS`).

pub(crate) mod build;
pub(crate) mod bump;
pub(crate) mod lint;
pub(crate) mod tracks;
pub(crate) mod updates;

use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, File},
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{FlockOperation, flock};
use sha2::{Digest, Sha256};

use crate::{
    kdl_format::tree::{TreeConfig, UpstreamConfig, read_tree_config},
    repo::{generate_signing_key, init_trust, read_signing_key},
};

pub(crate) const UNPINNED_DIGEST: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";

/// Standard CLI/env overrides passed to `TreeContext::load`.
#[derive(Clone, Debug, Default)]
pub(crate) struct TreeOverrides {
    pub(crate) cache: Option<PathBuf>,
    pub(crate) key: Option<PathBuf>,
    pub(crate) upstreams: BTreeMap<String, PathBuf>,
}

/// Resolved filesystem paths for one upstream publisher declared in `repo.kdl`.
#[derive(Clone, Debug)]
pub(crate) struct ResolvedUpstream {
    pub(crate) publisher: String,
    pub(crate) repo: PathBuf,
    pub(crate) trust_root: PathBuf,
}

/// Active paths and configuration for a recipe repository invocation.
#[derive(Clone, Debug)]
pub(crate) struct TreeContext {
    pub(crate) root: PathBuf,
    pub(crate) config: TreeConfig,
    /// Numeric release track name from `TRACK`, or `None` on rolling `main`.
    pub(crate) track: Option<String>,
    pub(crate) cache: PathBuf,
    pub(crate) state_dir: PathBuf,
    pub(crate) try_dir: PathBuf,
    pub(crate) scratch_dir: PathBuf,
    pub(crate) signing_key_override: Option<PathBuf>,
    pub(crate) upstreams: Vec<ResolvedUpstream>,
}

impl TreeContext {
    /// Discover `repo.kdl` (from `explicit`, or walking upward from the current
    /// working directory) and resolve cache, track, and upstream paths.
    pub(crate) fn load(explicit: Option<&Path>, overrides: &TreeOverrides) -> Result<Self> {
        let config_path = match explicit {
            Some(path) => path
                .canonicalize()
                .with_context(|| format!("finding {}", path.display()))?,
            None => find_repo_config(&env::current_dir().context("reading current directory")?)?,
        };
        let root = config_path
            .parent()
            .context("repo.kdl has no parent directory")?
            .to_path_buf();
        let config = read_tree_config(&config_path)?;

        let track_path = root.join("TRACK");
        let track = if track_path.is_file() {
            let raw = fs::read_to_string(&track_path)
                .with_context(|| format!("reading {}", track_path.display()))?;
            let value = raw.trim();
            ensure!(
                !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()),
                "TRACK must hold a numeric track name, not {value:?}"
            );
            Some(value.to_owned())
        } else {
            None
        };

        let cache = overrides
            .cache
            .clone()
            .or_else(|| non_empty_env_path("CPS_TREE_CACHE"))
            .unwrap_or_else(|| root.join(".cache"));

        let signing_key_override = overrides
            .key
            .clone()
            .or_else(|| non_empty_env_path("CPS_TREE_KEY"));

        let (state_dir, try_dir, scratch_dir) = match &track {
            Some(t) => {
                let base = cache.join("tracks").join(t);
                (base.clone(), base.join("try"), base.join("scratch"))
            }
            None => (
                cache.join("rolling"),
                cache.join("try"),
                cache.join("scratch"),
            ),
        };

        let upstreams = config
            .upstreams
            .iter()
            .map(|up| resolve_upstream(&root, up, track.as_deref(), &overrides.upstreams))
            .collect();

        Ok(Self {
            root,
            config,
            track,
            cache,
            state_dir,
            try_dir,
            scratch_dir,
            signing_key_override,
            upstreams,
        })
    }

    pub(crate) fn recipes_root(&self) -> PathBuf {
        self.root.join(&self.config.recipes_dir)
    }

    pub(crate) fn repo_dir(&self) -> PathBuf {
        self.state_dir.join("repo")
    }

    pub(crate) fn bundles_dir(&self) -> PathBuf {
        self.state_dir.join("bundles")
    }

    /// Kept build trees, `<recipe slug>/<version>`.
    pub(crate) fn trees_dir(&self) -> PathBuf {
        self.state_dir.join("trees")
    }

    pub(crate) fn logs_dir(&self) -> PathBuf {
        self.state_dir.join("logs")
    }

    pub(crate) fn work_dir(&self) -> PathBuf {
        self.state_dir.join("work")
    }

    pub(crate) fn keys_dir(&self) -> PathBuf {
        self.cache.join("keys")
    }

    pub(crate) fn distfiles_dir(&self) -> PathBuf {
        self.cache.join("distfiles")
    }

    pub(crate) fn source_cache_dir(&self) -> PathBuf {
        self.cache.join("sources")
    }

    pub(crate) fn publish_lock_path(&self) -> PathBuf {
        self.state_dir.join("publish.lock")
    }

    /// Catalog signing key: `--key` / `CPS_TREE_KEY` if given, otherwise
    /// `.cache/keys/<publisher>.der`.
    pub(crate) fn publisher_key_path(&self) -> PathBuf {
        self.signing_key_override.clone().unwrap_or_else(|| {
            self.keys_dir()
                .join(format!("{}.der", self.config.publisher))
        })
    }

    pub(crate) fn publisher_trust_root(&self) -> PathBuf {
        self.keys_dir()
            .join(format!("{}.trust.json", self.config.publisher))
    }

    /// Collect directories to search for pre-downloaded distfiles.
    pub(crate) fn distfile_search_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Some(raw) = env::var_os("CPS_DISTFILES") {
            for part in env::split_paths(&raw) {
                if !part.as_os_str().is_empty() {
                    dirs.push(part);
                }
            }
        }
        dirs.push(self.distfiles_dir());
        dirs
    }
}

fn find_repo_config(start: &Path) -> Result<PathBuf> {
    let mut current = Some(start);
    while let Some(dir) = current {
        let candidate = dir.join("repo.kdl");
        if candidate.is_file() {
            return Ok(candidate);
        }
        current = dir.parent();
    }
    bail!(
        "no repo.kdl found in {} or any parent directory; pass --config PATH",
        start.display()
    )
}

fn non_empty_env_path(var: &str) -> Option<PathBuf> {
    env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn resolve_rel(root: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    }
}

fn upstream_env_name(publisher: &str) -> String {
    let normalized: String = publisher
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("CPS_TREE_UPSTREAM_{normalized}")
}

fn resolve_upstream(
    root: &Path,
    up: &UpstreamConfig,
    track: Option<&str>,
    overrides: &BTreeMap<String, PathBuf>,
) -> ResolvedUpstream {
    let cache = overrides
        .get(&up.publisher)
        .cloned()
        .or_else(|| non_empty_env_path(&upstream_env_name(&up.publisher)))
        .unwrap_or_else(|| resolve_rel(root, &up.cache));

    let repo = match track {
        Some(name) => cache.join("tracks").join(name).join("repo"),
        None => cache.join("rolling").join("repo"),
    };
    let trust_root = cache
        .join("keys")
        .join(format!("{}.trust.json", up.publisher));

    ResolvedUpstream {
        publisher: up.publisher.clone(),
        repo,
        trust_root,
    }
}

/// Ensure an ML-DSA-65 private key (`<keys>/<name>.der`) and SPKI DER public
/// key (`<keys>/<name>-public.der`) exist under `keys_dir`.
pub(crate) fn ensure_keypair(keys_dir: &Path, name: &str) -> Result<(PathBuf, PathBuf)> {
    fs::create_dir_all(keys_dir)?;
    let _ = fs::set_permissions(keys_dir, fs::Permissions::from_mode(0o700));
    let priv_path = keys_dir.join(format!("{name}.der"));
    let pub_path = keys_dir.join(format!("{name}-public.der"));

    if !priv_path.is_file() {
        let der = generate_signing_key()?;
        let tmp = keys_dir.join(format!("{name}.der.tmp"));
        let mut f = File::create(&tmp)?;
        f.set_permissions(fs::Permissions::from_mode(0o600))?;
        f.write_all(&der)?;
        f.sync_all()?;
        fs::rename(&tmp, &priv_path)?;
    }
    if !pub_path.is_file() {
        let signing = read_signing_key(&priv_path)?;
        let spki = signing.public_key().spki_der();
        let tmp = keys_dir.join(format!("{name}-public.der.tmp"));
        fs::write(&tmp, spki)?;
        fs::rename(&tmp, &pub_path)?;
    }
    Ok((priv_path, pub_path))
}

/// Return the path of the highest-numbered `<N>.json` trust root under `<repo>/trust`.
pub(crate) fn newest_trust_root(repo: &Path) -> Result<PathBuf> {
    let trust_dir = repo.join("trust");
    let mut best: Option<(u64, PathBuf)> = None;
    for entry in fs::read_dir(&trust_dir)
        .with_context(|| format!("reading trust directory {}", trust_dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(stem) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".json"))
        else {
            continue;
        };
        if let Ok(version) = stem.parse::<u64>()
            && version > 0
            && best.as_ref().is_none_or(|(max, _)| version > *max)
        {
            best = Some((version, path));
        }
    }
    best.map(|(_, path)| path)
        .with_context(|| format!("{} has no trust root", repo.display()))
}

/// Ensure a local repository has a 1-of-1 trust root initialized and copied to `trust_dest`.
pub(crate) fn ensure_repository(
    repo: &Path,
    publisher: &str,
    signing_key: &Path,
    trust_dest: &Path,
) -> Result<()> {
    if !repo.join("trust").is_dir() {
        fs::create_dir_all(repo)?;
        init_trust(repo, publisher, signing_key, None)?;
    }
    if let Some(parent) = trust_dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let newest = newest_trust_root(repo)?;
    fs::copy(&newest, trust_dest).with_context(|| {
        format!(
            "copying trust root {} to {}",
            newest.display(),
            trust_dest.display()
        )
    })?;
    Ok(())
}

/// Acquire an exclusive `flock` on `lock_path` (blocking if `blocking`, else non-blocking).
pub(crate) fn acquire_lock(lock_path: &Path, blocking: bool) -> Result<File> {
    let op = if blocking {
        FlockOperation::LockExclusive
    } else {
        FlockOperation::NonBlockingLockExclusive
    };
    acquire_flock(lock_path, op)
}

/// Acquire a shared (reader) `flock` on `lock_path`, blocking until any
/// exclusive holder releases it.
pub(crate) fn acquire_shared_lock(lock_path: &Path) -> Result<File> {
    acquire_flock(lock_path, FlockOperation::LockShared)
}

fn acquire_flock(lock_path: &Path, op: FlockOperation) -> Result<File> {
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(lock_path)
        .with_context(|| format!("opening lock {}", lock_path.display()))?;
    flock(&file, op).with_context(|| format!("locking {}", lock_path.display()))?;
    Ok(file)
}

/// Scan `<repo>/manifests` for all published `(package_name, version)` pairs.
pub(crate) fn published_packages(repo: &Path) -> Result<BTreeSet<(String, String)>> {
    let manifests = repo.join("manifests");
    let mut rows = BTreeSet::new();
    if !manifests.is_dir() {
        return Ok(rows);
    }
    for entry in
        fs::read_dir(&manifests).with_context(|| format!("reading {}", manifests.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let text = fs::read_to_string(&path)?;
        if let Some((name, version)) = parse_manifest_header(&text) {
            rows.insert((name, version));
        }
    }
    Ok(rows)
}

/// Write `<state_dir>/published.tsv` atomically from `<state_dir>/repo/manifests`.
pub(crate) fn write_published_tsv(state_dir: &Path) -> Result<()> {
    let rows = published_packages(&state_dir.join("repo"))?;
    let mut out = String::new();
    for (name, version) in rows {
        out.push_str(&name);
        out.push('\t');
        out.push_str(&version);
        out.push('\n');
    }
    write_file_atomic(&state_dir.join("published.tsv"), out.as_bytes())
}

/// Write `bytes` to `path` via a sibling temporary file and atomic rename.
pub(crate) fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("creating temp file in {}", parent.display()))?;
    tmp.write_all(bytes)
        .with_context(|| format!("writing {}", path.display()))?;
    tmp.persist(path)
        .map_err(|err| err.error)
        .with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

/// Extract `(package_name, version)` from an expanded manifest's `package` header.
pub(crate) fn parse_manifest_header(text: &str) -> Option<(String, String)> {
    let mut lines = text.lines();
    let _schema = lines.next()?;
    let header = lines.next()?;
    let rest = header.strip_prefix("package \"")?;
    let end_name = rest.find('"')?;
    let name = &rest[..end_name];
    let after = &rest[end_name + 1..];
    let ver_start = after.find("version=\"")? + "version=\"".len();
    let ver_rest = &after[ver_start..];
    let ver_end = ver_rest.find('"')?;
    Some((name.to_owned(), ver_rest[..ver_end].to_owned()))
}

/// Recursively discover all `build.kdl` and `build.kdl.in` files under `dir`.
pub(crate) fn discover_recipe_files(dir: &Path) -> Result<Vec<PathBuf>> {
    fn walk(dir: &Path, out: &mut BTreeSet<PathBuf>) -> Result<()> {
        for entry in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
            let entry = entry?;
            let path = entry.path();
            let ft = entry.file_type()?;
            if ft.is_dir() {
                if !entry.file_name().to_string_lossy().starts_with('.') {
                    walk(&path, out)?;
                }
            } else if ft.is_file() {
                let name = entry.file_name();
                if name == "build.kdl" || name == "build.kdl.in" {
                    out.insert(path);
                }
            }
        }
        Ok(())
    }
    let mut found = BTreeSet::new();
    if dir.is_dir() {
        walk(dir, &mut found)?;
    }
    Ok(found.into_iter().collect())
}

/// SHA-256 hex digest of a file on disk.
pub(crate) fn sha256_file(path: &Path) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    Ok(hex::encode(hasher.finalize()))
}

/// Format a KDL double-quoted string literal.
pub(crate) fn kdl_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Run a `git` command in `dir` and return its raw output.
pub(crate) fn git_output(dir: &Path, args: &[&str]) -> Result<Output> {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .with_context(|| format!("running git {}", args.join(" ")))
}

/// Run a `git` command in `dir`, failing if it exits non-zero, and return stdout.
pub(crate) fn git_stdout(dir: &Path, args: &[&str]) -> Result<String> {
    let output = git_output(dir, args)?;
    ensure!(
        output.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// True when `dir` is inside a Git repository and `refname` resolves.
pub(crate) fn git_ref_exists(dir: &Path, refname: &str) -> bool {
    git_output(dir, &["rev-parse", "-q", "--verify", refname]).is_ok_and(|out| out.status.success())
}

/// Return the current catalog digest of a repository, or `None` if unpublished.
pub(crate) fn read_current_opt(repo: &Path) -> Result<Option<String>> {
    let path = repo.join("current");
    if !path.is_file() {
        return Ok(None);
    }
    let content =
        fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let trimmed = content.trim();
    if trimmed.is_empty() {
        Ok(None)
    } else {
        Ok(Some(trimmed.to_owned()))
    }
}

/// Recursively copy `src` directory into `dst` (creating `dst`).
pub(crate) fn copy_dir_all(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src).with_context(|| format!("reading {}", src.display()))? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(&from, &to)?;
        } else if ty.is_symlink() {
            let target = fs::read_link(&from)?;
            std::os::unix::fs::symlink(target, &to)?;
        } else {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// Recursively hard-link `src` directory tree into `dst` (like `cp -al`).
pub(crate) fn hardlink_dir_all(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src).with_context(|| format!("reading {}", src.display()))? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            hardlink_dir_all(&from, &to)?;
        } else if ty.is_symlink() {
            let target = fs::read_link(&from)?;
            std::os::unix::fs::symlink(target, &to)?;
        } else {
            fs::hard_link(&from, &to).or_else(|_| fs::copy(&from, &to).map(|_| ()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn keypair_and_repository_bootstrap_uses_native_mldsa65() -> Result<()> {
        let dir = TempDir::new()?;
        let keys = dir.path().join("keys");
        let (priv_key, pub_key) = ensure_keypair(&keys, "demo")?;
        assert!(priv_key.is_file() && pub_key.is_file());
        let first_pub = fs::read(&pub_key)?;
        ensure_keypair(&keys, "demo")?;
        assert_eq!(fs::read(&pub_key)?, first_pub);

        let repo = dir.path().join("repo");
        let trust_dest = keys.join("demo.trust.json");
        ensure_repository(&repo, "demo", &priv_key, &trust_dest)?;
        assert!(trust_dest.is_file());
        assert_eq!(crate::pinned_publisher(&trust_dest)?, "demo");
        Ok(())
    }

    #[test]
    fn upstream_env_normalizes_publisher_name() {
        assert_eq!(upstream_env_name("canopa"), "CPS_TREE_UPSTREAM_CANOPA");
        assert_eq!(
            upstream_env_name("canopa-desktop"),
            "CPS_TREE_UPSTREAM_CANOPA_DESKTOP"
        );
    }
}
