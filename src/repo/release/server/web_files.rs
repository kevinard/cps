//! Files of a served web root, shared by deployments and replicas.
//!
//! Every file and directory a web server reads is made world-readable
//! explicitly, whatever the process umask, because systemd services and
//! signing accounts often run with `UMask=0077`.

use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::Write,
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, PermissionsExt},
    },
    path::Path,
};

use anyhow::{Context, Result};
use rustix::{
    fs::{Mode, OFlags, open},
    io::Errno,
};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::repo::read_limited;

/// Create a new file that every web server can read.
pub(super) fn create_public(path: &Path) -> Result<File> {
    let file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.set_permissions(fs::Permissions::from_mode(0o644))?;
    Ok(file)
}

/// Create a directory that every web server can traverse.
pub(super) fn create_public_dir(path: &Path) -> Result<()> {
    fs::create_dir(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

/// Write a new public file and make it durable.
pub(super) fn write_public(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = create_public(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

/// Copy a file into a new public file and make it durable.
pub(super) fn copy_public(source: &Path, destination: &Path) -> Result<()> {
    let mut output = create_public(destination)?;
    std::io::copy(&mut File::open(source)?, &mut output)?;
    output.sync_all()?;
    Ok(())
}

/// Reuse a served file by hard link, or copy it across filesystems.
pub(super) fn link_or_copy(source: &Path, destination: &Path) -> Result<()> {
    if fs::hard_link(source, destination).is_err() {
        copy_public(source, destination)?;
    }
    Ok(())
}

/// Compare two files without reading either into memory.
pub(super) fn same_contents(left: &Path, right: &Path) -> Result<bool> {
    use std::io::Read;
    let (mut left, mut right) = (File::open(left)?, File::open(right)?);
    let (a, b) = (left.metadata()?, right.metadata()?);
    if (a.dev(), a.ino()) == (b.dev(), b.ino()) {
        return Ok(true);
    }
    if a.len() != b.len() {
        return Ok(false);
    }
    let (mut a, mut b) = (vec![0; 1 << 16], vec![0; 1 << 16]);
    loop {
        let count = left.read(&mut a)?;
        if count == 0 {
            return Ok(right.read(&mut b[..1])? == 0);
        }
        right.read_exact(&mut b[..count])?;
        if a[..count] != b[..count] {
            return Ok(false);
        }
    }
}

/// A small local file, or `None` when it does not exist.
pub(super) fn read_optional(path: &Path, limit: u64) -> Result<Option<Vec<u8>>> {
    match File::open(path) {
        Ok(file) => read_limited(file, limit).map(Some),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Open a regular file of a web root, or `None` if there is none at `path`:
/// another program may have replaced it since it was listed.
pub(super) fn open_served(path: &Path) -> Result<Option<(File, fs::Metadata)>> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = match open(path, flags, Mode::empty()) {
        Ok(file) => File::from(file),
        Err(Errno::NOENT | Errno::LOOP | Errno::NXIO) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let metadata = file.metadata()?;
    Ok(metadata.is_file().then_some((file, metadata)))
}

/// Identifies one file on disk as it was when it was verified: its device,
/// inode, length, and modification and change times in seconds and
/// nanoseconds. Writing to the file changes both times, replacing it changes
/// its inode, and restoring it from a copy changes its change time. So does
/// adding or removing a hard link, so take stamps after the last one.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Stamp(u64, u64, u64, i64, i64, i64, i64);

impl Stamp {
    pub(crate) fn of(metadata: &fs::Metadata) -> Self {
        Self(
            metadata.dev(),
            metadata.ino(),
            metadata.len(),
            metadata.mtime(),
            metadata.mtime_nsec(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        )
    }

    /// Whether both are the same file with the same contents, although hard
    /// links to it may have come and gone.
    fn same_file(&self, other: &Self) -> bool {
        let key = |stamp: &Self| (stamp.0, stamp.1, stamp.2, stamp.3, stamp.4);
        key(self) == key(other)
    }
}

/// The served targets a deployment or replica verified, by file name. Keep
/// the record where the web server cannot write.
#[derive(Default, Deserialize, Serialize)]
pub(crate) struct Verified {
    targets: BTreeMap<String, Stamp>,
}

const VERIFIED_LIMIT: u64 = 256 << 20;

impl Verified {
    /// A missing or unreadable record only means files are hashed again.
    pub(crate) fn read(path: &Path) -> Self {
        read_optional(path, VERIFIED_LIMIT)
            .ok()
            .flatten()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// Whether `name` is the very file verified before, unchanged since.
    pub(super) fn holds(&self, name: &str, metadata: &fs::Metadata) -> bool {
        self.targets.get(name) == Some(&Stamp::of(metadata))
    }

    pub(super) fn contains(&self, name: &str) -> bool {
        self.targets.contains_key(name)
    }

    /// Record files of the served directory `targets`, each with its stamp
    /// from when it was checked, so that the next run checks any that changed
    /// since. Only files that this run hard-linked, in `linked`, may have
    /// another change time by now.
    pub(crate) fn record(
        path: &Path,
        targets: &Path,
        reused: impl IntoIterator<Item = (String, Stamp)>,
        linked: impl IntoIterator<Item = (String, Stamp)>,
    ) -> Result<()> {
        let mut verified = Self {
            targets: reused.into_iter().collect(),
        };
        for (name, checked) in linked {
            let Ok(metadata) = targets.join(&name).symlink_metadata() else {
                continue;
            };
            let stamp = Stamp::of(&metadata);
            if stamp.same_file(&checked) {
                verified.targets.insert(name, stamp);
            }
        }
        let directory = path.parent().context("missing record directory")?;
        let mut temp = tempfile::NamedTempFile::new_in(directory)?;
        temp.write_all(&serde_json::to_vec(&verified)?)?;
        temp.as_file().sync_all()?;
        temp.persist(path)?;
        Ok(())
    }
}

/// A `file:` URL for an open directory. The TUF file transport does not
/// decode URLs, so directories are named through their descriptor instead of
/// a path that may need escaping. Keep `directory` open while it is used.
pub(super) fn fd_url(directory: &File) -> Result<Url> {
    Ok(Url::parse(&format!(
        "file:///proc/self/fd/{}/",
        directory.as_raw_fd()
    ))?)
}
