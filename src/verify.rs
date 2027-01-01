use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use anyhow::{Context, Result, ensure};
use rustix::{fs::FileType, io::Errno};

use crate::{
    boot::usr_index,
    image::{
        FileRecords, Image, Installed, Managed, State,
        root::{Observation, Root},
    },
    model::{Node, PackageSpec, validate_path},
    plan::{check_dependencies, effective_paths, hardlink_groups},
    repo::profiles::runtime::{self, DEFAULT_LIBRARY_DIRS},
    verity,
};

/// One result of a verification. `cps verify --json` prints these as is, so
/// field names and [`Code`] values are a stable interface.
#[derive(Debug, serde::Serialize)]
pub(crate) struct Finding {
    pub code: Code,
    pub is_error: bool,
    pub message: String,
    /// The image path the finding is about, relative to the image root.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The installed packages that manage `path`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub packages: Vec<String>,
}

/// What a finding is about. Each code is either always an error or always a
/// note, so `is_error` follows from it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Code {
    /// The installed packages do not satisfy their dependencies.
    Dependencies,
    /// The path ownership index differs from the installed manifests.
    PathIndex,
    /// A system command staged an /etc merge that has not run.
    EtcMerge,
    /// A managed path is absent.
    Missing,
    /// A managed path has another file type.
    Type,
    /// A file's contents or a symbolic link's target differ.
    Content,
    /// A file's or directory's permission bits differ.
    Mode,
    /// The owner or group differs.
    Ownership,
    /// A file's capabilities differ.
    Capabilities,
    /// A path is not the hard link its manifest declares.
    Hardlink,
    /// CPS could not inspect a managed path.
    Unreadable,
    /// A file in a verified `/usr` lost its fs-verity seal, so the kernel
    /// refuses to read it although its contents are right.
    Unsealed,
    /// A preserved configuration file was edited locally.
    ConfigModified,
    /// A preserved configuration file was removed locally.
    ConfigRemoved,
    /// Pristine only: a path that no package, trigger, or action owns.
    Unmanaged,
    /// Pristine only: a regular file has unexpected hard links.
    LinkCount,
    /// Pristine only: extended attributes other than an SELinux label or
    /// declared file capabilities.
    Xattrs,
    /// Pristine only: an entry inside the /var mount point.
    VarNotEmpty,
    /// Pristine only: the /var mount point is missing.
    VarMissing,
}

impl Code {
    fn is_error(self) -> bool {
        !matches!(self, Self::ConfigModified | Self::ConfigRemoved)
    }
}

impl Finding {
    fn new(code: Code, message: String) -> Self {
        Self {
            code,
            is_error: code.is_error(),
            message,
            path: None,
            packages: Vec::new(),
        }
    }

    /// A finding about `path`, which `packages` manage.
    fn at(code: Code, message: String, path: &str, packages: &BTreeSet<String>) -> Self {
        Self {
            path: Some(path.to_owned()),
            packages: packages.iter().cloned().collect(),
            ..Self::new(code, message)
        }
    }

    /// A finding about an unowned `path`.
    fn unowned(code: Code, message: String, path: &str) -> Self {
        Self {
            path: Some(path.to_owned()),
            ..Self::new(code, message)
        }
    }
}

/// How a check compares regular files with their manifests.
#[derive(Clone, Copy)]
pub(crate) enum Contents<'a> {
    /// Hash every regular file.
    Hash,
    /// Trust a recorded fingerprint that still matches, and hash the rest.
    Fingerprints(&'a FileRecords),
}

/// The outcome of a check, along with what it learned about file contents.
pub(crate) struct Checked {
    pub(crate) findings: Vec<Finding>,
    /// New settled fingerprints of files hashed during the check.
    pub(crate) observed: BTreeMap<String, Observation>,
    /// Recorded fingerprints that no longer match their file.
    pub(crate) stale: BTreeSet<String>,
}

impl Checked {
    pub(crate) fn errors(&self) -> impl Iterator<Item = &Finding> {
        self.findings.iter().filter(|finding| finding.is_error)
    }
}

/// Check an image, hashing every managed regular file.
pub(crate) fn verify(path: &Path) -> Result<Vec<Finding>> {
    verify_image(&Image::open_query(path)?)
}

