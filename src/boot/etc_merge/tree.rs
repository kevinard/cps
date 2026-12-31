use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read, Write as _},
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use rustix::{
    fs::{
        AtFlags, FileType, Mode, OFlags, ResolveFlags, Stat, Timespec, Timestamps, XattrFlags,
        chmodat, chownat, fchmod, fchown, fstat, fstatfs, futimens, ioctl_ficlone, lgetxattr,
        lgetxattr_query, linkat, llistxattr, llistxattr_query, lremovexattr, lsetxattr, mkdirat,
        mknodat, openat, openat2, readlinkat, statat, symlinkat, unlinkat, utimensat,
    },
    io::Errno,
    process::{Gid, Uid},
};
use sha2::{Digest, Sha256};

use super::{
    Action, ETC, Entry, EtcMergeReport, FORMAT, Manifest, Policy, RECORDS, RECORDS_LIMIT, Reason,
    Scan,
};
use crate::{
    image::root::Root,
    model::{Node, digest},
    plan::config_update_prefix,
};

/// Where one side's `/etc` is. Merge paths start with `etc` either way.
#[derive(Clone, Copy)]
pub(super) enum Source<'a> {
    /// The `etc` directory of a root.
    Root(&'a Root),
    /// A directory that is an `/etc` itself, such as a factory `/etc`.
    Etc(&'a Root),
}

impl Source<'_> {
    fn open(self) -> Result<Option<File>> {
        match self {
            Self::Etc(etc) => Ok(Some(etc.as_file().try_clone()?)),
            Self::Root(root) => match open_dir(root.as_file(), ETC) {
                Ok(etc) => Ok(Some(etc)),
                Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::NOENT) => Ok(None),
                Err(error) => Err(error).context("opening /etc"),
            },
        }
    }

    /// Open the directory holding `path`, as [`parent`] does.
    fn parent(self, path: &str) -> Result<Option<(File, &str)>> {
        match self {
            Self::Root(root) => parent(root.as_file(), path),
            Self::Etc(etc) => match path.strip_prefix("etc/") {
                Some(inner) => parent(etc.as_file(), inner),
                None => Ok(Some((etc.as_file().try_clone()?, "."))),
            },
        }
    }
}

pub(super) struct Builder<'a> {
    /// The update's `/etc`, which a boot trial holds.
    pub(super) trial: Source<'a>,
    /// The local `/etc`, which the running system holds.
    pub(super) running: Source<'a>,
    /// Whether the merged tree replaces the trial's, and so takes over its
    /// hard links to files outside `/etc`.
    pub(super) replaces_trial: bool,
    pub(super) scratch: &'a Root,
    pub(super) ours: &'a Scan,
    pub(super) theirs: &'a Manifest,
    /// Merged paths written for each source inode, to recreate hard links.
    pub(super) links: BTreeMap<(bool, u64), String>,
    pub(super) dir_owner: (u32, u32),
    pub(super) stash_prefix: String,
    pub(super) report: &'a mut EtcMergeReport,
    pub(super) conflicts: Vec<Conflict>,
}

/// A path that keeps the update's version.
pub(super) struct Conflict {
    pub(super) path: String,
    pub(super) reason: Reason,
    /// The saved local version, relative to the trial, if there was one.
    pub(super) saved: Option<String>,
}

