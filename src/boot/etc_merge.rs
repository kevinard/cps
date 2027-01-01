//! Three-way merge of `/etc` into a pending trial when the running system
//! shuts down.
//!
//! Staging records the new root's `/etc`, before the plan changes it, as the
//! merge base. At shutdown, [`finalize`] compares the running root's `/etc`
//! ("ours") and the trial's ("theirs") with that base. It builds the merged
//! tree beside the trial's `/etc` and swaps it in with one `RENAME_EXCHANGE`,
//! so a crash leaves the trial's `/etc` either untouched or fully merged.
//!
//! The merge is idempotent: running it again with the same inputs changes
//! nothing, and after a merge the recorded base becomes the running `/etc`
//! it merged, so a later run carries only the edits made since.

mod decision;
mod records;
mod tree;
mod trees;

use decision::plan;
use records::record_digests;
#[cfg(test)]
use records::{merge_records, unique_ids};
pub(crate) use tree::copy_entry;
use tree::{
    Builder, Conflict, Source, ensure_dirs, open_dir, remove_entry_tree, remove_tree, scan, visit,
};

pub(crate) use trees::{TreeMerge, merge_trees};

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self},
    io::Write as _,
    os::unix::fs::PermissionsExt,
    path::Path,
};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use rustix::{
    fs::{AtFlags, RenameFlags, fstat, renameat_with, statat, syncfs, unlinkat},
    io::Errno,
};
use serde::{Deserialize, Serialize};

use crate::image::{CONFIG_UPDATES_DIRECTORY, Image, Managed, accounts::Accounts, root::Root};

/// The merge base in the trial's image state, written at staging.
pub(crate) const BASE: &str = "etc-base.json";
/// The report of the last merge into this root, in its image state.
pub(crate) const REPORT: &str = "etc-merge.json";
/// The largest account database that the record merge reads.
const RECORDS_LIMIT: u64 = 16 << 20;
/// Marks a trial whose /etc must be merged from the running root before
/// its boot can be blessed.
const REQUIRED: &str = "etc-merge-required";
/// Private working directory in the trial's image state.
const SCRATCH: &str = "etc-merge";
/// Local versions saved by the merge, below the configuration review area.
pub(crate) const STASH: &str = "etc-merge";
const ETC: &str = "etc";
const FORMAT: u32 = 1;
/// Account databases merged record by record, keyed by their first field.
const RECORDS: [&str; 6] = [
    "etc/passwd",
    "etc/group",
    "etc/shadow",
    "etc/gshadow",
    "etc/subuid",
    "etc/subgid",
];

/// Account databases that describe the same accounts. Each pair merges or
/// conflicts as a whole, so a user added to one is never missing from the other.
const PAIRS: [(&str, &str); 2] = [("etc/passwd", "etc/shadow"), ("etc/group", "etc/gshadow")];

/// One path below `/etc`. Timestamps are not compared.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Entry {
    File {
        mode: u32,
        uid: u32,
        gid: u32,
        size: u64,
        sha256: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        xattrs: BTreeMap<String, String>,
    },
    Dir {
        mode: u32,
        uid: u32,
        gid: u32,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        xattrs: BTreeMap<String, String>,
    },
    Symlink {
        target: String,
        uid: u32,
        gid: u32,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        xattrs: BTreeMap<String, String>,
    },
    /// A FIFO, socket or device node. `mode` includes the file type.
    Special {
        mode: u32,
        uid: u32,
        gid: u32,
        rdev: u64,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        xattrs: BTreeMap<String, String>,
    },
}

impl Entry {
    fn xattrs(&self) -> &BTreeMap<String, String> {
        match self {
            Self::File { xattrs, .. }
            | Self::Dir { xattrs, .. }
            | Self::Symlink { xattrs, .. }
            | Self::Special { xattrs, .. } => xattrs,
        }
    }

    fn is_dir(&self) -> bool {
        matches!(self, Self::Dir { .. })
    }

    /// The mode, owner and attributes, without the contents.
    fn metadata(&self) -> Option<(u32, u32, u32, &BTreeMap<String, String>)> {
        match self {
            Self::File {
                mode,
                uid,
                gid,
                xattrs,
                ..
            } => Some((*mode, *uid, *gid, xattrs)),
            _ => None,
        }
    }
}

/// A recorded `/etc`: the merge base, or the result of a scan.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Manifest {
    format: u32,
    entries: BTreeMap<String, Entry>,
    /// Mount points and nested subvolumes, which the merge leaves alone.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    opaque: BTreeSet<String>,
    /// The contents of the account databases in a scan, for the record
    /// merge. A merge base keeps only `record_digests`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    records: BTreeMap<String, String>,
    /// In a merge base: the SHA-256 of each record of each account database,
    /// by the record's name. The merge only compares base records, so the
    /// base never keeps password hashes or other account data.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    record_digests: BTreeMap<String, BTreeMap<String, String>>,
    /// In a merge base: the stash directories of completed merges, which a
    /// later merge into the same trial must keep.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    stashes: BTreeSet<String>,
}

