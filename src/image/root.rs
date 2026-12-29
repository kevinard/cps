use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{Read, Seek, Write},
    os::{
        fd::AsRawFd,
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result, ensure};
use rustix::{
    fs::{
        AtFlags, CWD, FileType, Mode, OFlags, RenameFlags, ResolveFlags, Stat, XattrFlags, chownat,
        fchmod, fchown, fgetxattr, flistxattr, fremovexattr, fsetxattr, fstat, ioctl_ficlone,
        linkat, listxattr, mkdirat, open, openat2, readlinkat, renameat, renameat_with, statat,
        symlinkat, unlinkat,
    },
    io::Errno,
    mount::{OpenTreeFlags, open_tree},
    process::{Gid, Uid, geteuid},
};

use super::{Managed, STATE_DIRECTORY, accounts::Accounts};
use crate::{
    boot::usr_index,
    file_caps::{ATTRIBUTE, FileCapabilities},
    model::{Node, copy_payload, digest_reader, validate_path},
    selinux::{self, Kind, Labels},
};

pub(crate) struct Root {
    file: File,
    /// The account database of the image root that this directory belongs to.
    accounts: Arc<Accounts>,
    /// The SELinux labels of that image root.
    labeler: Arc<Labeler>,
}

/// The SELinux labels of an image root, read from its policy when first
/// needed. Only root may write labels, so others never label.
struct Labeler {
    base: File,
    loaded: Mutex<Option<Option<Arc<Labels>>>>,
}

/// Cache of open parent directory descriptors for batched writes against a
/// [`Root`]. Invalidate whenever a directory is removed or transitions type.
#[derive(Default)]
pub(crate) struct DirCache {
    dirs: HashMap<String, File>,
}

const DIR_CACHE_LIMIT: usize = 256;

impl DirCache {
    pub(crate) fn clear(&mut self) {
        self.dirs.clear();
    }
}

pub(crate) enum ReplacementSource<'a> {
    Staged(File),
    /// The staging entry with this name, already built and durable.
    Built(String),
    LocalConfig {
        path: &'a str,
        before: &'a Node,
    },
}

/// Stat fields that change whenever a regular file's contents, metadata, or
/// extended attributes change.
///
/// Linux sets the inode change time (ctime) to the current time on every
/// data write, truncation, chmod, chown, link count change, rename, and
/// xattr change, including file capabilities, and userspace cannot set it.
/// A file whose fingerprint still matches one taken while CPS hashed it
/// therefore still has the hashed contents and metadata.
///
/// The device number is deliberately absent. A Btrfs snapshot has a new
/// st_dev but keeps every inode number and ctime, and its contents are the
/// source subvolume's at snapshot time, so fingerprints copied with the
/// image state into a staged snapshot stay valid. Any later change inside
/// the snapshot sets a new ctime there. A file copy, such as a root written
/// into an offline disk image, gets new inodes and new ctimes, so its
/// fingerprints never match and CPS hashes those files again.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Fingerprint {
    pub(crate) ino: u64,
    pub(crate) size: u64,
    pub(crate) mtime_ns: i64,
    pub(crate) ctime_ns: i64,
    /// The raw st_mode, including the file type.
    pub(crate) mode: u32,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
}

/// Who may own the paths that control an image: its root directory, the
/// directories above its state, the state itself, its lock and database.
///
/// CPS reads an image's publishers, trust roots and pending transaction as
/// the configuration of whoever runs it, so it trusts only an image that the
/// same user owns and no other user can change. Root therefore never reads
/// state that an unprivileged user could have written; it takes such an
/// image over explicitly with `cps image adopt`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StateOwner {
    /// The user running CPS.
    Caller,
    /// Root adopting an image that one unprivileged user created. An
    /// interrupted adoption leaves some paths owned by root already.
    Adopting,
}

impl StateOwner {
    pub(crate) fn checker(self) -> OwnerCheck {
        OwnerCheck {
            owner: self,
            caller: geteuid().as_raw(),
            creator: None,
        }
    }
}

/// Checks the owner and mode of each control path of one image.
pub(crate) struct OwnerCheck {
    owner: StateOwner,
    caller: u32,
    creator: Option<u32>,
}

impl OwnerCheck {
    /// The one user other than root who owns the checked paths, if any,
    /// while root adopts an image.
    pub(crate) fn creator(&self) -> Option<u32> {
        self.creator
    }

    pub(crate) fn check(&mut self, what: &str, metadata: &fs::Metadata) -> Result<()> {
        let uid = metadata.uid();
        match self.owner {
            StateOwner::Caller if uid != self.caller && self.caller == 0 => anyhow::bail!(
                "{what} belongs to UID {uid}, not root. Root uses only images that root owns; \
                 hand this one to root with `cps image adopt`"
            ),
            StateOwner::Caller => ensure!(
                uid == self.caller,
                "{what} belongs to UID {uid}; CPS uses only images that the user running it \
                 (UID {}) owns",
                self.caller
            ),
            StateOwner::Adopting => {
                if uid != 0 {
                    let creator = *self.creator.get_or_insert(uid);
                    ensure!(
                        uid == creator,
                        "{what} belongs to UID {uid}, but the image belongs to UID {creator}"
                    );
                }
            }
        }
        ensure!(
            metadata.mode() & 0o022 == 0,
            "{what} is writable by its group or by other users"
        );
        Ok(())
    }
}

// A fingerprint is only recorded once its ctime is older than this margin
// at hashing time. Filesystems take ctime from a coarse clock, so a change
// in the same clock tick as a recent write could otherwise keep the old
// ctime. With the margin, any later change gets a strictly newer ctime.
// Two seconds also covers filesystems with one-second timestamps.
const SETTLED_NS: i64 = 2_000_000_000;

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_SETTLED_NS: std::cell::Cell<i64> = const { std::cell::Cell::new(SETTLED_NS) };
}

fn settled_ns() -> i64 {
    #[cfg(test)]
    return TEST_SETTLED_NS.with(std::cell::Cell::get);
    #[cfg(not(test))]
    SETTLED_NS
}

/// How long after a change a fingerprint becomes safe to record.
#[allow(clippy::cast_sign_loss)]
pub(crate) fn settle() -> std::time::Duration {
    std::time::Duration::from_nanos(settled_ns() as u64 + 1)
}

fn now_ns() -> i64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(now.as_nanos()).unwrap_or(i64::MAX)
}

impl Fingerprint {
    #[allow(clippy::unnecessary_cast)]
    pub(crate) fn of(info: &Stat) -> Self {
        let ns = |seconds: i64, nanoseconds: i64| {
            seconds
                .saturating_mul(1_000_000_000)
                .saturating_add(nanoseconds)
        };
        Self {
            ino: info.st_ino as u64,
            size: info.st_size as u64,
            mtime_ns: ns(info.st_mtime as i64, info.st_mtime_nsec as i64),
            ctime_ns: ns(info.st_ctime as i64, info.st_ctime_nsec as i64),
            mode: info.st_mode as u32,
            uid: info.st_uid,
            gid: info.st_gid,
        }
    }

    fn settled(&self, now: i64) -> bool {
        self.ctime_ns < now.saturating_sub(settled_ns())
    }
}

/// A regular file's hashed node and the fingerprint the file had while CPS
/// hashed it. A matching fingerprint stands in for the hash.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Observation {
    pub(crate) fingerprint: Fingerprint,
    pub(crate) sha256: String,
    pub(crate) capabilities: Option<FileCapabilities>,
}

impl Observation {
    pub(crate) fn node(&self, accounts: &Accounts) -> Result<Node> {
        let fingerprint = &self.fingerprint;
        let (owner, group) = accounts.names(fingerprint.uid, fingerprint.gid)?;
        Ok(Node::File {
            sha256: self.sha256.clone(),
            size: fingerprint.size,
            mode: fingerprint.mode & 0o7777,
            owner,
            group,
            capabilities: self.capabilities,
        })
    }
}

/// The result of inspecting a path with an optional known observation.
pub(crate) struct Inspected {
    pub(crate) node: Option<Node>,
    /// A new settled observation of a regular file that CPS just hashed.
    pub(crate) observed: Option<Observation>,
    /// Whether the known observation's fingerprint matched.
    pub(crate) trusted: bool,
}

/// The staging entry that holds the object a write replaced or removed.
pub(crate) const RETIRED: &str = "retired";

/// The staging entry where a write builds its new object. Once exchanged
/// into place, it briefly holds the replaced object before [`RETIRED`] does.
pub(crate) const WRITING: &str = "write";

/// What a concurrent writer to a path changes: which object it is, its
/// type and permissions, its size, and its modification time. Renames and
/// links change only the ctime, which this leaves out.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Identity {
    dev: u64,
    ino: u64,
    mode: u32,
    size: i64,
    mtime: (i64, i64),
}

impl Identity {
    fn of(info: &Stat) -> Self {
        Self {
            dev: info.st_dev,
            ino: info.st_ino,
            mode: info.st_mode,
            size: info.st_size,
            mtime: (info.st_mtime, info.st_mtime_nsec as i64),
        }
    }
}

/// Another writer changed a path after CPS inspected it.
#[derive(Debug)]
pub(crate) struct PathChanged(pub(crate) String);