impl Builder<'_> {
    /// Copy the trial's `/etc` into the scratch directory. File contents are
    /// cloned where the filesystem supports it.
    pub(super) fn clone_theirs(&mut self, theirs: &Scan) -> Result<()> {
        ensure!(
            theirs.manifest.opaque.is_empty(),
            "the update's /etc contains a mount point or nested subvolume at {}",
            theirs.manifest.opaque.first().map_or("", String::as_str)
        );
        let mut inside = BTreeMap::<u64, u64>::new();
        for (ino, _) in theirs.inodes.values() {
            *inside.entry(*ino).or_default() += 1;
        }
        for path in theirs.manifest.entries.keys() {
            let (source, name) = self
                .trial
                .parent(path)?
                .with_context(|| format!("{path} disappeared from the update"))?;
            let (target, leaf) = parent(self.scratch.as_file(), path)?
                .with_context(|| format!("missing merged directory for {path}"))?;
            let inode = theirs.inodes.get(path).copied();
            if let Some((ino, links)) = inode
                && self.replaces_trial
                && links > inside[&ino]
            {
                // A hard link to a file outside /etc must stay one. The
                // replaced /etc keeps its extra link until it is removed.
                linkat(&source, name, &target, leaf, AtFlags::empty())
                    .with_context(|| format!("linking the update's {path}"))?;
                continue;
            }
            self.copy(
                &source,
                name,
                &target,
                path,
                inode.map(|(ino, links)| (false, ino, links)),
            )
            .with_context(|| format!("copying the update's {path}"))?;
        }
        Ok(())
    }

    pub(super) fn apply(
        &mut self,
        actions: &BTreeMap<String, Action>,
        policy: &Policy<'_>,
        revision: u64,
    ) -> Result<Vec<String>> {
        let mut config_updates = Vec::new();
        let mut conflicts = BTreeMap::new();
        // Removals, and directories that the running system replaced, go
        // deepest first, so that emptied directories can go too.
        for (path, action) in actions.iter().rev() {
            let ours = self.ours.manifest.entries.get(path);
            let replaced_dir = ours.is_some_and(|entry| !entry.is_dir())
                && self.theirs.entries.get(path).is_some_and(Entry::is_dir);
            if *action == Action::Take
                && (ours.is_none() || replaced_dir)
                && !self.remove_merged(path)?
            {
                conflicts.insert(path.clone(), Reason::NotEmpty);
            }
        }
        for (path, action) in actions {
            if let Some(reason) = conflicts.get(path) {
                self.conflict(path, *reason)?;
                continue;
            }
            match action {
                Action::Take => match self.ours.manifest.entries.get(path) {
                    None => {
                        if !self.remove_merged(path)? {
                            self.conflict(path, Reason::NotEmpty)?;
                            continue;
                        }
                        self.report.applied.push(path.clone());
                    }
                    Some(_) => {
                        if self.take_ours(path)? {
                            self.report.applied.push(path.clone());
                        } else {
                            self.conflict(path, Reason::ParentRemoved)?;
                        }
                    }
                },
                Action::ConfigUpdate => {
                    let node = &policy.paths[path.as_str()].node;
                    if !self.take_ours(path)? {
                        self.conflict(path, Reason::ParentRemoved)?;
                        continue;
                    }
                    self.vendor_copy(path, node, revision)?;
                    self.report.config_updates.push(path.clone());
                    config_updates.push(path.clone());
                }
                Action::Records {
                    content,
                    running_metadata,
                } => {
                    self.write_records(path, content, *running_metadata)?;
                    self.report.merged.push(path.clone());
                }
                Action::Conflict(reason) => self.conflict(path, *reason)?,
                Action::Keep(reason) => self.conflicts.push(Conflict {
                    path: path.clone(),
                    reason: *reason,
                    saved: None,
                }),
            }
        }
        Ok(config_updates)
    }

    /// Remove a path from the merged tree. Returns false for a nonempty directory.
    fn remove_merged(&self, path: &str) -> Result<bool> {
        let Some((directory, leaf)) = parent(self.scratch.as_file(), path)? else {
            return Ok(true);
        };
        match statat(&directory, leaf, AtFlags::SYMLINK_NOFOLLOW) {
            Err(Errno::NOENT) => Ok(true),
            Err(error) => Err(error).with_context(|| format!("inspecting merged {path}")),
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::Directory => {
                match unlinkat(&directory, leaf, AtFlags::REMOVEDIR) {
                    Ok(()) => Ok(true),
                    Err(Errno::NOTEMPTY | Errno::EXIST) => Ok(false),
                    Err(error) => Err(error).with_context(|| format!("removing merged {path}")),
                }
            }
            Ok(_) => {
                unlinkat(&directory, leaf, AtFlags::empty())
                    .with_context(|| format!("removing merged {path}"))?;
                Ok(true)
            }
        }
    }

    /// Put the running version of `path` into the merged tree. Returns false
    /// when its directory is missing there or a nonempty directory is in the way.
    fn take_ours(&mut self, path: &str) -> Result<bool> {
        let entry = &self.ours.manifest.entries[path];
        let Some((target, leaf)) = parent(self.scratch.as_file(), path)? else {
            return Ok(false);
        };
        if !target.metadata()?.is_dir() {
            return Ok(false);
        }
        if let Ok(stat) = statat(&target, leaf, AtFlags::SYMLINK_NOFOLLOW) {
            if entry.is_dir() && FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
                let (source, name) = self
                    .running
                    .parent(path)?
                    .with_context(|| format!("{path} disappeared from the local /etc"))?;
                let directory = open_dir(&target, leaf)?;
                let info = statat(&source, name, AtFlags::SYMLINK_NOFOLLOW)?;
                set_metadata(&directory, &info)?;
                copy_xattrs(&source, name, &target, leaf, path)?;
                return Ok(true);
            }
            if !self.remove_merged(path)? {
                return Ok(false);
            }
        }
        let (source, name) = self
            .running
            .parent(path)?
            .with_context(|| format!("{path} disappeared from the local /etc"))?;
        let inode = self
            .ours
            .inodes
            .get(path)
            .map(|(ino, links)| (true, *ino, *links));
        self.copy(&source, name, &target, path, inode)
            .with_context(|| format!("copying the local {path}"))?;
        Ok(true)
    }

    /// Copy one entry. A regular file with other links in the same tree is
    /// linked to the copy already made.
    fn copy(
        &mut self,
        source: &File,
        name: &str,
        target: &File,
        path: &str,
        inode: Option<(bool, u64, u64)>,
    ) -> Result<()> {
        let leaf = leaf(path);
        if let Some((side, ino, links)) = inode
            && links > 1
        {
            if let Some(first) = self.links.get(&(side, ino)) {
                linkat(
                    self.scratch.as_file(),
                    first.as_str(),
                    target,
                    leaf,
                    AtFlags::empty(),
                )
                .with_context(|| format!("linking {path} to {first}"))?;
                return Ok(());
            }
            self.links.insert((side, ino), path.to_owned());
        }
        copy_entry(source, name, target, leaf, path)
    }

    fn conflict(&mut self, path: &str, reason: Reason) -> Result<()> {
        let mut saved = None;
        if let Some(entry) = self.ours.manifest.entries.get(path)
            && !entry.is_dir()
        {
            let stash = format!("stash/{}", path);
            let (directory, leaf) = stash.rsplit_once('/').expect("stash path has a parent");
            let target = ensure_dirs(self.scratch, directory, self.dir_owner, 0o700)?;
            let (source, name) = self
                .running
                .parent(path)?
                .with_context(|| format!("{path} disappeared from the local /etc"))?;
            remove_entry_tree(&target, leaf)?;
            copy_entry(&source, name, &target, leaf, path)
                .with_context(|| format!("saving the local {path}"))?;
            saved = Some(format!("{}/{path}", self.stash_prefix));
        }
        self.conflicts.push(Conflict {
            path: path.to_owned(),
            reason,
            saved,
        });
        Ok(())
    }

    /// Clone the trial's version of a preserved file as its pending vendor copy.
    fn vendor_copy(&self, path: &str, node: &Node, revision: u64) -> Result<()> {
        let Source::Root(trial) = self.trial else {
            bail!("only a boot trial keeps vendor copies");
        };
        let copy = format!("{}{path}", config_update_prefix(revision));
        let (directory, leaf) = copy.rsplit_once('/').expect("vendor copy has a parent");
        if trial.inspect(&copy).ok().flatten().as_ref() == Some(node) {
            return Ok(());
        }
        let target = ensure_dirs(trial, directory, self.dir_owner, 0o755)?;
        remove_entry_tree(&target, leaf)?;
        let (source, name) = parent(trial.as_file(), path)?
            .with_context(|| format!("{path} disappeared from the trial"))?;
        copy_entry(&source, name, &target, leaf, path)?;
        ensure!(
            trial.inspect(&copy)?.as_ref() == Some(node),
            "the trial's {path} differs from its manifest"
        );
        Ok(())
    }

    /// Replace a merged file with merged account records, keeping the
    /// metadata the merge selected.
    fn write_records(&self, path: &str, content: &[u8], running_metadata: bool) -> Result<()> {
        let picked = if running_metadata {
            self.ours.manifest.entries.get(path)
        } else {
            self.theirs.entries.get(path)
        };
        let Some(picked @ Entry::File { mode, uid, gid, .. }) = picked else {
            bail!("expected regular files at {path}");
        };
        let (target, leaf) = parent(self.scratch.as_file(), path)?
            .with_context(|| format!("missing merged directory for {path}"))?;
        unlinkat(&target, leaf, AtFlags::empty())
            .with_context(|| format!("replacing merged {path}"))?;
        let file = File::from(openat(
            &target,
            leaf,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )?);
        (&file).write_all(content)?;
        fchown(&file, Some(Uid::from_raw(*uid)), Some(Gid::from_raw(*gid)))?;
        fchmod(&file, Mode::from_raw_mode(*mode))?;
        // The attributes, such as a security label, come from the same side
        // as the rest of the metadata.
        let side = if running_metadata {
            self.running
        } else {
            self.trial
        };
        let (source, name) = side
            .parent(path)?
            .with_context(|| format!("{path} disappeared during the merge"))?;
        if !picked.xattrs().is_empty() {
            copy_xattrs(&source, name, &target, leaf, path)?;
        }
        file.sync_all()?;
        Ok(())
    }
}