impl Manifest {
    /// This scan as a merge base, with record digests instead of records.
    fn into_base(mut self) -> Result<Self> {
        for (path, text) in std::mem::take(&mut self.records) {
            let text = STANDARD
                .decode(text)
                .context("invalid recorded account database")?;
            // A database that does not parse merges nothing, as before.
            if let Some(digests) = record_digests(&text) {
                self.record_digests.insert(path, digests);
            }
        }
        Ok(self)
    }

    fn record(&self, path: &str) -> Result<Option<Vec<u8>>> {
        self.records
            .get(path)
            .map(|text| {
                STANDARD
                    .decode(text)
                    .context("invalid recorded account database")
            })
            .transpose()
    }
}

/// A scan, with the inode of each regular file for hard link groups.
struct Scan {
    manifest: Manifest,
    inodes: BTreeMap<String, (u64, u64)>,
}

/// What the merge does with one path that the administrator changed.
#[derive(Clone, Debug, Eq, PartialEq)]
enum Action {
    /// Copy the running version into the trial, or remove the path.
    Take,
    /// Keep the local edit of a preserved file, and offer the trial's
    /// version for review as a pending configuration update.
    ConfigUpdate,
    /// Write account databases merged record by record.
    Records {
        content: Vec<u8>,
        /// Keep the running file's metadata, which only it changed.
        running_metadata: bool,
    },
    /// Keep the trial's version and save the running one for review.
    Conflict(Reason),
    /// Keep the trial's version without saving anything.
    Keep(Reason),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Reason {
    BothChanged,
    Drift,
    RemovedManaged,
    Generated,
    ParentRemoved,
    NotEmpty,
    Opaque,
    Paired,
}

impl Reason {
    fn describe(self) -> &'static str {
        match self {
            Self::BothChanged => "changed both locally and by the update",
            Self::Drift => {
                "differs from its package, and only configuration marked preserve is carried \
                 into a new environment"
            }
            Self::RemovedManaged => "removed on the running system but installed by a package",
            Self::Generated => "generated by a trigger in the new environment",
            Self::ParentRemoved => "its directory was removed or replaced by the update",
            Self::NotEmpty => "removed locally, but the update added files to it",
            Self::Opaque => "a mount point or nested subvolume",
            Self::Paired => {
                "its paired account database keeps the update's version, and the two must match"
            }
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct EtcConflict {
    pub path: String,
    pub reason: String,
    /// The saved running version, relative to the root, if there was one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved: Option<String>,
}

impl From<Conflict> for EtcConflict {
    fn from(conflict: Conflict) -> Self {
        Self {
            path: conflict.path,
            reason: conflict.reason.describe().into(),
            saved: conflict.saved,
        }
    }
}

/// What a merge carried into the trial.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct EtcMergeReport {
    pub revision: u64,
    /// Paths copied from, or removed as on, the running system.
    pub applied: Vec<String>,
    /// Account databases merged record by record.
    pub merged: Vec<String>,
    /// Preserved files that keep the local edit, with the update's version
    /// pending review.
    pub config_updates: Vec<String>,
    /// Paths that keep the trial's version.
    pub conflicts: Vec<EtcConflict>,
}

impl EtcMergeReport {
    pub(crate) fn is_empty(&self) -> bool {
        self.applied.is_empty()
            && self.merged.is_empty()
            && self.config_updates.is_empty()
            && self.conflicts.is_empty()
    }
}

/// The trial's package state that decides what the merge may change.
pub(crate) struct Policy<'a> {
    pub paths: &'a BTreeMap<String, Managed>,
    pub generated: Vec<&'a str>,
    /// The trial's accounts, which the owner names of its paths resolve
    /// against on both sides: the trial starts as a copy of the running
    /// root, and sysusers.d only adds accounts.
    pub accounts: &'a Accounts,
}

/// Record the merge base in a new root before its plan changes `/etc`.
///
/// It also removes merge leftovers that the new root inherited.
pub(crate) fn record_base(root: &Root) -> Result<()> {
    let state = root.open_image_state()?;
    remove_tree(&state, SCRATCH)?;
    for inherited in [REPORT, REQUIRED] {
        match unlinkat(state.as_file(), inherited, AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => {}
            Err(error) => return Err(error).context("removing an inherited /etc merge record"),
        }
    }
    let scan = scan(Source::Root(root), true).context("recording /etc as the merge base")?;
    write_private(
        &state,
        BASE,
        &serde_json::to_vec(&scan.manifest.into_base()?)?,
    )
}

/// Require the shutdown merge of the running /etc before `root`, a trial
/// that system commands staged, counts as healthy.
///
/// Staging selects the trial for the next boot right away, and the merge
/// runs only at a clean shutdown. A crash or a forced reboot skips it, so the
/// trial would boot with /etc as it was at staging. The marker makes the
/// health check fail until a merge for the trial's revision completes, so
/// such a boot is never blessed and systemd-boot returns to the root that
/// kept the local changes.
pub(crate) fn require_merge(image: &Image) -> Result<()> {
    let revision = image.settings()?.revision;
    write_private(&image.state_dir, REQUIRED, revision.to_string().as_bytes())
}

/// Why an image is not healthy yet because its required /etc merge has not
/// completed for its revision.
pub(crate) fn missing_merge(image: &Image) -> Result<Option<String>> {
    let required = match image.state_dir.read_file(REQUIRED) {
        Ok(bytes) => String::from_utf8(bytes)?
            .parse::<u64>()
            .context("reading the required /etc merge")?,
        Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error),
    };
    let revision = image.settings()?.revision;
    // Live changes after a blessed trial booted raise its revision.
    if required != revision {
        return Ok(None);
    }
    let report = match image.state_dir.read_file(REPORT) {
        Ok(bytes) => Some(serde_json::from_slice::<EtcMergeReport>(&bytes)?),
        Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::NOENT) => None,
        Err(error) => return Err(error),
    };
    Ok(report
        .is_none_or(|report| report.revision != revision)
        .then(|| {
            "the /etc changes made on the running system since staging were not merged into \
             this trial, because the system did not shut down cleanly. Boot the previous \
             environment, which keeps them, and stage the change again"
                .to_owned()
        }))
}