impl std::fmt::Display for PathChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} changed while the transaction was writing it; the newer version stays in place \
             and the pending transaction is retained",
            self.0
        )
    }
}

impl std::error::Error for PathChanged {}

/// Directories whose entries changed and still need an fsync.
///
/// Each new inode is durable before its rename. The rename
/// itself is atomic, and the pending journal record already exists, so a
/// crash before the directory fsync leaves each path either before or after
/// its write, and resume compares every path against both. Directory syncs
/// can therefore be batched per directory, as long as they complete before
/// the journal records progress past the writes.
#[derive(Default)]
pub(crate) struct DirSyncs {
    directories: BTreeSet<String>,
    staging: bool,
}

impl DirSyncs {
    /// Record that the parent directory of `path` changed.
    pub(crate) fn parent_of(&mut self, path: &str) {
        let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
        self.directories.insert(parent.to_owned());
    }

    /// Record that the staging directory changed.
    pub(crate) fn mark_staging(&mut self) {
        self.staging = true;
    }

    /// How many directories need an fsync.
    pub(crate) fn len(&self) -> usize {
        self.directories.len() + usize::from(self.staging)
    }

    /// Forget every change, after a sync of the whole filesystem.
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }
}

impl Root {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let fd = open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .with_context(|| format!("opening root {}", path.display()))?;
        let root = Self::from_file(fd.into())?;
        if root.has_mounted_usr()? && usr_index::is_running(&root)? {
            return root.beneath_mounts();
        }
        Ok(root)
    }

    /// Whether another filesystem is mounted on the root's `/usr`.
    fn has_mounted_usr(&self) -> Result<bool> {
        match statat(&self.file, "usr", AtFlags::SYMLINK_NOFOLLOW) {
            Ok(usr) => Ok(usr.st_dev != self.file.metadata()?.dev()),
            Err(Errno::NOENT) => Ok(false),
            Err(error) => Err(error).context("inspecting /usr"),
        }
    }

    /// The same directory without what is mounted below it.
    fn beneath_mounts(&self) -> Result<Self> {
        let flags = OpenTreeFlags::OPEN_TREE_CLONE
            | OpenTreeFlags::OPEN_TREE_CLOEXEC
            | OpenTreeFlags::AT_EMPTY_PATH;
        let tree = open_tree(&self.file, "", flags).context("looking beneath the mount on /usr")?;
        // The clone is an O_PATH descriptor. This one keeps it alive.
        let file = openat2(
            &tree,
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::empty(),
        )?;
        Self::from_file(file.into())
    }

    pub(crate) fn fd_path(file: &File) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
    }

    /// Whether an entry has extended attributes beyond its SELinux label and,
    /// if `allow_capability`, its file capabilities.
    pub(crate) fn has_xattrs(entry: &File, allow_capability: bool) -> Result<bool> {
        // Room for the expected names; a longer list holds others.
        let mut names = [0u8; 64];
        let len = match listxattr(Self::fd_path(entry), &mut names[..]) {
            Ok(len) => len,
            Err(Errno::NOTSUP) => return Ok(false),
            Err(Errno::RANGE) => return Ok(true),
            Err(error) => return Err(error.into()),
        };
        Ok(names[..len]
            .split(|byte| *byte == 0)
            .filter(|name| !name.is_empty())
            .any(|name| {
                name != selinux::ATTRIBUTE.as_bytes()
                    && !(allow_capability && name == ATTRIBUTE.as_bytes())
            }))
    }

    /// The labels of the image's SELinux policy, if it has one and this
    /// process may write them.
    fn labels(&self) -> Result<Option<Arc<Labels>>> {
        if !selinux::can_label() {
            return Ok(None);
        }
        let mut guard = self.labeler.loaded.lock().unwrap();
        if let Some(loaded) = &*guard {
            return Ok(loaded.clone());
        }
        let image = Self {
            file: self.labeler.base.try_clone()?,
            accounts: Arc::clone(&self.accounts),
            labeler: Arc::clone(&self.labeler),
        };
        let labels = Labels::load(&image)
            .context("reading the image's SELinux file contexts")?
            .map(Arc::new);
        *guard = Some(labels.clone());
        Ok(labels)
    }

    /// Label the entry `name` in `directory`, which will be the image path
    /// `path`, as the image's SELinux policy says.
    fn label(&self, directory: &File, name: &str, path: &str, kind: Kind) -> Result<()> {
        // Linux refuses the `user.` attribute that tests label with on
        // symlinks; `security.selinux` has no such limit.
        if cfg!(test) && kind == Kind::Symlink {
            return Ok(());
        }
        if let Some(labels) = self.labels()?
            && let Some(context) = labels.lookup(path, kind)
        {
            selinux::set(directory, name, context)?;
        }
        Ok(())
    }

    /// Read the image's SELinux policy again, after a transaction changed
    /// it, and label every managed path as the new policy says.
    pub(crate) fn relabel(&self, paths: &BTreeMap<String, Managed>) -> Result<()> {
        *self.labeler.loaded.lock().unwrap() = None;
        if self.labels()?.is_none() {
            return Ok(());
        }
        for (path, managed) in paths {
            let kind = match managed.node {
                Node::File { .. } => Kind::File,
                Node::Dir { .. } => Kind::Dir,
                Node::Symlink { .. } => Kind::Symlink,
                // A hard link shares its target's label.
                Node::Hardlink { .. } | Node::Special => continue,
            };
            let (parent, leaf) = match self.parent(path) {
                Ok(parent) => parent,
                Err(Errno::NOENT) => continue,
                Err(error) => return Err(error).with_context(|| format!("opening {path}")),
            };
            match self.label(&parent, leaf, path, kind) {
                Err(error)
                    if error
                        .chain()
                        .any(|cause| cause.downcast_ref::<Errno>() == Some(&Errno::NOENT)) => {}
                result => result?,
            }
        }
        Ok(())
    }

    pub(crate) fn offline_path(&self) -> Result<PathBuf> {
        let image = self.file.metadata()?;
        let host = fs::metadata("/")?;
        ensure!(
            (image.dev(), image.ino()) != (host.dev(), host.ino()),
            "operation requires an inactive image root"
        );
        let path = fs::read_link(Self::fd_path(&self.file))?;
        let current = fs::metadata(&path)?;
        ensure!(
            path.is_absolute() && (current.dev(), current.ino()) == (image.dev(), image.ino()),
            "image root moved or was replaced"
        );
        Ok(path)
    }

    pub(crate) fn sync(&self) -> Result<()> {
        Ok(rustix::fs::syncfs(&self.file)?)
    }

    fn open_relative(&self, path: &str, flags: OFlags) -> rustix::io::Result<File> {
        Ok(openat2(
            &self.file,
            path,
            flags | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
        )?
        .into())
    }

    pub(crate) fn dir(&self, path: &str) -> Result<File> {
        validate_path(path)?;
        Ok(self.open_relative(path, OFlags::RDONLY | OFlags::DIRECTORY)?)
    }

    pub(crate) fn subdir(&self, path: &str) -> Result<Self> {
        Ok(Self {
            file: self.dir(path)?,
            accounts: Arc::clone(&self.accounts),
            labeler: Arc::clone(&self.labeler),
        })
    }

    /// A directory that is its own image root, with its own accounts.
    pub(crate) fn from_file(file: File) -> Result<Self> {
        let accounts = Arc::new(Accounts::new(file.try_clone()?));
        let labeler = Arc::new(Labeler {
            base: file.try_clone()?,
            loaded: Mutex::new(None),
        });
        Ok(Self {
            file,
            accounts,
            labeler,
        })
    }

    /// The account database that owner and group names resolve against.
    pub(crate) fn accounts(&self) -> &Accounts {
        &self.accounts
    }

    /// Open the image state of a root that the user running CPS owns.
    pub(crate) fn open_image_state(&self) -> Result<Self> {
        self.open_image_state_for(StateOwner::Caller)
    }

    /// Open the image state, checking that every directory that controls it
    /// belongs to the owners `owner` accepts and that no one else can write it.
    pub(crate) fn open_image_state_for(&self, owner: StateOwner) -> Result<Self> {
        let state = self.subdir(STATE_DIRECTORY).with_context(|| {
            format!("opening image state under /{STATE_DIRECTORY} on the image filesystem")
        })?;
        let metadata = state.as_file().metadata()?;
        let stage = state.dir("stage")?.metadata()?;
        let image = self.file.metadata()?;
        ensure!(
            metadata.dev() == image.dev() && stage.dev() == image.dev(),
            "image state and staging must be on the image's own filesystem and subvolume"
        );
        // Files move from staging into `/usr` with a rename. Refuse a `/usr`
        // that a transaction would fail to reach halfway through. Nothing
        // writes to the `/usr` of a running verified system.
        ensure!(
            !self.has_mounted_usr()? || usr_index::is_running(self)?,
            "/usr must be on the image's own filesystem and subvolume"
        );
        let mut control = vec![("the image root".to_owned(), image)];
        control.push((format!("/{STATE_DIRECTORY}"), metadata));
        control.push((format!("/{STATE_DIRECTORY}/stage"), stage));
        let mut checker = owner.checker();
        for (what, metadata) in &control {
            checker.check(what, metadata)?;
        }
        Ok(state)
    }

    /// Open a Btrfs subvolume beneath a verified top-level volume.
    pub(crate) fn subvolume(&self, path: &str) -> Result<Self> {
        validate_path(path)?;
        Self::from_file(
            openat2(
                &self.file,
                path,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
                ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
            )?
            .into(),
        )
    }

    pub(crate) fn ensure_dir(&self, path: &str) -> Result<Self> {
        validate_path(path)?;
        let (parent, name) = self.parent(path)?;
        match mkdirat(&parent, name, Mode::RWXU) {
            Ok(()) => parent.sync_all()?,
            Err(Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
        self.subdir(path)
    }

    pub(crate) fn as_file(&self) -> &File {
        &self.file
    }

    /// Visit entries in sorted depth-first order without following symlinks or crossing a mount.
    /// Returning false from the visitor prunes the entry's descendants.
    pub(crate) fn walk(
        &self,
        skip: Option<&str>,
        visit: impl FnMut(&str, &File, &Stat) -> Result<bool>,
    ) -> Result<()> {
        self.walk_skipping(skip.as_slice(), visit)
    }

    /// Walk like `walk`, without visiting the `skip` paths or their descendants.
    pub(crate) fn walk_skipping(
        &self,
        skip: &[&str],
        mut visit: impl FnMut(&str, &File, &Stat) -> Result<bool>,
    ) -> Result<()> {
        let mut stack: Vec<(File, Vec<(String, String)>)> =
            vec![(self.file.try_clone()?, child_entries(&self.file, "")?)];
        while let Some((parent, entries)) = stack.last_mut() {
            let Some((path, leaf)) = entries.pop() else {
                stack.pop();
                continue;
            };
            if skip.contains(&path.as_str()) {
                continue;
            }
            let entry: File = openat2(
                &*parent,
                &leaf,
                OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
                ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
            )
            .with_context(|| format!("opening tree entry {path:?}"))?
            .into();
            let info = fstat(&entry)?;
            if visit(&path, &entry, &info)?
                && FileType::from_raw_mode(info.st_mode) == FileType::Directory
            {
                let dir: File = openat2(
                    &*parent,
                    &leaf,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                    ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
                )
                .with_context(|| format!("opening directory {path:?}"))?
                .into();
                let children = child_entries(&dir, &format!("{path}/"))?;
                stack.push((dir, children));
            }
        }
        Ok(())
    }

    pub(crate) fn file(&self, path: &str) -> Result<File> {
        validate_path(path)?;
        let file = self.open_relative(path, OFlags::RDONLY | OFlags::NONBLOCK)?;
        ensure!(file.metadata()?.is_file(), "{path} is not a regular file");
        Ok(file)
    }

    pub(crate) fn read_file(&self, path: &str) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        self.file(path)?.read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    fn parent<'a>(&self, path: &'a str) -> rustix::io::Result<(File, &'a str)> {
        match path.rsplit_once('/') {
            Some((parent, leaf)) => Ok((
                self.open_relative(parent, OFlags::RDONLY | OFlags::DIRECTORY)?,
                leaf,
            )),
            None => Ok((rustix::io::dup(&self.file)?.into(), path)),
        }
    }

    pub(crate) fn inspect(&self, path: &str) -> Result<Option<Node>> {
        validate_path(path)?;
        self.inspect_inner(path)
            .with_context(|| format!("inspecting {path}"))
    }

    /// Whether `path` exists beneath the root, without following a link.
    pub(crate) fn exists(&self, path: &str) -> Result<bool> {
        validate_path(path)?;
        match self.open_relative(path, OFlags::PATH | OFlags::NOFOLLOW) {
            Ok(_) => Ok(true),
            Err(Errno::NOENT | Errno::NOTDIR) => Ok(false),
            Err(error) => Err(error).with_context(|| format!("checking {path}")),
        }
    }

    pub(crate) fn regular_entry(&self, path: &str) -> Result<Option<File>> {
        validate_path(path)?;
        match self.open_relative(path, OFlags::PATH | OFlags::NOFOLLOW) {
            Ok(file) if file.metadata()?.is_file() => Ok(Some(file)),
            Ok(_) | Err(Errno::NOENT | Errno::LOOP | Errno::NOTDIR) => Ok(None),
            Err(error) => Err(error).with_context(|| format!("opening hard link path {path}")),
        }
    }

    pub(crate) fn hardlink_matches(&self, path: &str, target: &str) -> Result<bool> {
        let Some(file) = self.regular_entry(target)? else {
            return Ok(false);
        };
        self.shares_inode(path, &file)
    }

    pub(crate) fn resolves_to_file(&self, path: &str, target: &str) -> Result<bool> {
        let file: File = openat2(
            &self.file,
            path,
            OFlags::PATH | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::IN_ROOT | ResolveFlags::NO_MAGICLINKS | ResolveFlags::NO_XDEV,
        )?
        .into();
        self.shares_inode(target, &file)
    }

    pub(crate) fn shares_inode(&self, path: &str, target: &File) -> Result<bool> {
        let Some(file) = self.regular_entry(path)? else {
            return Ok(false);
        };
        let (observed, expected) = (file.metadata()?, target.metadata()?);
        Ok((observed.dev(), observed.ino()) == (expected.dev(), expected.ino()))
    }

    pub(crate) fn has_other_links(&self, path: &str, aliases: &[&str]) -> Result<bool> {
        let file = self
            .regular_entry(path)?
            .with_context(|| format!("expected a regular file at {path}"))?;
        let links = file.metadata()?.nlink();
        if links == 1 {
            return Ok(false);
        }
        let mut declared = 1;
        for alias in aliases {
            if self.shares_inode(alias, &file)? {
                declared += 1;
            }
        }
        Ok(links != declared)
    }

    pub(crate) fn checked_hardlink_target(&self, target: &str, expected: &Node) -> Result<File> {
        let entry = self
            .regular_entry(target)?
            .with_context(|| format!("hard link target {target} is not a regular file"))?;
        let file = File::open(Self::fd_path(&entry))?;
        ensure!(
            self.file_node(&file)? == *expected,
            "hard link target {target} differs from its manifest"
        );
        Ok(file)
    }

    fn inspect_inner(&self, path: &str) -> Result<Option<Node>> {
        Ok(self.inspect_known(path, None, false)?.node)
    }

    /// Inspect a path, trusting a known observation whose fingerprint still
    /// matches instead of hashing the file. A hashed regular file returns a
    /// new observation when its fingerprint is settled and did not change
    /// while hashing.
    pub(crate) fn inspect_with(
        &self,
        path: &str,
        known: Option<&Observation>,
    ) -> Result<Inspected> {
        validate_path(path)?;
        self.inspect_known(path, known, true)
            .with_context(|| format!("inspecting {path}"))
    }

    fn parent_cached<'a, 'c>(
        &'c self,
        path: &'a str,
        cache: &'c mut DirCache,
    ) -> rustix::io::Result<(&'c File, &'a str)> {
        let Some((parent, leaf)) = path.rsplit_once('/') else {
            return Ok((&self.file, path));
        };
        if !cache.dirs.contains_key(parent) {
            if cache.dirs.len() >= DIR_CACHE_LIMIT {
                cache.dirs.clear();
            }
            let dir = self.open_relative(parent, OFlags::RDONLY | OFlags::DIRECTORY)?;
            cache.dirs.insert(parent.to_owned(), dir);
        }
        Ok((cache.dirs.get(parent).expect("cached parent"), leaf))
    }

    /// Inspect `path` and also return its [`Identity`] in a single parent lookup
    /// and `statat` call, reusing open parent descriptors from `cache`.
    pub(crate) fn inspect_with_identity_in(
        &self,
        path: &str,
        cache: &mut DirCache,
    ) -> Result<(Option<Identity>, Option<Node>)> {
        validate_path(path)?;
        let (parent, leaf) = match self.parent_cached(path, cache) {
            Ok(entry) => entry,
            Err(Errno::NOENT | Errno::LOOP | Errno::NOTDIR) => return Ok((None, None)),
            Err(err) => return Err(err).with_context(|| format!("inspecting {path}")),
        };
        self.inspect_entry(parent, leaf, path, None, false)
            .with_context(|| format!("inspecting {path}"))
    }

    fn inspect_known(
        &self,
        path: &str,
        known: Option<&Observation>,
        observe: bool,
    ) -> Result<Inspected> {
        let absent = Inspected {
            node: None,
            observed: None,
            trusted: false,
        };
        let (parent, leaf) = match self.parent(path) {
            Ok(entry) => entry,
            // A symlink or non-directory ancestor means the path does not
            // exist beneath the root without following a link.
            Err(Errno::NOENT | Errno::LOOP | Errno::NOTDIR) => return Ok(absent),
            Err(err) => return Err(err.into()),
        };
        self.inspect_known_in(&parent, leaf, path, known, observe)
    }

    fn inspect_entry(
        &self,
        parent: &File,
        leaf: &str,
        path: &str,
        known: Option<&Observation>,
        observe: bool,
    ) -> Result<(Option<Identity>, Option<Node>)> {
        let info = match statat(parent, leaf, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(info) => info,
            Err(Errno::NOENT) => return Ok((None, None)),
            Err(err) => return Err(err.into()),
        };
        let id = Identity::of(&info);
        let inspected = self.inspect_stat(parent, leaf, path, &info, known, observe)?;
        Ok((Some(id), inspected.node))
    }

    fn inspect_known_in(
        &self,
        parent: &File,
        leaf: &str,
        path: &str,
        known: Option<&Observation>,
        observe: bool,
    ) -> Result<Inspected> {
        let info = match statat(parent, leaf, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(info) => info,
            Err(Errno::NOENT) => {
                return Ok(Inspected {
                    node: None,
                    observed: None,
                    trusted: false,
                });
            }
            Err(err) => return Err(err.into()),
        };
        self.inspect_stat(parent, leaf, path, &info, known, observe)
    }

    fn inspect_stat(
        &self,
        parent: &File,
        leaf: &str,
        path: &str,
        info: &Stat,
        known: Option<&Observation>,
        observe: bool,
    ) -> Result<Inspected> {
        let mode = info.st_mode & 0o7777;
        let (mut observed, mut trusted) = (None, false);
        let node = match FileType::from_raw_mode(info.st_mode) {
            FileType::Directory => {
                let (owner, group) = self.accounts.names(info.st_uid, info.st_gid)?;
                Node::Dir { owner, group, mode }
            }
            FileType::Symlink => {
                let target = readlinkat(parent, leaf, Vec::new())?.into_string()?;
                let (owner, group) = self.accounts.names(info.st_uid, info.st_gid)?;
                Node::Symlink {
                    target,
                    owner,
                    group,
                }
            }
            FileType::RegularFile => match known {
                Some(known) if known.fingerprint == Fingerprint::of(info) => {
                    trusted = true;
                    known.node(&self.accounts)?
                }
                _ => {
                    // Open directly from the already-opened parent FD instead of
                    // repeating a full path walk from the image root.
                    let file: File = openat2(
                        parent,
                        leaf,
                        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                        Mode::empty(),
                        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
                    )
                    .with_context(|| format!("opening {path}"))?
                    .into();
                    let now = now_ns();
                    let file_stat = fstat(&file)?;
                    ensure!(
                        FileType::from_raw_mode(file_stat.st_mode) == FileType::RegularFile,
                        "{path} is not a regular file"
                    );
                    let before = Fingerprint::of(&file_stat);
                    let node = self.file_node_with_stat(&file, &file_stat)?;
                    if observe
                        && before.settled(now)
                        && before == Fingerprint::of(&fstat(&file)?)
                        && let Node::File {
                            sha256,
                            capabilities,
                            ..
                        } = &node
                    {
                        observed = Some(Observation {
                            fingerprint: before,
                            sha256: sha256.clone(),
                            capabilities: *capabilities,
                        });
                    }
                    node
                }
            },
            _ => Node::Special,
        };
        Ok(Inspected {
            node: Some(node),
            observed,
            trusted,
        })
    }

    /// Open a regular file only if it still has a known fingerprint.
    pub(crate) fn file_matching(&self, path: &str, fingerprint: &Fingerprint) -> Result<File> {
        let file = self.file(path)?;
        ensure!(
            Fingerprint::of(&fstat(&file)?) == *fingerprint,
            "{path} changed after verification"
        );
        Ok(file)
    }

    /// The identity of the object at `path`, or `None` when it is absent.
    #[cfg(test)]
    pub(crate) fn identity(&self, path: &str) -> Result<Option<Identity>> {
        validate_path(path)?;
        let (parent, leaf) = match self.parent(path) {
            Ok(found) => found,
            Err(Errno::NOENT | Errno::NOTDIR) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        match statat(&parent, leaf, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(info) => Ok(Some(Identity::of(&info))),
            Err(Errno::NOENT) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Publish `node` at `path`, where CPS last saw `expected`: absent, or
    /// the object with that identity. The object that was actually at the
    /// path moves to the staging entry [`RETIRED`], and if it is not the one
    /// CPS inspected, it goes back to the path and the write fails. Another
    /// writer's newer version therefore never disappears unnoticed.
    pub(crate) fn replace(
        &self,
        path: &str,
        node: &Node,
        payload: Option<ReplacementSource<'_>>,
        staging: &File,
        expected: Option<Identity>,
        syncs: &mut DirSyncs,
    ) -> Result<()> {
        let mut cache = DirCache::default();
        self.replace_in(path, node, payload, staging, expected, syncs, &mut cache)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn replace_in(
        &self,
        path: &str,
        node: &Node,
        payload: Option<ReplacementSource<'_>>,
        staging: &File,
        expected: Option<Identity>,
        syncs: &mut DirSyncs,
        cache: &mut DirCache,
    ) -> Result<()> {
        validate_path(path)?;
        let retired = RETIRED;
        let (parent, leaf) = self.parent_cached(path, cache)?;
        syncs.parent_of(path);
        syncs.staging = true;
        // For new paths, a pre-built durable object can be renamed directly
        // into place without an intermediate rename through `WRITING`.
        // Replacements still move through `WRITING` so crash recovery finds
        // any displaced local file under `WRITING` or `RETIRED`.
        let Some(expected) = expected else {
            let staged_name: String;
            let temp: &str = if let Some(ReplacementSource::Built(built)) = payload {
                staged_name = built;
                &staged_name
            } else {
                self.stage_object(staging, WRITING, path, node, payload)?;
                WRITING
            };
            renameat_with(staging, temp, parent, leaf, RenameFlags::NOREPLACE)
                .with_context(|| format!("publishing new path {path}"))?;
            return Ok(());
        };
        const TEMP: &str = WRITING;
        self.stage_object(staging, TEMP, path, node, payload)?;
        remove_entry(staging, retired)?;
        let exchanged = !exchange_unsupported()
            && match renameat_with(staging, TEMP, parent, leaf, RenameFlags::EXCHANGE) {
                Ok(()) => true,
                Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => false,
                Err(error) => return Err(error).with_context(|| format!("replacing {path}")),
            };
        if exchanged {
            renameat_with(staging, TEMP, staging, retired, RenameFlags::NOREPLACE)?;
        } else {
            // Without RENAME_EXCHANGE, keep a link to the replaced object
            // first, so the path never goes missing.
            linkat(parent, leaf, staging, retired, AtFlags::empty())
                .with_context(|| format!("keeping the replaced object at {path}"))?;
            renameat(staging, TEMP, parent, leaf)?;
        }
        if statat(staging, retired, AtFlags::SYMLINK_NOFOLLOW).map(|info| Identity::of(&info))?
            != expected
        {
            if exchanged {
                renameat_with(staging, retired, parent, leaf, RenameFlags::EXCHANGE)?;
                remove_entry(staging, retired)?;
            } else {
                renameat(staging, retired, parent, leaf)?;
            }
            return Err(PathChanged(path.to_owned()).into());
        }
        Ok(())
    }

    /// Publish `node` at `path` whatever is there, as for the generated
    /// outputs of a trigger, which CPS alone writes.
    pub(crate) fn overwrite(
        &self,
        path: &str,
        node: &Node,
        payload: Option<ReplacementSource<'_>>,
        staging: &File,
        syncs: &mut DirSyncs,
    ) -> Result<()> {
        validate_path(path)?;
        let (parent, leaf) = self.parent(path)?;
        const TEMP: &str = WRITING;
        self.stage_object(staging, TEMP, path, node, payload)?;
        renameat(staging, TEMP, &parent, leaf)?;
        syncs.parent_of(path);
        syncs.staging = true;
        Ok(())
    }

    /// Remove the object at `path`, which CPS last saw with identity
    /// `expected`, by moving it to the staging entry [`RETIRED`]. A different
    /// object goes back to the path and the removal fails.
    pub(crate) fn remove_checked(
        &self,
        path: &str,
        staging: &File,
        expected: Identity,
        syncs: &mut DirSyncs,
    ) -> Result<()> {
        validate_path(path)?;
        let retired = RETIRED;
        let (parent, leaf) = self.parent(path)?;
        remove_entry(staging, retired)?;
        syncs.parent_of(path);
        syncs.staging = true;
        match renameat_with(&parent, leaf, staging, retired, RenameFlags::NOREPLACE) {
            Ok(()) => {}
            // A path on another subvolume than the staging directory cannot
            // move there; remove it as before.
            Err(Errno::XDEV) => {
                unlinkat(&parent, leaf, AtFlags::empty())?;
                return Ok(());
            }
            Err(error) => return Err(error).with_context(|| format!("removing {path}")),
        }
        if statat(staging, retired, AtFlags::SYMLINK_NOFOLLOW).map(|info| Identity::of(&info))?
            != expected
        {
            renameat_with(staging, retired, &parent, leaf, RenameFlags::NOREPLACE)
                .with_context(|| format!("putting back the changed {path}"))?;
            return Err(PathChanged(path.to_owned()).into());
        }
        Ok(())
    }

    /// Whether `path` beneath this root is a regular file with `size` bytes and
    /// SHA-256 `sha256`.
    pub(crate) fn matches_file(&self, path: &str, sha256: &str, size: u64) -> Result<bool> {
        validate_path(path)?;
        let mut file =
            match self.open_relative(path, OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW) {
                Ok(file) => file,
                Err(Errno::NOENT | Errno::LOOP | Errno::NOTDIR | Errno::ISDIR) => return Ok(false),
                Err(error) => return Err(error).with_context(|| format!("checking {path}")),
            };
        let metadata = file.metadata()?;
        Ok(metadata.is_file() && metadata.len() == size && digest_reader(&mut file)? == sha256)
    }

    /// Keep the staging entry `retired` as `sha256`, unless an intact entry
    /// with that digest and `size` exists already, or drop it when `expected`
    /// is `None`.
    pub(crate) fn keep_staged(&self, retired: &str, expected: Option<(&str, u64)>) -> Result<()> {
        if let Some((sha256, size)) = expected {
            match renameat_with(
                &self.file,
                retired,
                &self.file,
                sha256,
                RenameFlags::NOREPLACE,
            ) {
                Ok(()) | Err(Errno::NOENT) => return Ok(()),
                Err(Errno::EXIST) => {
                    if !self.matches_file(sha256, sha256, size)?
                        && self.matches_file(retired, sha256, size)?
                    {
                        renameat(&self.file, retired, &self.file, sha256)?;
                        return Ok(());
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }
        remove_entry(&self.file, retired)?;
        Ok(())
    }

    /// Create `node` at the image path `path` inside `tree`, a staged
    /// directory tree that will replace `tree_path`. Local configuration is
    /// copied from this root.
    pub(crate) fn replace_beneath(
        &self,
        (tree, tree_path): (&Root, &str),
        path: &str,
        node: &Node,
        payload: Option<ReplacementSource<'_>>,
        staging: &File,
        syncs: &mut DirSyncs,
    ) -> Result<()> {
        let relative = path
            .strip_prefix(tree_path)
            .and_then(|rest| rest.strip_prefix('/'))
            .with_context(|| format!("{path} is not beneath {tree_path}"))?;
        validate_path(relative)?;
        let (parent, leaf) = tree.parent(relative)?;
        const TEMP: &str = WRITING;
        self.stage_object(staging, TEMP, path, node, payload)?;
        renameat_with(staging, TEMP, &parent, leaf, RenameFlags::NOREPLACE)
            .with_context(|| format!("assembling {relative}"))?;
        syncs.parent_of(relative);
        Ok(())
    }

    /// Materialize `node` as the private staging entry `name`, replacing any
    /// stale entry an interrupted run left there. Files are synced; the
    /// caller syncs the staging directory.
    pub(crate) fn stage_object(
        &self,
        staging: &File,
        name: &str,
        path: &str,
        node: &Node,
        payload: Option<ReplacementSource<'_>>,
    ) -> Result<()> {
        if let Some(ReplacementSource::Built(built)) = payload {
            remove_entry(staging, name)?;
            return Ok(renameat(staging, built, staging, name)?);
        }
        if let Some(object) = self.build_object(staging, name, path, node, payload)? {
            object.sync_all()?;
        }
        Ok(())
    }

    /// `stage_object` without the sync. Returns the file or directory that
    /// must be durable before it gets its final path.
    pub(crate) fn build_object(
        &self,
        staging: &File,
        name: &str,
        path: &str,
        node: &Node,
        payload: Option<ReplacementSource<'_>>,
    ) -> Result<Option<File>> {
        match node {
            Node::File { .. } => {
                let open_temp = || {
                    openat2(
                        staging,
                        name,
                        OFlags::CREATE | OFlags::EXCL | OFlags::RDWR | OFlags::CLOEXEC,
                        Mode::RUSR | Mode::WUSR,
                        ResolveFlags::NO_SYMLINKS,
                    )
                };
                let temp = match open_temp() {
                    Ok(fd) => fd,
                    Err(Errno::EXIST) => {
                        remove_entry(staging, name)?;
                        open_temp()?
                    }
                    Err(err) => return Err(err.into()),
                };
                let mut temp = File::from(temp);
                // Writes and ownership changes keep the label.
                self.label(staging, name, path, Kind::File)?;
                match payload.context("missing file payload")? {
                    ReplacementSource::Staged(mut file) => copy_verified(&mut file, &mut temp)?,
                    ReplacementSource::LocalConfig { path, before } => {
                        self.copy_local_config(path, before, node, &mut temp)?;
                    }
                    ReplacementSource::Built(name) => anyhow::bail!("{name} is built already"),
                }
                temp.flush()?;
                self.set_file_metadata(&temp, node)
                    .with_context(|| format!("preparing file metadata for {path}"))?;
                return Ok(Some(temp));
            }
            Node::Dir { .. } => {
                if let Err(err) = mkdirat(staging, name, Mode::RWXU) {
                    if err == Errno::EXIST {
                        remove_entry(staging, name)?;
                        mkdirat(staging, name, Mode::RWXU)?;
                    } else {
                        return Err(err.into());
                    }
                }
                self.label(staging, name, path, Kind::Dir)?;
                let temp = openat2(
                    staging,
                    name,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                    Mode::empty(),
                    ResolveFlags::NO_SYMLINKS,
                )?;
                let temp = File::from(temp);
                self.set_directory_metadata(&temp, node)?;
                return Ok(Some(temp));
            }
            Node::Symlink {
                target,
                owner,
                group,
            } => {
                let (uid, gid) = self.accounts.ids(owner, group)?;
                if let Err(err) = symlinkat(target.as_str(), staging, name) {
                    if err == Errno::EXIST {
                        remove_entry(staging, name)?;
                        symlinkat(target.as_str(), staging, name)?;
                    } else {
                        return Err(err.into());
                    }
                }
                self.label(staging, name, path, Kind::Symlink)?;
                let info = statat(staging, name, AtFlags::SYMLINK_NOFOLLOW)?;
                if (info.st_uid, info.st_gid) != (uid, gid) {
                    chownat(
                        staging,
                        name,
                        Some(Uid::from_raw(uid)),
                        Some(Gid::from_raw(gid)),
                        AtFlags::SYMLINK_NOFOLLOW,
                    )?;
                }
            }
            Node::Hardlink { .. } => {
                let Some(ReplacementSource::Staged(source)) = payload else {
                    anyhow::bail!("missing verified hard link target");
                };
                // Link the checked descriptor, so the target path cannot be
                // substituted between verification and materialization.
                linkat(
                    CWD,
                    Self::fd_path(&source),
                    staging,
                    name,
                    AtFlags::SYMLINK_FOLLOW,
                )?;
            }
            Node::Special => anyhow::bail!("cannot materialize special file {path}"),
        }
        Ok(None)
    }

    /// Move the file at `path` beneath this root to the staging entry `sha256`
    /// of `stage`, unless an intact entry with that digest and `size` exists
    /// already.
    pub(crate) fn keep_in(&self, path: &str, stage: &Root, sha256: &str, size: u64) -> Result<()> {
        validate_path(path)?;
        let (parent, leaf) = self.parent(path)?;
        match renameat_with(&parent, leaf, &stage.file, sha256, RenameFlags::NOREPLACE) {
            Ok(()) => Ok(()),
            Err(Errno::EXIST) => {
                if !stage.matches_file(sha256, sha256, size)?
                    && self.matches_file(path, sha256, size)?
                {
                    renameat(&parent, leaf, &stage.file, sha256)
                        .with_context(|| format!("keeping {path}"))?;
                }
                Ok(())
            }
            Err(error) => Err(error).with_context(|| format!("keeping {path}")),
        }
    }

    /// Remove a private staging entry and, for a directory, everything
    /// beneath it, without following symlinks or crossing a mount.
    pub(crate) fn remove_staged(&self, name: &str) -> Result<bool> {
        remove_entry(&self.file, name)
    }

    /// Atomically swap the staging entry `swap` with the object at `path`.
    ///
    /// The replacement can be of another type, such as a symlink replacing a
    /// populated directory, so a plain rename cannot publish it. With
    /// RENAME_EXCHANGE the path always names either object, and the old
    /// object ends up at `swap`. Some filesystems do not support the flag.
    /// Then the old object first moves to the staging entry `old`, leaving
    /// the path briefly absent, and the replacement is renamed into place.
    /// Each step is synced before the next, so a crash leaves the old object
    /// at the path, the new object at the path, or the old object at `old`
    /// with the path absent.
    pub(crate) fn exchange(&self, path: &str, staging: &File, swap: &str, old: &str) -> Result<()> {
        validate_path(path)?;
        let (parent, leaf) = self.parent(path)?;
        if !exchange_unsupported() {
            match renameat_with(staging, swap, &parent, leaf, RenameFlags::EXCHANGE) {
                Ok(()) => {
                    parent.sync_all()?;
                    staging.sync_all()?;
                    test_point("exchanged");
                    return Ok(());
                }
                Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("exchanging {path}"));
                }
            }
        }
        remove_entry(staging, old)?;
        renameat_with(&parent, leaf, staging, old, RenameFlags::NOREPLACE)
            .with_context(|| format!("moving {path} aside"))?;
        parent.sync_all()?;
        staging.sync_all()?;
        test_point("displaced");
        self.publish_staged(path, staging, swap)
    }

    /// Rename the staging entry `name` to `path`, which must be absent.
    pub(crate) fn publish_staged(&self, path: &str, staging: &File, name: &str) -> Result<()> {
        validate_path(path)?;
        let (parent, leaf) = self.parent(path)?;
        renameat_with(staging, name, &parent, leaf, RenameFlags::NOREPLACE)
            .with_context(|| format!("publishing {path}"))?;
        parent.sync_all()?;
        staging.sync_all()?;
        test_point("published");
        Ok(())
    }

    /// Visit the entries beneath a directory in sorted depth-first order,
    /// like `walk`, with paths relative to this root.
    pub(crate) fn walk_beneath(
        &self,
        path: &str,
        mut visit: impl FnMut(&str, &Stat) -> Result<bool>,
    ) -> Result<()> {
        let directory = self.dir(path)?;
        let mut pending = child_paths(&directory, &format!("{path}/"))?;
        while let Some(path) = pending.pop() {
            let entry = self
                .open_relative(&path, OFlags::PATH | OFlags::NOFOLLOW)
                .with_context(|| format!("opening tree entry {path:?}"))?;
            let info = fstat(&entry)?;
            if visit(&path, &info)? && FileType::from_raw_mode(info.st_mode) == FileType::Directory
            {
                pending.extend(child_paths(&entry, &format!("{path}/"))?);
            }
        }
        Ok(())
    }

    fn copy_local_config(
        &self,
        path: &str,
        before: &Node,
        after: &Node,
        temp: &mut File,
    ) -> Result<()> {
        let mut source = self.file(path)?;
        let original = source.metadata()?;
        ensure!(
            before.capabilities().is_none() && after.capabilities().is_none(),
            "unexpected file capabilities on preserved config {path}"
        );
        ensure!(
            self.file_node(&source)? == *before,
            "local configuration changed at {path}; pending transaction retained"
        );
        source.rewind()?;
        copy_payload(&source, after, temp)
            .with_context(|| format!("copying the local configuration at {path}"))?;
        copy_config_xattrs(&source, temp)
            .with_context(|| format!("preserving extended attributes at {path}"))?;
        let current = source.metadata()?;
        ensure!(
            (original.ctime(), original.ctime_nsec()) == (current.ctime(), current.ctime_nsec())
                && self.shares_inode(path, &source)?,
            "local configuration changed at {path}; pending transaction retained"
        );
        // The caller sets the final mode after copying the ACL, so Linux
        // adjusts the ACL mask to match the package's permissions.
        Ok(())
    }

    pub(crate) fn remove_file(&self, path: &str) -> Result<()> {
        let mut syncs = DirSyncs::default();
        self.remove_file_deferred(path, &mut syncs)?;
        self.sync_dirs(&mut syncs, None)
    }

    /// Remove a file and queue its parent directory for a later fsync.
    pub(crate) fn remove_file_deferred(&self, path: &str, syncs: &mut DirSyncs) -> Result<()> {
        validate_path(path)?;
        let (parent, leaf) = self.parent(path)?;
        unlinkat(&parent, leaf, AtFlags::empty())?;
        syncs.parent_of(path);
        Ok(())
    }

    /// Sync every queued directory once, then the staging directory.
    pub(crate) fn sync_dirs(&self, syncs: &mut DirSyncs, staging: Option<&File>) -> Result<()> {
        // Sync deeper directories first. A queued directory may have been
        // removed later in the same transaction; sync its nearest surviving
        // ancestor, which recorded the removal.
        for directory in std::mem::take(&mut syncs.directories).iter().rev() {
            self.sync_directory(directory)?;
        }
        if std::mem::take(&mut syncs.staging)
            && let Some(staging) = staging
        {
            staging.sync_all()?;
        }
        Ok(())
    }

    fn sync_directory(&self, mut path: &str) -> Result<()> {
        loop {
            if path.is_empty() {
                return Ok(self.file.sync_all()?);
            }
            match self.open_relative(path, OFlags::RDONLY | OFlags::DIRECTORY) {
                Ok(directory) => return Ok(directory.sync_all()?),
                // A transition can replace a queued directory, or one of its
                // ancestors, with a file or symlink. The nearest surviving
                // directory recorded that change.
                Err(Errno::NOENT | Errno::LOOP | Errno::NOTDIR) => {
                    path = path.rsplit_once('/').map_or("", |(parent, _)| parent);
                }
                Err(error) => {
                    return Err(error).with_context(|| format!("syncing directory {path}"));
                }
            }
        }
    }

    pub(crate) fn set_file_metadata(&self, file: &File, node: &Node) -> Result<()> {
        let Node::File {
            mode,
            owner,
            group,
            capabilities,
            ..
        } = node
        else {
            anyhow::bail!("expected file metadata");
        };
        let (uid, gid) = self.accounts.ids(owner, group)?;
        set_metadata(file, *mode, uid, gid)?;
        // Writes and ownership changes may clear capabilities. Set them only
        // on the finished inode, before the caller syncs and publishes it.
        if let Some(capabilities) = capabilities {
            capabilities.install(file)?;
        }
        Ok(())
    }

    pub(crate) fn remove_empty_dir(&self, path: &str, syncs: &mut DirSyncs) -> Result<bool> {
        validate_path(path)?;
        let entry = match self.open_relative(path, OFlags::PATH | OFlags::DIRECTORY) {
            Ok(entry) => entry,
            Err(Errno::XDEV) => return Ok(false),
            Err(error) => return Err(error).with_context(|| format!("opening directory {path}")),
        };
        if Self::has_xattrs(&entry, false)? {
            return Ok(false);
        }
        let (parent, leaf) = self.parent(path)?;
        match unlinkat(&parent, leaf, AtFlags::REMOVEDIR) {
            Ok(()) => {
                syncs.parent_of(path);
                Ok(true)
            }
            Err(Errno::NOTEMPTY | Errno::EXIST | Errno::BUSY) => Ok(false),
            Err(error) => Err(error).with_context(|| format!("pruning directory {path}")),
        }
    }

    /// Change the owner of a symbolic link, which has no mode of its own.
    pub(crate) fn set_link_owner(&self, path: &str, uid: u32, gid: u32) -> Result<()> {
        validate_path(path)?;
        let (parent, leaf) = self.parent(path)?;
        rustix::fs::chownat(
            &parent,
            leaf,
            Some(Uid::from_raw(uid)),
            Some(Gid::from_raw(gid)),
            AtFlags::SYMLINK_NOFOLLOW,
        )?;
        Ok(())
    }

    pub(crate) fn set_directory_metadata(&self, file: &File, node: &Node) -> Result<()> {
        let Node::Dir { owner, group, mode } = node else {
            anyhow::bail!("expected directory metadata");
        };
        let (uid, gid) = self.accounts.ids(owner, group)?;
        set_metadata(file, *mode, uid, gid)
    }

    pub(crate) fn repair_directory(&self, path: &str, before: &Node, after: &Node) -> Result<bool> {
        let Node::Dir {
            owner: old_owner,
            group: old_group,
            mode: old_mode,
        } = before
        else {
            anyhow::bail!("expected directory metadata at {path}");
        };
        let Node::Dir {
            owner,
            group,
            mode: new_mode,
        } = after
        else {
            anyhow::bail!("expected directory metadata at {path}");
        };
        let file = self
            .dir(path)
            .with_context(|| format!("opening directory {path}"))?;
        let observed = self.directory_metadata(&file)?;
        if observed == *after {
            file.sync_all()?;
            return Ok(false);
        }
        // Linux chown preserves directory mode bits. A crash between chown
        // and chmod can leave the new owner with the original permissions.
        // Aborting such a change runs the same steps the other way, so the
        // old owner with the new permissions is also a half-way state.
        let intermediate = Node::Dir {
            owner: owner.clone(),
            group: group.clone(),
            mode: *old_mode,
        };
        let reverted = Node::Dir {
            owner: old_owner.clone(),
            group: old_group.clone(),
            mode: *new_mode,
        };
        ensure!(
            observed == *before || observed == intermediate || observed == reverted,
            "unexpected state at {path}; pending transaction retained"
        );
        self.set_directory_metadata(&file, after)?;
        file.sync_all()?;
        ensure!(
            self.directory_metadata(&file)? == *after,
            "could not restore directory metadata at {path}; pending transaction retained"
        );
        Ok(true)
    }
}

/// Remove a directory entry and everything beneath it. Directories are
/// opened beneath their parent without following symlinks or crossing a
/// mount, and every other entry is unlinked without being followed.
fn remove_entry(parent: &File, name: &str) -> Result<bool> {
    let info = match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(info) => info,
        Err(Errno::NOENT) => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    if FileType::from_raw_mode(info.st_mode) == FileType::Directory {
        // An empty directory may have a mode that does not let us read it.
        match unlinkat(parent, name, AtFlags::REMOVEDIR) {
            Ok(()) => return Ok(true),
            Err(Errno::NOTEMPTY | Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
        let directory: File = openat2(
            parent,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
        )?
        .into();
        let names = fs::read_dir(Root::fd_path(&directory))?
            .map(|entry| Ok(entry?.file_name()))
            .collect::<std::io::Result<Vec<_>>>()?;
        for child in names {
            let child = child
                .to_str()
                .with_context(|| format!("non-UTF-8 name {child:?} in staging"))?;
            remove_entry(&directory, child)?;
        }
        unlinkat(parent, name, AtFlags::REMOVEDIR)?;
    } else {
        unlinkat(parent, name, AtFlags::empty())?;
    }
    Ok(true)
}

#[cfg(test)]
fn exchange_unsupported() -> bool {
    std::env::var_os("CPS_TEST_NO_EXCHANGE").is_some()
}

#[cfg(not(test))]
fn exchange_unsupported() -> bool {
    false
}

/// Stop a test worker at a named step of a path transition.
#[cfg(test)]
pub(crate) fn test_point(step: &str) {
    if std::env::var("CPS_TEST_INTERRUPT_STEP").is_ok_and(|value| value == step) {
        std::process::exit(crate::tests::INTERRUPTED);
    }
}

#[cfg(not(test))]
pub(crate) fn test_point(_step: &str) {}

fn child_entries(directory: &File, prefix: &str) -> Result<Vec<(String, String)>> {
    let mut children = Vec::new();
    for entry in fs::read_dir(Root::fd_path(directory))? {
        let name = entry?.file_name();
        let name = name
            .to_str()
            .with_context(|| format!("non-UTF-8 name {name:?} in {prefix:?}"))?;
        children.push((format!("{prefix}{name}"), name.to_owned()));
    }
    children.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    Ok(children)
}

fn child_paths(directory: &File, prefix: &str) -> Result<Vec<String>> {
    let mut children = Vec::new();
    for entry in fs::read_dir(Root::fd_path(directory))? {
        let name = entry?.file_name();
        let name = name
            .to_str()
            .with_context(|| format!("non-UTF-8 name {name:?} in {prefix:?}"))?;
        children.push(format!("{prefix}{name}"));
    }
    children.sort_unstable_by(|a, b| b.cmp(a));
    Ok(children)
}

impl Root {
    fn directory_metadata(&self, file: &File) -> Result<Node> {
        let info = fstat(file)?;
        let (owner, group) = self.accounts.names(info.st_uid, info.st_gid)?;
        Ok(Node::Dir {
            owner,
            group,
            mode: info.st_mode & 0o7777,
        })
    }

    fn file_node(&self, file: &File) -> Result<Node> {
        let info = fstat(file)?;
        self.file_node_with_stat(file, &info)
    }

    #[allow(clippy::cast_sign_loss)]
    fn file_node_with_stat(&self, file: &File, info: &Stat) -> Result<Node> {
        let (owner, group) = self.accounts.names(info.st_uid, info.st_gid)?;
        Ok(Node::File {
            sha256: digest_reader(file)?,
            size: info.st_size as u64,
            mode: info.st_mode & 0o7777,
            owner,
            group,
            capabilities: FileCapabilities::read(file)?,
        })
    }
}

/// Copy a verified staged payload into a new inode. A reflink shares the
/// verified extents without reading them; otherwise std::io::copy uses
/// copy_file_range, so the data stays in the kernel. Neither re-hashes the
/// copy: the source was hashed after staging, and the destination is a
/// private inode in the image's staging directory until it is renamed.
fn copy_verified(source: &mut File, destination: &mut File) -> Result<()> {
    let size = source.metadata()?.len();
    if size >= 256 * 1024 && ioctl_ficlone(&*destination, &*source).is_ok() {
        return Ok(());
    }
    destination.set_len(0)?;
    destination.rewind()?;
    source.rewind()?;
    let copied = crate::io_util::copy_buffered(source, destination)?;
    ensure!(copied == size, "staged payload changed while copying");
    Ok(())
}

fn xattr_names(file: &File) -> Result<Vec<OsString>> {
    let mut names = vec![0; XATTR_LIMIT];
    let len = match flistxattr(file, &mut names[..]) {
        Ok(len) => len,
        Err(Errno::NOTSUP) => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    Ok(names[..len]
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .map(|name| OsStr::from_bytes(name).to_owned())
        .collect())
}

// Linux limits both xattr lists and individual values to 64 KiB.
const XATTR_LIMIT: usize = 64 * 1024;

fn copy_config_xattrs(source: &File, destination: &File) -> Result<()> {
    let names = xattr_names(source)?;
    ensure!(
        !names.iter().any(|name| name == ATTRIBUTE),
        "unexpected file capabilities on preserved configuration"
    );
    for name in xattr_names(destination)? {
        // A local copy without a label takes the policy's.
        if !names.contains(&name) && name != selinux::ATTRIBUTE {
            fremovexattr(destination, &name)?;
        }
    }
    if names.is_empty() {
        return Ok(());
    }
    let mut value = vec![0; XATTR_LIMIT];
    let mut inherited = vec![0; XATTR_LIMIT];
    for name in names {
        let len = fgetxattr(source, &name, &mut value[..])?;
        let equal = fgetxattr(destination, &name, &mut inherited[..])
            .is_ok_and(|existing| existing == len && inherited[..existing] == value[..len]);
        if !equal {
            fsetxattr(destination, &name, &value[..len], XattrFlags::empty())?;
        }
    }
    Ok(())
}

fn set_metadata(file: &File, mode: u32, uid: u32, gid: u32) -> Result<()> {
    let info = fstat(file)?;
    if (info.st_uid, info.st_gid) != (uid, gid) {
        fchown(file, Some(Uid::from_raw(uid)), Some(Gid::from_raw(gid)))?;
    }
    fchmod(file, Mode::from_raw_mode(mode))?;
    let info = fstat(file)?;
    ensure!(
        (info.st_uid, info.st_gid, info.st_mode & 0o7777) == (uid, gid, mode),
        "filesystem did not retain the requested ownership and mode"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn removes_an_unreadable_empty_directory_from_staging() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let directory = temp.path().join("built-0");
        fs::create_dir(&directory)?;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o111))?;
        assert!(Root::open(temp.path())?.remove_staged("built-0")?);
        assert!(!directory.exists());
        Ok(())
    }

    #[test]
    fn batches_directory_syncs_and_survives_removed_directories() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = Root::open(temp.path())?;
        fs::create_dir_all(temp.path().join("a/b"))?;
        fs::create_dir(temp.path().join("stage"))?;
        let staging = File::open(temp.path().join("stage"))?;
        let mut syncs = DirSyncs::default();
        let metadata = fs::metadata(temp.path())?;
        let node = Node::File {
            sha256: crate::model::digest(b"data"),
            size: 4,
            mode: 0o644,
            owner: metadata.uid().to_string(),
            group: metadata.gid().to_string(),
            capabilities: None,
        };
        fs::write(temp.path().join("stage/payload"), "data")?;
        for path in ["a/b/one", "a/b/two", "a/three"] {
            let payload = File::open(temp.path().join("stage/payload"))?;
            root.overwrite(
                path,
                &node,
                Some(ReplacementSource::Staged(payload)),
                &staging,
                &mut syncs,
            )?;
        }
        assert_eq!(
            syncs
                .directories
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["a", "a/b"]
        );
        assert!(syncs.staging);
        for path in ["a/b/one", "a/b/two"] {
            root.remove_file_deferred(path, &mut syncs)?;
        }
        assert!(root.remove_empty_dir("a/b", &mut syncs)?);
        // The removed directory falls back to its surviving parent.
        root.sync_dirs(&mut syncs, Some(&staging))?;
        assert_eq!(syncs.len(), 0);
        assert_eq!(fs::read_to_string(temp.path().join("a/three"))?, "data");
        assert_eq!(root.inspect("a/three")?, Some(node));
        Ok(())
    }

    #[test]
    fn writes_keep_a_concurrent_edit_and_retire_what_they_replace() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = Root::open(temp.path())?;
        fs::create_dir(temp.path().join("stage"))?;
        let stage = Root::open(&temp.path().join("stage"))?;
        let metadata = fs::metadata(temp.path())?;
        let node = Node::File {
            sha256: crate::model::digest(b"new"),
            size: 3,
            mode: 0o644,
            owner: metadata.uid().to_string(),
            group: metadata.gid().to_string(),
            capabilities: None,
        };
        let payload = || -> Result<_> {
            fs::write(temp.path().join("payload"), "new")?;
            Ok(Some(ReplacementSource::Staged(File::open(
                temp.path().join("payload"),
            )?)))
        };
        let mut syncs = DirSyncs::default();
        let replace = |expected, syncs: &mut DirSyncs| {
            root.replace("file", &node, payload()?, stage.as_file(), expected, syncs)
        };

        // A new path is never published over one that appeared meanwhile.
        fs::write(temp.path().join("file"), "appeared")?;
        assert!(replace(None, &mut syncs).is_err());
        assert_eq!(fs::read_to_string(temp.path().join("file"))?, "appeared");

        // An edit after the inspection stays in place, and the write fails.
        let inspected = root.identity("file")?;
        fs::remove_file(temp.path().join("file"))?;
        fs::write(temp.path().join("file"), "edited")?;
        let error = replace(inspected, &mut syncs).unwrap_err();
        assert!(error.is::<PathChanged>(), "{error:#}");
        assert_eq!(fs::read_to_string(temp.path().join("file"))?, "edited");
        assert!(!stage.exists("retired")?);

        // The inspected object moves to staging when nothing changed it.
        let inspected = root.identity("file")?;
        replace(inspected, &mut syncs)?;
        assert_eq!(fs::read_to_string(temp.path().join("file"))?, "new");
        assert_eq!(
            fs::read_to_string(temp.path().join("stage/retired"))?,
            "edited"
        );
        let edited_hash = crate::model::digest(b"edited");
        stage.keep_staged("retired", Some((&edited_hash, b"edited".len() as u64)))?;
        assert_eq!(
            fs::read_to_string(temp.path().join("stage").join(&edited_hash))?,
            "edited"
        );

        // If an existing kept copy was modified (for example through an open
        // descriptor), a later intact retired copy replaces it.
        fs::write(temp.path().join("stage").join(&edited_hash), "corrupted")?;
        fs::write(temp.path().join("stage/retired"), "edited")?;
        stage.keep_staged("retired", Some((&edited_hash, b"edited".len() as u64)))?;
        assert_eq!(
            fs::read_to_string(temp.path().join("stage").join(&edited_hash))?,
            "edited"
        );
        assert!(!stage.exists("retired")?);

        // An intact existing copy is preserved and the duplicate retired entry
        // is discarded.
        fs::write(temp.path().join("stage/retired"), "corrupted")?;
        stage.keep_staged("retired", Some((&edited_hash, b"edited".len() as u64)))?;
        assert_eq!(
            fs::read_to_string(temp.path().join("stage").join(&edited_hash))?,
            "edited"
        );
        assert!(!stage.exists("retired")?);

        // `keep_in` likewise replaces a corrupted staged entry with an intact file.
        fs::write(temp.path().join("stage").join(&edited_hash), "corrupted")?;
        fs::write(temp.path().join("displaced"), "edited")?;
        root.keep_in("displaced", &stage, &edited_hash, b"edited".len() as u64)?;
        assert_eq!(
            fs::read_to_string(temp.path().join("stage").join(&edited_hash))?,
            "edited"
        );
        assert!(!root.exists("displaced")?);

        // A removal refuses an object that replaced the inspected one.
        let inspected = root.identity("file")?.unwrap();
        fs::remove_file(temp.path().join("file"))?;
        fs::write(temp.path().join("file"), "again")?;
        let error = root
            .remove_checked("file", stage.as_file(), inspected, &mut syncs)
            .unwrap_err();
        assert!(error.is::<PathChanged>(), "{error:#}");
        assert_eq!(fs::read_to_string(temp.path().join("file"))?, "again");
        let inspected = root.identity("file")?.unwrap();
        root.remove_checked("file", stage.as_file(), inspected, &mut syncs)?;
        assert!(!temp.path().join("file").exists());
        Ok(())
    }

    #[test]
    fn fingerprints_follow_changes_and_settle_after_the_margin() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = Root::open(temp.path())?;
        fs::write(temp.path().join("file"), "data")?;
        // A file changed moments ago is hashed but not recorded.
        let fresh = root.inspect_with("file", None)?;
        assert!(fresh.observed.is_none() && !fresh.trusted);
        TEST_SETTLED_NS.set(20_000_000);
        std::thread::sleep(std::time::Duration::from_millis(40));
        let observed = root.inspect_with("file", None)?.observed.unwrap();
        assert_eq!(observed.sha256, crate::model::digest(b"data"));
        let mut forged = observed.clone();
        forged.sha256 = crate::model::digest(b"other");
        // A matching fingerprint stands in for the contents.
        let trusted = root.inspect_with("file", Some(&forged))?;
        assert!(trusted.trusted && trusted.observed.is_none());
        assert_eq!(trusted.node, Some(forged.node(root.accounts())?));
        assert!(root.file_matching("file", &observed.fingerprint).is_ok());
        fs::write(temp.path().join("file"), "DATA")?;
        let changed = root.inspect_with("file", Some(&forged))?;
        assert!(!changed.trusted);
        assert!(matches!(
            changed.node,
            Some(Node::File { ref sha256, .. }) if *sha256 == crate::model::digest(b"DATA")
        ));
        assert!(root.file_matching("file", &observed.fingerprint).is_err());
        Ok(())
    }

    #[test]
    fn exchanges_objects_of_different_types_and_never_follows_the_new_symlink() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = Root::open(temp.path())?;
        fs::create_dir_all(temp.path().join("bin/sub"))?;
        fs::write(temp.path().join("bin/sub/tool"), "tool")?;
        fs::create_dir_all(temp.path().join("usr/bin"))?;
        fs::create_dir(temp.path().join("stage"))?;
        let stage = Root::open(&temp.path().join("stage"))?;
        let metadata = fs::metadata(temp.path())?;
        let link = Node::Symlink {
            target: "usr/bin".into(),
            owner: metadata.uid().to_string(),
            group: metadata.gid().to_string(),
        };
        root.stage_object(stage.as_file(), "swap", "bin", &link, None)?;
        root.exchange("bin", stage.as_file(), "swap", "old")?;
        assert_eq!(root.inspect("bin")?, Some(link.clone()));
        // The old tree is now private to staging.
        assert_eq!(
            fs::read_to_string(temp.path().join("stage/swap/sub/tool"))?,
            "tool"
        );
        // Paths beneath the new symlink do not exist without following it,
        // and writes beneath it refuse to follow it.
        assert_eq!(root.inspect("bin/sub/tool")?, None);
        let mut syncs = DirSyncs::default();
        assert!(
            root.overwrite("bin/new", &link, None, stage.as_file(), &mut syncs)
                .is_err()
        );
        assert!(!temp.path().join("usr/bin/new").exists());
        // Queued syncs beneath the replaced directory fall back to its parent.
        syncs.parent_of("bin/sub/tool");
        root.sync_dirs(&mut syncs, None)?;
        assert!(stage.remove_staged("swap")?);
        assert!(!stage.remove_staged("swap")?);
        Ok(())
    }

    #[test]
    fn exchange_falls_back_to_moving_the_old_object_aside() -> Result<()> {
        // Exchanged in-process, so the fallback is selected explicitly.
        let temp = tempfile::tempdir()?;
        let root = Root::open(temp.path())?;
        fs::write(temp.path().join("config"), "file")?;
        fs::create_dir(temp.path().join("stage"))?;
        let stage = Root::open(&temp.path().join("stage"))?;
        let metadata = fs::metadata(temp.path())?;
        let dir = Node::Dir {
            owner: metadata.uid().to_string(),
            group: metadata.gid().to_string(),
            mode: 0o755,
        };
        root.stage_object(stage.as_file(), "swap", "config", &dir, None)?;
        let (parent, leaf) = root.parent("config")?;
        renameat_with(
            &parent,
            leaf,
            stage.as_file(),
            "old",
            RenameFlags::NOREPLACE,
        )?;
        // The path is absent and the old object waits in staging.
        assert_eq!(root.inspect("config")?, None);
        assert!(matches!(stage.inspect("old")?, Some(Node::File { .. })));
        root.publish_staged("config", stage.as_file(), "swap")?;
        assert_eq!(root.inspect("config")?, Some(dir));
        assert!(stage.remove_staged("old")?);
        Ok(())
    }

    #[test]
    fn removing_a_staged_tree_never_follows_its_symlinks() -> Result<()> {
        let temp = tempfile::tempdir()?;
        fs::create_dir_all(temp.path().join("stage/tree/nested"))?;
        fs::create_dir(temp.path().join("outside"))?;
        fs::write(temp.path().join("outside/keep"), "keep")?;
        std::os::unix::fs::symlink(
            temp.path().join("outside"),
            temp.path().join("stage/tree/nested/link"),
        )?;
        let stage = Root::open(&temp.path().join("stage"))?;
        assert!(stage.remove_staged("tree")?);
        assert!(!temp.path().join("stage/tree").exists());
        assert_eq!(
            fs::read_to_string(temp.path().join("outside/keep"))?,
            "keep"
        );
        Ok(())
    }

    #[test]
    fn resumes_directory_repair_after_ownership_change() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = Root::open(temp.path())?;
        let path = temp.path().join("dir");
        fs::create_dir(&path)?;
        let metadata = fs::metadata(&path)?;
        let (uid, gid) = (metadata.uid(), metadata.gid());
        for mode in [0o700, 0o2770, 0o3770] {
            let before = Node::Dir {
                owner: (uid ^ 1).to_string(),
                group: gid.to_string(),
                mode,
            };
            let after = Node::Dir {
                owner: uid.to_string(),
                group: gid.to_string(),
                mode: 0o1777,
            };
            fs::set_permissions(&path, fs::Permissions::from_mode(0o770))?;
            assert!(root.repair_directory("dir", &before, &after).is_err());
            fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
            assert!(root.repair_directory("dir", &before, &after)?);
            assert_eq!(root.inspect("dir")?, Some(after.clone()));
            assert!(!root.repair_directory("dir", &before, &after)?);
        }
        Ok(())
    }
}