/// Read an `/etc`. A root without one reads as empty.
pub(super) fn scan(source: Source<'_>, records: bool) -> Result<Scan> {
    let mut scan = Scan {
        manifest: Manifest {
            format: FORMAT,
            ..Manifest::default()
        },
        inodes: BTreeMap::new(),
    };
    let Some(top) = source.open()? else {
        return Ok(scan);
    };
    let info = fstat(&top)?;
    let btrfs = fstatfs(&top)?.f_type == libc::BTRFS_SUPER_MAGIC;
    let xattrs = xattr_digests(&Root::fd_path(&top))?;
    scan.manifest.entries.insert(
        ETC.into(),
        Entry::Dir {
            mode: info.st_mode & 0o7777,
            uid: info.st_uid,
            gid: info.st_gid,
            xattrs,
        },
    );
    visit(&top, ETC, info.st_dev, btrfs, records, &mut scan)?;
    Ok(scan)
}

pub(super) fn visit(
    directory: &File,
    prefix: &str,
    device: u64,
    btrfs: bool,
    records: bool,
    scan: &mut Scan,
) -> Result<()> {
    let mut names = Vec::new();
    for entry in fs::read_dir(Root::fd_path(directory))? {
        let name = entry?.file_name();
        let name = name
            .to_str()
            .with_context(|| format!("non-UTF-8 file name in {prefix}: {name:?}"))?
            .to_owned();
        names.push(name);
    }
    names.sort();
    for name in names {
        let path = format!("{prefix}/{name}");
        let info = statat(directory, name.as_str(), AtFlags::SYMLINK_NOFOLLOW)
            .with_context(|| format!("inspecting {path}"))?;
        let entry_path = Root::fd_path(directory).join(&name);
        let (mode, uid, gid) = (info.st_mode & 0o7777, info.st_uid, info.st_gid);
        let entry = match FileType::from_raw_mode(info.st_mode) {
            FileType::Directory => {
                if info.st_dev != device || (btrfs && matches!(info.st_ino, 2 | 256)) {
                    scan.manifest.opaque.insert(path);
                    continue;
                }
                let child = open_dir(directory, &name)?;
                let xattrs = xattr_digests(&entry_path)?;
                scan.manifest.entries.insert(
                    path.clone(),
                    Entry::Dir {
                        mode,
                        uid,
                        gid,
                        xattrs,
                    },
                );
                visit(&child, &path, device, btrfs, records, scan)?;
                continue;
            }
            FileType::RegularFile => {
                let mut file = File::from(
                    openat(
                        directory,
                        name.as_str(),
                        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                        Mode::empty(),
                    )
                    .with_context(|| format!("opening {path}"))?,
                );
                let opened = fstat(&file)?;
                ensure!(
                    (opened.st_dev, opened.st_ino) == (info.st_dev, info.st_ino),
                    "{path} changed while reading /etc"
                );
                let (size, sha256) = if records && RECORDS.contains(&path.as_str()) {
                    // Only account databases are kept, for the record merge.
                    let mut bytes = Vec::new();
                    (&mut file)
                        .take(RECORDS_LIMIT + 1)
                        .read_to_end(&mut bytes)
                        .with_context(|| format!("reading {path}"))?;
                    if bytes.len() as u64 <= RECORDS_LIMIT {
                        let sha256 = digest(&bytes);
                        let size = bytes.len() as u64;
                        scan.manifest
                            .records
                            .insert(path.clone(), STANDARD.encode(&bytes));
                        (size, sha256)
                    } else {
                        // A database above the limit is not kept, so it
                        // merges as a whole file, like one that does not
                        // parse as records.
                        let mut hasher = Sha256::new();
                        hasher.update(&bytes);
                        let rest = std::io::copy(&mut file, &mut hasher)
                            .with_context(|| format!("reading {path}"))?;
                        (bytes.len() as u64 + rest, hex::encode(hasher.finalize()))
                    }
                } else {
                    let mut hasher = Sha256::new();
                    let size = std::io::copy(&mut file, &mut hasher)
                        .with_context(|| format!("reading {path}"))?;
                    (size, hex::encode(hasher.finalize()))
                };
                scan.inodes
                    .insert(path.clone(), (opened.st_ino, opened.st_nlink as u64));
                Entry::File {
                    mode,
                    uid,
                    gid,
                    size,
                    sha256,
                    xattrs: xattr_digests(&entry_path)?,
                }
            }
            FileType::Symlink => {
                let target = readlinkat(directory, name.as_str(), Vec::new())?;
                Entry::Symlink {
                    target: target
                        .into_string()
                        .with_context(|| format!("non-UTF-8 symlink target at {path}"))?,
                    uid,
                    gid,
                    xattrs: xattr_digests(&entry_path)?,
                }
            }
            _ => Entry::Special {
                mode: info.st_mode,
                uid,
                gid,
                rdev: info.st_rdev as u64,
                xattrs: xattr_digests(&entry_path)?,
            },
        };
        scan.manifest.entries.insert(path, entry);
    }
    Ok(())
}