/// Check an image, trusting recorded file fingerprints that still match.
///
/// Directories, symlinks, hard links, ownership, modes, and the path index
/// are checked as in full verification. The stored package manifests are
/// trusted rather than parsed again from their signed documents. A regular file whose
/// inode, size, timestamps, mode, and owner still match the fingerprint CPS
/// recorded when it last hashed the file is not read again. Use full
/// verification to detect changes made below the filesystem, such as an
/// edited block device, or by someone who resets the system clock.
pub(crate) fn verify_quick(path: &Path) -> Result<Vec<Finding>> {
    verify_image_quick(&Image::open_query(path)?)
}

/// Audit the entire installed managed ELF closure without executing its binaries.
pub(crate) fn verify_elf_runtime(path: &Path, library_dirs: &[String]) -> Result<()> {
    let image = Image::open_query(path)?;
    image.require_clean()?;
    let state = image.state()?;
    image.verify_catalog_archives(&state)?;
    let paths = manifest_paths(&state)?;
    ensure!(
        paths == state.paths,
        "path ownership index differs from installed manifests"
    );
    let defaults = DEFAULT_LIBRARY_DIRS.map(str::to_owned);
    let library_dirs = if library_dirs.is_empty() {
        &defaults[..]
    } else {
        library_dirs
    };
    crate::kdl_format::publish_policy::validate_elf_dirs(&state.settings.arch, library_dirs)?;
    runtime::audit_installed(&image.root, &paths, &state.settings.arch, library_dirs)
}