/// Remove what merges left in the running root: the scratch tree of an
/// interrupted merge, and the merge base, which only a pending trial uses.
/// A booted root no longer needs it, and snapshots of it would carry it on.
pub(crate) fn remove_leftovers(root: &Root) -> Result<()> {
    let state = root.open_image_state()?;
    remove_tree(&state, SCRATCH)?;
    match unlinkat(state.as_file(), BASE, AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => Ok(()),
        Err(error) => Err(error).context("removing the /etc merge base"),
    }
}

/// The stash directory for this merge: `REVISION`, or `REVISION-N` when an
/// earlier, completed merge into the same trial revision saved versions
/// already, so a later run never replaces them. A retry of an interrupted
/// run gets the same name, since its stash is not recorded as completed.
fn stash_name(completed: &BTreeSet<String>, revision: u64) -> String {
    (1u32..)
        .map(|attempt| match attempt {
            1 => revision.to_string(),
            n => format!("{revision}-{n}"),
        })
        .find(|name| !completed.contains(name))
        .expect("the stash names are unbounded")
}

/// The report of the last merge into a root.
#[cfg(test)]
pub(crate) fn last_report(root: &Path) -> Result<Option<EtcMergeReport>> {
    let state = Root::open(root)?.open_image_state()?;
    match state.read_file(REPORT) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::NOENT) => Ok(None),
        Err(error) => Err(error),
    }
}

/// The steps of [`finalize`], for interruption tests.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Step {
    Built,
    Recorded,
    Stashed,
    Exchanged,
    Rebased,
}

/// Merge the running `/etc` into the trial whose image is open exclusively.
///
/// Returns `None` when the trial has no merge base.
pub(crate) fn finalize(trial: &Image, running: &Root) -> Result<Option<EtcMergeReport>> {
    finalize_with(trial, running, |_| Ok(()))
}