/// Extended attribute names and values of an entry, without following a symlink.
fn xattrs(path: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    let size = match llistxattr_query(path) {
        Ok(size) => size,
        Err(Errno::NOTSUP) => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("listing attributes of {path:?}")),
    };
    if size == 0 {
        return Ok(Vec::new());
    }
    let mut names = vec![0u8; size];
    let size = llistxattr(path, &mut names[..])?;
    let mut attributes = Vec::new();
    for name in names[..size]
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
    {
        let name = std::str::from_utf8(name)
            .context("non-UTF-8 extended attribute name")?
            .to_owned();
        let length = match lgetxattr_query(path, name.as_str()) {
            Ok(length) => length,
            Err(Errno::NODATA) => continue,
            Err(error) => return Err(error).with_context(|| format!("reading {name}")),
        };
        let mut value = vec![0u8; length];
        let length = lgetxattr(path, name.as_str(), &mut value[..])?;
        value.truncate(length);
        attributes.push((name, value));
    }
    attributes.sort();
    Ok(attributes)
}

fn xattr_digests(path: &Path) -> Result<BTreeMap<String, String>> {
    Ok(xattrs(path)?
        .into_iter()
        .map(|(name, value)| (name, digest(&value)))
        .collect())
}

/// Give `target/leaf` the extended attributes of `source/name`.
///
/// An attribute the kernel or security module refuses is reported and
/// skipped, never set to a different value.
fn copy_xattrs(source: &File, name: &str, target: &File, leaf: &str, path: &str) -> Result<()> {
    let from = Root::fd_path(source).join(name);
    let to = Root::fd_path(target).join(leaf);
    let wanted = xattrs(&from)?;
    for (attribute, _) in xattrs(&to)? {
        if !wanted.iter().any(|(name, _)| *name == attribute) {
            match lremovexattr(&to, attribute.as_str()) {
                Ok(()) | Err(Errno::NODATA) => {}
                Err(Errno::NOTSUP | Errno::PERM | Errno::ACCESS) => {
                    eprintln!("Warning: could not remove the {attribute} attribute of /{path}");
                }
                Err(error) => {
                    return Err(error).with_context(|| format!("removing {attribute} of {path}"));
                }
            }
        }
    }
    for (attribute, value) in wanted {
        match lsetxattr(&to, attribute.as_str(), &value, XattrFlags::empty()) {
            Ok(()) => {}
            Err(Errno::NOTSUP | Errno::PERM | Errno::ACCESS) => {
                eprintln!("Warning: could not copy the {attribute} attribute of /{path}");
            }
            Err(error) => {
                return Err(error).with_context(|| format!("copying {attribute} of {path}"));
            }
        }
    }
    Ok(())
}