pub(crate) fn verify_selected(
    root: &Path,
    packages: &[String],
    paths: &[String],
    quick: bool,
) -> Result<Vec<Finding>> {
    let image = Image::open_query(root)?;
    image.require_clean()?;
    let state = image.state()?;
    image.verify_catalog_archives(&state)?;
    let mut selected = selected_paths(&state, packages, paths)?;
    let targets = selected
        .iter()
        .filter_map(|&path| match &state.paths[path].node {
            Node::Hardlink { target } => Some(target.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    selected.extend(targets);
    let records = quick
        .then(|| image.file_records(Some(&selected)))
        .transpose()?;
    let contents = records
        .as_ref()
        .map_or(Contents::Hash, Contents::Fingerprints);
    let committed = quick.then_some(&state.installed);
    Ok(
        check_state(&image.root, &state, false, contents, committed, |path| {
            selected.contains(path)
        })?
        .findings,
    )
}

pub(crate) fn selected_paths<'a>(
    state: &'a State,
    packages: &[String],
    paths: &[String],
) -> Result<BTreeSet<&'a str>> {
    let mut selected = BTreeSet::new();
    for path in paths {
        let path = path.strip_prefix('/').unwrap_or(path);
        validate_path(path)?;
        let (path, _) = state
            .paths
            .get_key_value(path)
            .with_context(|| format!("path is not managed: {path}"))?;
        selected.insert(path.as_str());
    }
    for package in packages {
        let selector = PackageSpec::parse(package)?;
        let installed = state
            .installed
            .get(selector.name)
            .with_context(|| format!("package is not installed: {package}"))?;
        let manifest = &installed.published.manifest;
        ensure!(
            selector
                .publisher
                .is_none_or(|publisher| publisher == manifest.publisher)
                && selector
                    .version
                    .is_none_or(|version| version == manifest.version),
            "package is not installed: {package}"
        );
        selected.extend(state.paths.iter().filter_map(|(path, managed)| {
            managed
                .owners
                .contains(selector.name)
                .then_some(path.as_str())
        }));
    }
    Ok(selected)
}

pub(crate) fn verify_pristine(path: &Path) -> Result<Vec<Finding>> {
    let image = Image::open_query(path)?;
    image.require_clean()?;
    image
        .root
        .offline_path()
        .context("pristine verification requires an inactive image")?;
    check_image(&image, true, false)
}

pub(crate) fn verify_image(image: &Image) -> Result<Vec<Finding>> {
    image.require_clean()?;
    check_image(image, false, false)
}

/// Quick verification gates blessing a boot, so it also requires the /etc
/// merge of a trial that system commands staged.
pub(crate) fn verify_image_quick(image: &Image) -> Result<Vec<Finding>> {
    image.require_clean()?;
    let mut findings = check_image(image, false, true)?;
    if let Some(message) = crate::boot::etc_merge::missing_merge(image)? {
        findings.push(Finding::new(Code::EtcMerge, message));
    }
    Ok(findings)
}

/// Fail on the first error of a quick verification of an opened image.
pub(crate) fn require_quick(image: &Image) -> Result<()> {
    require_verified(verify_image_quick(image)?)
}

/// Check staged files while the running system still owns the final /etc merge.
pub(crate) fn require_staged_quick(image: &Image) -> Result<()> {
    image.require_clean()?;
    require_verified(check_image(image, false, true)?)
}

fn require_verified(findings: Vec<Finding>) -> Result<()> {
    for finding in findings {
        ensure!(
            !finding.is_error,
            "image verification failed: {}",
            finding.message
        );
    }
    Ok(())
}

fn check_image(image: &Image, pristine: bool, quick: bool) -> Result<Vec<Finding>> {
    let state = image.state()?;
    image.verify_catalog_archives(&state)?;
    let records = quick.then(|| image.file_records(None)).transpose()?;
    let contents = records
        .as_ref()
        .map_or(Contents::Hash, Contents::Fingerprints);
    // Quick verification trusts committed manifest records, which CPS
    // verified before committing them, instead of parsing every manifest.
    let committed = quick.then_some(&state.installed);
    Ok(check_state(&image.root, &state, pristine, contents, committed, |_| true)?.findings)
}

/// Check an image's files against `state`, which need not be committed yet,
/// hashing every file whose recorded fingerprint no longer matches.
pub(crate) fn check_uncommitted(image: &Image, state: &State) -> Result<Checked> {
    let records = image.file_records(None)?;
    check_state(
        &image.root,
        state,
        false,
        Contents::Fingerprints(&records),
        Some(&state.installed),
        |_| true,
    )
}

/// Compute the ownership index from the installed manifests, re-verifying
/// every stored manifest against its signed KDL document and digest.
pub(crate) fn manifest_paths(state: &State) -> Result<BTreeMap<String, Managed>> {
    manifest_paths_since(state, None)
}

/// Compute the ownership index, re-verifying only manifests that differ from
/// the committed installed set.
///
/// CPS verifies every manifest before it first commits it, and transactions
/// reuse committed manifest records unchanged, so only manifests new to this
/// transaction need their KDL parsed again. Full verification still checks
/// every stored manifest.
pub(crate) fn manifest_paths_since(
    state: &State,
    committed: Option<&BTreeMap<String, Installed>>,
) -> Result<BTreeMap<String, Managed>> {
    let to_verify: Vec<(&String, &Installed)> = state
        .installed
        .iter()
        .filter(|(name, package)| {
            !committed
                .and_then(|committed| committed.get(*name))
                .is_some_and(|old| old.published == package.published)
        })
        .collect();
    crate::parallel::map_on(8, &to_verify, |(name, package)| {
        package.verify(name, &state.publishers)
    })?;
    let paths = effective_paths(&state.settings, &state.installed)?;
    state.settings.check_state_paths(&paths)?;
    Ok(paths)
}

/// Check managed paths of a transaction's state. `committed` is the image's
/// committed installed set, whose manifests were verified when committed.
pub(crate) fn check_transaction_state(
    root: &Root,
    state: &State,
    contents: Contents<'_>,
    committed: &BTreeMap<String, Installed>,
    include: impl Fn(&str) -> bool,
) -> Result<Checked> {
    check_state(root, state, false, contents, Some(committed), include)
}

fn check_state(
    root: &Root,
    state: &State,
    pristine: bool,
    contents: Contents<'_>,
    committed: Option<&BTreeMap<String, Installed>>,
    include: impl Fn(&str) -> bool,
) -> Result<Checked> {
    crate::plan::freeze::check(&state.settings.freezes, &state.installed)?;
    let expected = manifest_paths_since(state, committed)?;
    let mut findings = Vec::new();
    let mut fresh = BTreeMap::new();
    let mut stale = BTreeSet::new();
    if let Err(error) = check_dependencies(&state.installed) {
        findings.push(Finding::new(Code::Dependencies, error.to_string()));
    }
    if expected != state.paths {
        findings.push(Finding::new(
            Code::PathIndex,
            "path ownership index differs from installed manifests".into(),
        ));
    }
    // Quick verification guards changes that seal every file again, so a lost
    // seal must not stop it.
    let sealed_usr = matches!(contents, Contents::Hash) && root.exists(usr_index::INDEX)?;
    let to_check: Vec<(&String, &Managed)> =
        expected.iter().filter(|(path, _)| include(path)).collect();
    // Validate paths up front so errors propagate identically to sequential checks.
    for (path, _) in &to_check {
        validate_path(path)?;
    }
    let outcomes = crate::parallel::map(&to_check, |&(path, managed)| {
        let finding = |code, message| Finding::at(code, message, path, &managed.owners);
        if let Node::Hardlink { target } = &managed.node {
            let f = match root.hardlink_matches(path, target) {
                Ok(true) => None,
                Ok(false) => Some(finding(
                    Code::Hardlink,
                    format!("{path}: expected a hard link to {target}"),
                )),
                Err(error) => Some(finding(Code::Unreadable, format!("{path}: {error:#}"))),
            };
            return Ok((f, None, false));
        }
        let mut observed_fresh = None;
        let mut is_stale = false;
        let observed = match contents {
            Contents::Fingerprints(records) => {
                let record = records.get(path).map(|record| &record.observation);
                root.inspect_with(path, record).map(|inspected| {
                    if let Some(observation) = inspected.observed {
                        observed_fresh = Some(observation);
                    } else if record.is_some() && !inspected.trusted {
                        is_stale = true;
                    }
                    inspected.node
                })
            }
            Contents::Hash => root.inspect(path),
        };
        let observed = match observed {
            Ok(node) => node,
            Err(error) => {
                return Ok((
                    Some(finding(Code::Unreadable, format!("{path}: {error:#}"))),
                    observed_fresh,
                    is_stale,
                ));
            }
        };
        if sealed_usr
            && path.starts_with("usr/")
            && observed.as_ref() == Some(&managed.node)
            // Empty files are not sealed.
            && matches!(managed.node, Node::File { size: 1.., .. })
        {
            let lost = match root.file(path).and_then(|file| verity::measure(&file)) {
                Ok(Some(_)) => None,
                Ok(None) => Some(finding(
                    Code::Unsealed,
                    format!(
                        "{path}: lost its fs-verity seal, so the kernel refuses to read it; the \
                         next staged change seals it again"
                    ),
                )),
                Err(error) => Some(finding(Code::Unreadable, format!("{path}: {error:#}"))),
            };
            return Ok((lost, observed_fresh, is_stale));
        }
        if observed.as_ref() == Some(&managed.node)
            || (!pristine && managed.implicit && observed.as_ref().is_some_and(Node::is_dir))
        {
            return Ok((None, observed_fresh, is_stale));
        }
        let (code, reason) = match (&managed.node, &observed) {
            (_, None) if !pristine && managed.preserve => {
                return Ok((
                    Some(finding(
                        Code::ConfigRemoved,
                        format!("locally removed config {path}"),
                    )),
                    observed_fresh,
                    is_stale,
                ));
            }
            (
                Node::File {
                    mode,
                    owner,
                    group,
                    capabilities,
                    ..
                },
                Some(Node::File {
                    mode: actual_mode,
                    owner: actual_owner,
                    group: actual_group,
                    capabilities: actual_capabilities,
                    ..
                }),
            ) if !pristine
                && managed.preserve
                && (mode, owner, group, capabilities)
                    == (actual_mode, actual_owner, actual_group, actual_capabilities) =>
            {
                return Ok((
                    Some(finding(
                        Code::ConfigModified,
                        format!("locally modified config {path}"),
                    )),
                    observed_fresh,
                    is_stale,
                ));
            }
            (_, None) => (Code::Missing, "missing".to_owned()),
            (file @ Node::File { .. }, Some(observed @ Node::File { .. }))
                if file.capabilities() != observed.capabilities() =>
            {
                (Code::Capabilities, "file capabilities differ".to_owned())
            }
            (expected, Some(observed))
                if expected.ownership().is_some_and(|(owner, group)| {
                    observed.ownership() != Some((owner, group))
                        && observed.with_ownership(owner, group) == *expected
                }) =>
            {
                let show = |node: &Node| {
                    node.ownership()
                        .map(|(owner, group)| format!("{owner}:{group}"))
                        .unwrap_or_default()
                };
                (
                    Code::Ownership,
                    format!("owned by {}, expected {}", show(observed), show(expected)),
                )
            }
            (expected, Some(observed)) => (
                difference(expected, observed),
                "content, type, or metadata differs".to_owned(),
            ),
        };
        Ok((
            Some(finding(code, format!("{path}: {reason}"))),
            observed_fresh,
            is_stale,
        ))
    })?;
    for ((path, _), (finding, observed_fresh, is_stale)) in to_check.into_iter().zip(outcomes) {
        if let Some(f) = finding {
            findings.push(f);
        }
        if let Some(obs) = observed_fresh {
            fresh.insert(path.clone(), obs);
        }
        if is_stale {
            stale.insert(path.clone());
        }
    }
    if pristine {
        let aliases = hardlink_groups(&expected);
        // Triggers own what their output patterns cover, and their contents
        // are not part of any manifest.
        let generated = crate::triggers::active_outputs(&state.installed, &expected);
        // The /etc state that the systemd actions of installed packages write.
        let actions = crate::systemd::ActionOutputs::of(root, state)?;
        let var = crate::image::VAR_DIRECTORY;
        match root.dir(var) {
            Ok(directory) => {
                for entry in fs::read_dir(Root::fd_path(&directory))? {
                    let name = entry?.file_name();
                    let name = name.to_string_lossy();
                    findings.push(Finding::unowned(
                        Code::VarNotEmpty,
                        format!(
                            "unexpected path \"{var}/{name}\": an inactive root leaves /var empty \
                             for tmpfiles.d to populate at boot"
                        ),
                        &format!("{var}/{name}"),
                    ));
                }
            }
            // An installer may already have mounted the /var subvolume
            // there. It is outside the image, so its contents are skipped.
            Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::XDEV) => {}
            Err(error)
                if matches!(
                    error.downcast_ref::<Errno>(),
                    Some(&(Errno::NOENT | Errno::NOTDIR | Errno::LOOP))
                ) =>
            {
                findings.push(Finding::unowned(
                    Code::VarMissing,
                    format!("missing directory {var:?}, the mount point of /var"),
                    var,
                ));
            }
            Err(error) => return Err(error).context("inspecting the /var mount point"),
        }
        root.walk_skipping(
            &[crate::image::STATE_DIRECTORY, var],
            |path, entry, info| {
                let kind = FileType::from_raw_mode(info.st_mode);
                let Some(managed) = expected.get(path) else {
                    if crate::triggers::generated(&generated, path) {
                        return Ok(false);
                    }
                    // Descend into what the actions create, since its other
                    // entries need an owner of their own.
                    if actions.covers(path, entry, kind) {
                        return Ok(true);
                    }
                    findings.push(Finding::unowned(
                        Code::Unmanaged,
                        format!("unmanaged path {path:?}"),
                        path,
                    ));
                    return Ok(false);
                };
                let file = match &managed.node {
                    Node::Hardlink { target } => expected.get(target).unwrap_or(managed),
                    _ => managed,
                };
                let links = 1 + aliases.get(path).map_or(0, Vec::len);
                if kind == FileType::RegularFile
                    && !matches!(managed.node, Node::Hardlink { .. })
                    && info.st_nlink as usize != links
                {
                    findings.push(Finding::at(
                        Code::LinkCount,
                        format!(
                            "unexpected hard link count at {path:?}: expected {links}, found {}",
                            info.st_nlink
                        ),
                        path,
                        &managed.owners,
                    ));
                }
                if matches!(kind, FileType::RegularFile | FileType::Directory)
                    && Root::has_xattrs(entry, file.node.capabilities().is_some())
                        .with_context(|| format!("listing attributes at {path:?}"))?
                {
                    findings.push(Finding::at(
                        Code::Xattrs,
                        format!("unexpected extended attributes at {path:?}"),
                        path,
                        &managed.owners,
                    ));
                }
                Ok(true)
            },
        )?;
    }
    Ok(Checked {
        findings,
        observed: fresh,
        stale,
    })
}

/// The first of type, content, mode, and ownership in which a managed node
/// and what is on disk differ.
fn difference(expected: &Node, observed: &Node) -> Code {
    match (expected, observed) {
        (
            Node::File {
                sha256, size, mode, ..
            },
            Node::File {
                sha256: actual_sha256,
                size: actual_size,
                mode: actual_mode,
                ..
            },
        ) => {
            if (sha256, size) != (actual_sha256, actual_size) {
                Code::Content
            } else if mode != actual_mode {
                Code::Mode
            } else {
                Code::Ownership
            }
        }
        (
            Node::Dir { mode, .. },
            Node::Dir {
                mode: actual_mode, ..
            },
        ) if mode != actual_mode => Code::Mode,
        (
            Node::Symlink { target, .. },
            Node::Symlink {
                target: actual_target,
                ..
            },
        ) if target != actual_target => Code::Content,
        (Node::Dir { .. }, Node::Dir { .. }) | (Node::Symlink { .. }, Node::Symlink { .. }) => {
            Code::Ownership
        }
        _ => Code::Type,
    }
}