pub(crate) fn finalize_with(
    trial: &Image,
    running: &Root,
    mut step: impl FnMut(Step) -> Result<()>,
) -> Result<Option<EtcMergeReport>> {
    trial.require_clean()?;
    let state_dir = &trial.state_dir;
    // Whatever an earlier attempt left here is either an unfinished merged
    // tree or the replaced /etc. Neither is needed.
    remove_tree(state_dir, SCRATCH)?;
    let base: Manifest = match state_dir.read_file(BASE) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("reading the /etc merge base")?,
        Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error).context("reading the /etc merge base"),
    };
    ensure!(base.format == FORMAT, "unsupported /etc merge base format");
    let state = trial.state()?;
    let revision = state.settings.revision;
    let policy = Policy {
        paths: &state.paths,
        generated: crate::triggers::active_outputs(&state.installed, &state.paths),
        accounts: trial.root.accounts(),
    };
    let ours = scan(Source::Root(running), true).context("reading the running /etc")?;
    ensure!(
        ours.manifest.entries.contains_key(ETC),
        "the running root has no /etc"
    );
    let theirs = scan(Source::Root(&trial.root), true).context("reading the trial's /etc")?;
    let actions = plan(&base, &ours.manifest, &theirs.manifest, &policy)?;
    let mut report = EtcMergeReport {
        revision,
        ..EtcMergeReport::default()
    };
    if actions.is_empty() {
        write_private(state_dir, REPORT, &serde_json::to_vec_pretty(&report)?)?;
        return Ok(Some(report));
    }
    let stash_name = stash_name(&base.stashes, revision);
    let scratch = state_dir.ensure_dir(SCRATCH)?;
    let changes_tree = actions.values().any(|action| {
        matches!(
            action,
            Action::Take | Action::ConfigUpdate | Action::Records { .. }
        )
    });
    let mut builder = Builder {
        trial: Source::Root(&trial.root),
        running: Source::Root(running),
        replaces_trial: true,
        scratch: &scratch,
        ours: &ours,
        theirs: &theirs.manifest,
        links: BTreeMap::new(),
        dir_owner: (state.settings.uid, state.settings.gid),
        stash_prefix: format!("{CONFIG_UPDATES_DIRECTORY}/{STASH}/{stash_name}"),
        report: &mut report,
        conflicts: Vec::new(),
    };
    if changes_tree {
        builder.clone_theirs(&theirs)?;
    }
    let config_updates = builder.apply(&actions, &policy, revision)?;
    let conflicts = builder.conflicts;
    report.conflicts = conflicts.into_iter().map(EtcConflict::from).collect();
    syncfs(trial.root.as_file()).context("flushing the merged /etc")?;
    step(Step::Built)?;

    // The steps before the exchange are correct with either /etc. A pending
    // update whose vendor copy matches the trial's file is resolved either way.
    trial.add_config_updates(&config_updates)?;
    step(Step::Recorded)?;
    if statat(scratch.as_file(), "stash", AtFlags::SYMLINK_NOFOLLOW).is_ok() {
        let parent = ensure_dirs(
            &trial.root,
            &format!("{CONFIG_UPDATES_DIRECTORY}/{STASH}"),
            (state.settings.uid, state.settings.gid),
            0o755,
        )?;
        // A stash that an interrupted run of this merge saved is replaced.
        remove_entry_tree(&parent, &stash_name)?;
        renameat_with(
            scratch.as_file(),
            "stash",
            &parent,
            stash_name.as_str(),
            RenameFlags::NOREPLACE,
        )
        .context("saving the running versions of conflicting paths")?;
        parent.sync_all()?;
        scratch.as_file().sync_all()?;
    }
    step(Step::Stashed)?;

    if changes_tree {
        let flags = if statat(trial.root.as_file(), ETC, AtFlags::SYMLINK_NOFOLLOW).is_ok() {
            RenameFlags::EXCHANGE
        } else {
            RenameFlags::NOREPLACE
        };
        renameat_with(scratch.as_file(), ETC, trial.root.as_file(), ETC, flags)
            .context("exchanging the trial's /etc with the merged tree")?;
        trial.root.as_file().sync_all()?;
        scratch.as_file().sync_all()?;
    }
    step(Step::Exchanged)?;

    // Later runs only need the edits made after this one, and keep the
    // versions this one saved.
    let mut rebased = ours.manifest.into_base()?;
    rebased.stashes = base.stashes;
    if report
        .conflicts
        .iter()
        .any(|conflict| conflict.saved.is_some())
    {
        rebased.stashes.insert(stash_name);
    }
    write_private(state_dir, BASE, &serde_json::to_vec(&rebased)?)?;
    write_private(state_dir, REPORT, &serde_json::to_vec_pretty(&report)?)?;
    step(Step::Rebased)?;
    drop(scratch);
    remove_tree(state_dir, SCRATCH)?;
    syncfs(trial.root.as_file())?;
    Ok(Some(report))
}

/// Replace a root-only file in the image state.
fn write_private(state: &Root, name: &str, bytes: &[u8]) -> Result<()> {
    let directory = Root::fd_path(state.as_file());
    let mut file = tempfile::Builder::new()
        .prefix(".cps-etc-")
        .permissions(fs::Permissions::from_mode(0o600))
        .tempfile_in(&directory)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(directory.join(name))?;
    state.as_file().sync_all()?;
    Ok(())
}