/// Copy one entry with its owner, mode, attributes and timestamps. `path`
/// names it in warnings.
pub(crate) fn copy_entry(
    source: &File,
    name: &str,
    target: &File,
    leaf: &str,
    path: &str,
) -> Result<()> {
    let info = statat(source, name, AtFlags::SYMLINK_NOFOLLOW)?;
    match FileType::from_raw_mode(info.st_mode) {
        FileType::Directory => {
            mkdirat(target, leaf, Mode::from_raw_mode(0o700))?;
            let directory = open_dir(target, leaf)?;
            set_metadata(&directory, &info)?;
            copy_xattrs(source, name, target, leaf, path)?;
            set_times(&directory, &info)?;
        }
        FileType::RegularFile => {
            let from = File::from(openat(
                source,
                name,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )?);
            let to = File::from(openat(
                target,
                leaf,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o600),
            )?);
            if ioctl_ficlone(&to, &from).is_err() {
                io::copy(&mut &from, &mut &to)?;
            }
            set_metadata(&to, &info)?;
            copy_xattrs(source, name, target, leaf, path)?;
            set_times(&to, &info)?;
        }
        FileType::Symlink => {
            let link = readlinkat(source, name, Vec::new())?;
            symlinkat(link.as_c_str(), target, leaf)?;
            chownat(
                target,
                leaf,
                Some(Uid::from_raw(info.st_uid)),
                Some(Gid::from_raw(info.st_gid)),
                AtFlags::SYMLINK_NOFOLLOW,
            )?;
            copy_xattrs(source, name, target, leaf, path)?;
            utimensat(target, leaf, &timestamps(&info), AtFlags::SYMLINK_NOFOLLOW)?;
        }
        kind => {
            mknodat(
                target,
                leaf,
                kind,
                Mode::from_raw_mode(0o600),
                info.st_rdev as _,
            )?;
            chownat(
                target,
                leaf,
                Some(Uid::from_raw(info.st_uid)),
                Some(Gid::from_raw(info.st_gid)),
                AtFlags::SYMLINK_NOFOLLOW,
            )?;
            chmodat(
                target,
                leaf,
                Mode::from_raw_mode(info.st_mode & 0o7777),
                AtFlags::empty(),
            )?;
            copy_xattrs(source, name, target, leaf, path)?;
            utimensat(target, leaf, &timestamps(&info), AtFlags::SYMLINK_NOFOLLOW)?;
        }
    }
    Ok(())
}