/// Saved running versions in a root: (revision, path, saved copy).
pub(crate) fn saved_versions(root: &Path) -> Result<Vec<(u64, String, String)>> {
    let root = Root::open(root)?;
    let prefix = format!("{CONFIG_UPDATES_DIRECTORY}/{STASH}");
    let stash = match root.dir(&prefix) {
        Ok(stash) => stash,
        Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::NOENT) => {
            return Ok(Vec::new());
        }
        Err(error) => return Err(error),
    };
    let mut saved = Vec::new();
    for revision in fs::read_dir(Root::fd_path(&stash))? {
        let revision = revision?;
        let file_name = revision.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        // A merge that ran again for the same revision saves `N-ATTEMPT`.
        let (number, attempt) = name.split_once('-').unwrap_or((name, "0"));
        let (Ok(number), Ok(attempt)) = (number.parse::<u64>(), attempt.parse::<u64>()) else {
            continue;
        };
        let directory = Root::open(&revision.path())?;
        let mut scan = Scan {
            manifest: Manifest::default(),
            inodes: BTreeMap::new(),
        };
        let top = match open_dir(directory.as_file(), ETC) {
            Ok(top) => top,
            Err(_) => continue,
        };
        let info = fstat(&top)?;
        visit(&top, ETC, info.st_dev, false, false, &mut scan)?;
        for (path, entry) in scan.manifest.entries {
            if !entry.is_dir() {
                let copy = format!("{prefix}/{name}/{path}");
                saved.push(((number, attempt), path, copy));
            }
        }
    }
    // Attempts sort as numbers, so attempt 10 follows attempt 9.
    saved.sort();
    Ok(saved
        .into_iter()
        .map(|((number, _), path, copy)| (number, path, copy))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Node, digest};

    fn file(text: &str) -> Entry {
        file_with(text, 0o644)
    }

    fn file_with(text: &str, mode: u32) -> Entry {
        Entry::File {
            mode,
            uid: 0,
            gid: 0,
            size: text.len() as u64,
            sha256: digest(text.as_bytes()),
            xattrs: BTreeMap::new(),
        }
    }

    fn dir() -> Entry {
        Entry::Dir {
            mode: 0o755,
            uid: 0,
            gid: 0,
            xattrs: BTreeMap::new(),
        }
    }

    fn manifest(entries: &[(&str, Entry)]) -> Manifest {
        let mut manifest = Manifest {
            format: FORMAT,
            ..Manifest::default()
        };
        manifest.entries.insert(ETC.into(), dir());
        for (path, entry) in entries {
            manifest.entries.insert((*path).into(), entry.clone());
        }
        manifest
    }

    fn managed(text: &str, preserve: bool) -> Managed {
        Managed {
            node: Node::File {
                sha256: digest(text.as_bytes()),
                size: text.len() as u64,
                mode: 0o644,
                owner: "root".into(),
                group: "root".into(),
                capabilities: None,
            },
            owners: BTreeSet::from(["system/base".to_owned()]),
            preserve,
            implicit: false,
            original_name: None,
        }
    }

    #[test]
    fn records_merge_by_key_and_conflict_on_shared_changes() {
        // The base keeps only record digests.
        let merge_records = |base: &[u8], ours: &[u8], theirs: &[u8]| {
            super::merge_records(&record_digests(base).unwrap(), ours, theirs)
        };
        let base = b"root:x:0:0::/root:/bin/sh\nbin:x:1:1::/:/bin/false\nold:x:2:2::/:/bin/false\n";
        // The trial adds a system user. The running system changes root's
        // shell, adds alice and removes old.
        let theirs = b"root:x:0:0::/root:/bin/sh\nbin:x:1:1::/:/bin/false\nold:x:2:2::/:/bin/false\nsysd:x:9:9::/:/bin/false\n";
        let ours = b"root:x:0:0::/root:/bin/zsh\nbin:x:1:1::/:/bin/false\nalice:x:1000:1000::/home/alice:/bin/sh\n";
        assert_eq!(
            merge_records(base, ours, theirs).as_deref(),
            Some(
                &b"root:x:0:0::/root:/bin/zsh\nbin:x:1:1::/:/bin/false\nsysd:x:9:9::/:/bin/false\nalice:x:1000:1000::/home/alice:/bin/sh\n"[..]
            )
        );
        // The same new record on both sides is no conflict.
        assert_eq!(
            merge_records(b"", b"a:1\n", b"a:1\n").as_deref(),
            Some(&b"a:1\n"[..])
        );
        // One record changed differently on both sides.
        assert_eq!(merge_records(b"a:1\n", b"a:2\n", b"a:3\n"), None);
        // The trial removed a record that the running system changed.
        assert_eq!(merge_records(b"a:1\nb:1\n", b"a:2\nb:1\n", b"b:1\n"), None);
        // The trial removed a record that the running system kept.
        assert_eq!(
            merge_records(b"a:1\nb:1\n", b"a:1\nb:2\n", b"b:1\n").as_deref(),
            Some(&b"b:2\n"[..])
        );
        // Lines that are not keyed records make the file a conflict.
        assert_eq!(merge_records(b"", b"a:1\na:2\n", b""), None);
        assert_eq!(merge_records(b"", b"# comment\n", b""), None);
        assert_eq!(merge_records(b"", b":x\n", b""), None);
        assert_eq!(
            merge_records(b"a:1\n", b"", b"a:1\n").as_deref(),
            Some(&b""[..])
        );
    }

    #[test]
    fn plan_carries_local_changes_and_keeps_package_files_consistent() -> Result<()> {
        let paths = BTreeMap::from([
            ("etc/preserved".to_owned(), managed("vendor 2", true)),
            ("etc/unchanged.conf".to_owned(), managed("vendor", true)),
            ("etc/package".to_owned(), managed("package 2", false)),
            ("etc/required".to_owned(), managed("required", false)),
            ("etc/moded".to_owned(), managed("vendor", true)),
        ]);
        let base = manifest(&[
            ("etc/preserved", file("vendor 1")),
            ("etc/unchanged.conf", file("vendor")),
            ("etc/package", file("package 1")),
            ("etc/required", file("required")),
            ("etc/moded", file("vendor")),
            ("etc/hostname", file("canopa")),
            ("etc/motd", file("hello")),
            ("etc/deleted", file("old")),
            ("etc/same", file("before")),
            ("etc/ld.so.cache", file("cache 1")),
            (
                "etc/localtime",
                Entry::Symlink {
                    target: "UTC".into(),
                    uid: 0,
                    gid: 0,
                    xattrs: BTreeMap::new(),
                },
            ),
            ("etc/mounted", dir()),
            ("etc/mounted/inner", file("inner")),
        ]);
        let mut ours = base.clone();
        let mut theirs = base.clone();
        for (path, entry) in [
            ("etc/preserved", file("vendor 2")),
            ("etc/package", file("package 2")),
            ("etc/hostname", file("staged")),
            ("etc/same", file("after")),
            ("etc/ld.so.cache", file("cache 2")),
        ] {
            theirs.entries.insert(path.into(), entry);
        }
        for (path, entry) in [
            ("etc/preserved", file("local")),
            ("etc/unchanged.conf", file("local")),
            ("etc/package", file("drift")),
            ("etc/moded", file_with("vendor", 0o600)),
            ("etc/hostname", file("workstation")),
            ("etc/motd", file_with("hello", 0o600)),
            ("etc/new", file("new")),
            ("etc/same", file("after")),
            ("etc/ld.so.cache", file("cache 3")),
            (
                "etc/localtime",
                Entry::Symlink {
                    target: "Europe/Paris".into(),
                    uid: 0,
                    gid: 0,
                    xattrs: BTreeMap::new(),
                },
            ),
        ] {
            ours.entries.insert(path.into(), entry);
        }
        ours.entries.remove("etc/deleted");
        ours.entries.remove("etc/required");
        // A mount point hides what the snapshot recorded beneath it.
        ours.entries.remove("etc/mounted");
        ours.entries.remove("etc/mounted/inner");
        ours.opaque.insert("etc/mounted".into());
        let empty = tempfile::tempdir()?;
        let accounts = Accounts::new(std::fs::File::open(empty.path())?);
        let policy = Policy {
            paths: &paths,
            generated: vec!["etc/ld.so.cache"],
            accounts: &accounts,
        };
        let actions = plan(&base, &ours, &theirs, &policy)?;
        let expected = BTreeMap::from([
            ("etc/preserved", Action::ConfigUpdate),
            ("etc/unchanged.conf", Action::Take),
            ("etc/package", Action::Conflict(Reason::Drift)),
            ("etc/required", Action::Keep(Reason::RemovedManaged)),
            ("etc/moded", Action::Conflict(Reason::Drift)),
            ("etc/hostname", Action::Conflict(Reason::BothChanged)),
            ("etc/motd", Action::Take),
            ("etc/new", Action::Take),
            ("etc/deleted", Action::Take),
            ("etc/ld.so.cache", Action::Keep(Reason::Generated)),
            ("etc/localtime", Action::Take),
            ("etc/mounted", Action::Keep(Reason::Opaque)),
        ]);
        assert_eq!(
            actions,
            expected
                .into_iter()
                .map(|(path, action)| (path.to_owned(), action))
                .collect()
        );
        // Once the running /etc is the base, nothing is left to merge.
        assert!(plan(&ours, &ours, &theirs, &policy)?.is_empty());
        Ok(())
    }

    #[test]
    fn preserved_account_databases_merge_and_keep_manifest_metadata() -> Result<()> {
        let passwd = |text: &str| -> (Entry, String) { (file(text), STANDARD.encode(text)) };
        let paths = BTreeMap::from([("etc/group".to_owned(), managed("wheel:x:10:\n", true))]);
        let mut base = manifest(&[]);
        let mut ours = manifest(&[]);
        let mut theirs = manifest(&[]);
        for (manifest, text) in [
            (&mut base, "wheel:x:10:\n"),
            (&mut ours, "wheel:x:10:alice\nalice:x:1000:\n"),
            (&mut theirs, "wheel:x:10:\nsysd:x:9:\n"),
        ] {
            let (entry, record) = passwd(text);
            manifest.entries.insert("etc/group".into(), entry);
            manifest.records.insert("etc/group".into(), record);
        }
        // A recorded base keeps only record digests.
        let base = base.into_base()?;
        assert!(base.records.is_empty() && !base.record_digests.is_empty());
        let empty = tempfile::tempdir()?;
        let accounts = Accounts::new(std::fs::File::open(empty.path())?);
        let policy = Policy {
            paths: &paths,
            generated: Vec::new(),
            accounts: &accounts,
        };
        assert_eq!(
            plan(&base, &ours, &theirs, &policy)?["etc/group"],
            Action::Records {
                content: b"wheel:x:10:alice\nsysd:x:9:\nalice:x:1000:\n".to_vec(),
                running_metadata: false,
            }
        );
        // Mode changed on the running system makes the package file drift.
        ours.entries
            .insert("etc/group".into(), file_with("wheel:x:10:alice\n", 0o600));
        assert_eq!(
            plan(&base, &ours, &theirs, &policy)?["etc/group"],
            Action::Conflict(Reason::Drift)
        );
        Ok(())
    }

    #[test]
    fn account_merges_keep_the_changed_metadata_and_unique_ids() -> Result<()> {
        let accounts = |text: &str, mode: u32| -> (Entry, String) {
            (file_with(text, mode), STANDARD.encode(text))
        };
        let paths = BTreeMap::new();
        let empty = tempfile::tempdir()?;
        let no_accounts = Accounts::new(std::fs::File::open(empty.path())?);
        let policy = Policy {
            paths: &paths,
            generated: Vec::new(),
            accounts: &no_accounts,
        };
        let root = "root:x:0:0::/root:/bin/sh\n";
        let case = |ours: (&str, u32), theirs: (&str, u32)| -> Result<Action> {
            let mut manifests = [manifest(&[]), manifest(&[]), manifest(&[])];
            for (manifest, (text, mode)) in manifests.iter_mut().zip([(root, 0o644), ours, theirs])
            {
                let (entry, record) = accounts(text, mode);
                manifest.entries.insert("etc/passwd".into(), entry);
                manifest.records.insert("etc/passwd".into(), record);
            }
            let [base, ours, theirs] = &manifests;
            let base = &base.clone().into_base()?;
            Ok(plan(base, ours, theirs, &policy)?
                .remove("etc/passwd")
                .unwrap())
        };
        let alice = format!("{root}alice:x:1000:1000::/home/alice:/bin/sh\n");
        let sysd = format!("{root}sysd:x:999:999::/:/bin/false\n");
        let merged =
            format!("{root}sysd:x:999:999::/:/bin/false\nalice:x:1000:1000::/home/alice:/bin/sh\n");
        // Only the trial changed the mode: the merge keeps the trial's.
        assert_eq!(
            case((&alice, 0o644), (&sysd, 0o640))?,
            Action::Records {
                content: merged.clone().into_bytes(),
                running_metadata: false,
            }
        );
        // Only the running system changed it: the merge keeps the running one's.
        assert_eq!(
            case((&alice, 0o600), (&sysd, 0o644))?,
            Action::Records {
                content: merged.into_bytes(),
                running_metadata: true,
            }
        );
        // Both changed it differently.
        assert_eq!(
            case((&alice, 0o600), (&sysd, 0o640))?,
            Action::Conflict(Reason::BothChanged)
        );
        // Each side gave a new account the same free UID.
        let backup = format!("{root}backup:x:999:999::/:/bin/false\n");
        assert_eq!(
            case((&backup, 0o644), (&sysd, 0o644))?,
            Action::Conflict(Reason::BothChanged)
        );
        assert!(unique_ids(b"a:x:1:\nb:x:2:\n"));
        assert!(!unique_ids(b"a:x:1:\nb:x:1:\n"));
        assert!(!unique_ids(b"a:x\n"));
        Ok(())
    }

    #[test]
    fn paired_account_databases_merge_or_conflict_together() -> Result<()> {
        let paths = BTreeMap::new();
        let empty = tempfile::tempdir()?;
        let accounts = Accounts::new(std::fs::File::open(empty.path())?);
        let policy = Policy {
            paths: &paths,
            generated: Vec::new(),
            accounts: &accounts,
        };
        let mut manifests = [manifest(&[]), manifest(&[]), manifest(&[])];
        // The running system added alice to both files. The update added
        // sysd to passwd but changed root's shadow line, which alice's
        // addition cannot merge with because both sides changed it.
        for (manifest, passwd, shadow) in [
            (
                0,
                "root:x:0:0::/:/bin/sh
",
                "root:!:1::::::
",
            ),
            (
                1,
                "root:x:0:0::/:/bin/sh
alice:x:1000:1000::/:/bin/sh
",
                "root:*:1::::::
alice:!:1::::::
",
            ),
            (
                2,
                "root:x:0:0::/:/bin/sh
sysd:x:999:999::/:/bin/false
",
                "root:x:2::::::
",
            ),
        ] {
            for (path, text) in [("etc/passwd", passwd), ("etc/shadow", shadow)] {
                manifests[manifest].entries.insert(path.into(), file(text));
                manifests[manifest]
                    .records
                    .insert(path.into(), STANDARD.encode(text));
            }
        }
        let [base, ours, theirs] = &manifests;
        let actions = plan(&base.clone().into_base()?, ours, theirs, &policy)?;
        assert_eq!(actions["etc/shadow"], Action::Conflict(Reason::BothChanged));
        assert_eq!(actions["etc/passwd"], Action::Conflict(Reason::Paired));
        Ok(())
    }

    #[test]
    fn implicit_directories_take_local_metadata() -> Result<()> {
        let paths = BTreeMap::from([(
            "etc/ssh".to_owned(),
            Managed {
                node: Node::Dir {
                    mode: 0o755,
                    owner: "root".into(),
                    group: "root".into(),
                },
                owners: BTreeSet::from(["system/base".to_owned()]),
                preserve: false,
                implicit: true,
                original_name: None,
            },
        )]);
        let empty = tempfile::tempdir()?;
        let accounts = Accounts::new(std::fs::File::open(empty.path())?);
        let policy = Policy {
            paths: &paths,
            generated: Vec::new(),
            accounts: &accounts,
        };
        let base = manifest(&[("etc/ssh", dir())]);
        let mut ours = base.clone();
        ours.entries.insert(
            "etc/ssh".into(),
            Entry::Dir {
                mode: 0o750,
                uid: 0,
                gid: 0,
                xattrs: BTreeMap::new(),
            },
        );
        assert_eq!(plan(&base, &ours, &base, &policy)?["etc/ssh"], Action::Take);
        Ok(())
    }

    #[test]
    fn scan_records_types_metadata_and_mount_points() -> Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir()?;
        let etc = dir.path().join("etc");
        fs::create_dir_all(etc.join("sub"))?;
        fs::write(etc.join("passwd"), "root:x:0:0::/:/bin/sh\n")?;
        fs::write(etc.join("sub/file"), "data")?;
        fs::set_permissions(etc.join("sub/file"), fs::Permissions::from_mode(0o640))?;
        fs::hard_link(etc.join("sub/file"), etc.join("sub/link"))?;
        symlink("target", etc.join("link"))?;
        let scan = scan(Source::Root(&Root::open(dir.path())?), true)?;
        let entries = &scan.manifest.entries;
        assert!(entries["etc"].is_dir() && entries["etc/sub"].is_dir());
        assert!(matches!(
            &entries["etc/sub/file"],
            Entry::File {
                mode: 0o640,
                size: 4,
                ..
            }
        ));
        assert!(
            matches!(&entries["etc/link"], Entry::Symlink { target, .. } if target == "target")
        );
        assert_eq!(scan.inodes["etc/sub/file"].0, scan.inodes["etc/sub/link"].0);
        assert_eq!(scan.inodes["etc/sub/file"].1, 2);
        assert_eq!(
            scan.manifest.record("etc/passwd")?.as_deref(),
            Some(&b"root:x:0:0::/:/bin/sh\n"[..])
        );
        assert!(scan.manifest.record("etc/sub/file")?.is_none());
        // A root without /etc reads as empty.
        let empty = tempfile::tempdir()?;
        assert!(scan_empty(empty.path())?);
        Ok(())
    }

    #[test]
    fn an_account_database_above_the_limit_merges_as_a_whole_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let etc = dir.path().join("etc");
        fs::create_dir_all(&etc)?;
        let line = "user:x:1000:1000::/home/user:/bin/sh\n";
        let text = line.repeat(usize::try_from(RECORDS_LIMIT)? / line.len() + 1);
        fs::write(etc.join("passwd"), &text)?;
        let scan = scan(Source::Root(&Root::open(dir.path())?), true)?;
        assert!(scan.manifest.record("etc/passwd")?.is_none());
        assert!(matches!(
            &scan.manifest.entries["etc/passwd"],
            Entry::File { size, sha256, .. }
                if *size == text.len() as u64 && *sha256 == digest(text.as_bytes())
        ));
        Ok(())
    }

    fn scan_empty(path: &Path) -> Result<bool> {
        Ok(scan(Source::Root(&Root::open(path)?), false)?
            .manifest
            .entries
            .is_empty())
    }
}