/// Set the owner, then the mode, which a change of owner can clear.
fn set_metadata(file: &File, info: &Stat) -> Result<()> {
    fchown(
        file,
        Some(Uid::from_raw(info.st_uid)),
        Some(Gid::from_raw(info.st_gid)),
    )?;
    fchmod(file, Mode::from_raw_mode(info.st_mode & 0o7777))?;
    Ok(())
}

fn timestamps(info: &Stat) -> Timestamps {
    let time = |sec: i64, nsec: i64| Timespec {
        tv_sec: sec,
        tv_nsec: nsec as _,
    };
    Timestamps {
        last_access: time(info.st_atime, info.st_atime_nsec as i64),
        last_modification: time(info.st_mtime, info.st_mtime_nsec as i64),
    }
}

fn set_times(file: &File, info: &Stat) -> Result<()> {
    futimens(file, &timestamps(info))?;
    Ok(())
}

fn leaf(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, leaf)| leaf)
}

pub(super) fn open_dir(directory: &File, name: &str) -> Result<File> {
    Ok(File::from(openat(
        directory,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?))
}

/// Open the directory holding `path` beneath `root`, or `None` if it is
/// missing or not a directory.
fn parent<'a>(root: &File, path: &'a str) -> Result<Option<(File, &'a str)>> {
    let Some((directory, leaf)) = path.rsplit_once('/') else {
        return Ok(Some((root.try_clone()?, path)));
    };
    match openat2(
        root,
        directory,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    ) {
        Ok(file) => Ok(Some((File::from(file), leaf))),
        Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => Ok(None),
        Err(error) => Err(error).with_context(|| format!("opening {directory}")),
    }
}

/// Create the directories of `path` beneath `root` that are missing, and
/// return the last one.
pub(super) fn ensure_dirs(root: &Root, path: &str, owner: (u32, u32), mode: u32) -> Result<File> {
    let mut current = root.as_file().try_clone()?;
    for component in path.split('/') {
        match mkdirat(&current, component, Mode::from_raw_mode(0o700)) {
            Ok(()) => {
                let created = open_dir(&current, component)?;
                fchown(
                    &created,
                    Some(Uid::from_raw(owner.0)),
                    Some(Gid::from_raw(owner.1)),
                )?;
                fchmod(&created, Mode::from_raw_mode(mode))?;
                current.sync_all()?;
                current = created;
            }
            Err(Errno::EXIST) => current = open_dir(&current, component)?,
            Err(error) => return Err(error).with_context(|| format!("creating {path}")),
        }
    }
    Ok(current)
}

pub(super) fn remove_entry_tree(directory: &File, name: &str) -> Result<()> {
    match statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => Ok(()),
        Err(error) => Err(error.into()),
        Ok(info) if FileType::from_raw_mode(info.st_mode) == FileType::Directory => {
            fs::remove_dir_all(Root::fd_path(directory).join(name))?;
            Ok(())
        }
        Ok(_) => Ok(unlinkat(directory, name, AtFlags::empty())?),
    }
}

pub(super) fn remove_tree(state: &Root, name: &str) -> Result<()> {
    remove_entry_tree(state.as_file(), name)
        .with_context(|| format!("removing the /etc merge scratch directory {name}"))?;
    state.as_file().sync_all()?;
    Ok(())
}
