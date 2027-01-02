use std::{collections::BTreeSet, fs::File, path::Path};

use anyhow::{Context, Result};
use rustix::{
    fs::{Mode, OFlags, Timestamps, fchmod, futimens, mkdirat, openat},
    io::Errno,
};

use crate::{image::root::Root, model::validate_path};

/// Create files beneath an opened build directory and normalize directory
/// timestamps after all of its children have been written.
pub(super) struct StagedTree {
    root: Root,
    directories: BTreeSet<String>,
    times: Timestamps,
}

impl StagedTree {
    pub(super) fn open(path: &Path, epoch: u32) -> Result<Self> {
        Ok(Self {
            root: Root::open(path)?,
            directories: BTreeSet::new(),
            times: super::build_times(epoch),
        })
    }

    pub(super) fn create(&mut self, path: &str) -> Result<File> {
        self.create_parents(path)?;
        self.create_file(path)
    }

    /// Create the directories above `path`.
    pub(super) fn create_parents(&mut self, path: &str) -> Result<()> {
        validate_path(path)?;
        if path
            .rsplit_once('/')
            .is_none_or(|(parent, _)| self.directories.contains(parent))
        {
            return Ok(());
        }
        let mut start = 0;
        let mut parent = None;
        for (slash, _) in path.match_indices('/') {
            let name = &path[start..slash];
            let directory = &path[..slash];
            if !self.directories.contains(directory) {
                let from = parent.as_ref().unwrap_or_else(|| self.root.as_file());
                match mkdirat(from, name, Mode::RWXU) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(error) => {
                        return Err(error)
                            .with_context(|| format!("creating staging directory {directory}"));
                    }
                }
            }
            parent = Some(self.root.dir(directory)?);
            self.directories.insert(directory.to_owned());
            start = slash + 1;
        }
        Ok(())
    }

    /// Create a file whose directories [`Self::create_parents`] made, so that
    /// threads can fill one tree together.
    pub(super) fn create_file(&self, path: &str) -> Result<File> {
        validate_path(path)?;
        let (parent, name) = match path.rsplit_once('/') {
            Some((parent, name)) => (Some(self.root.dir(parent)?), name),
            None => (None, path),
        };
        openat(
            parent.as_ref().unwrap_or_else(|| self.root.as_file()),
            name,
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map(File::from)
        .with_context(|| format!("creating staged file {path}"))
    }

    pub(super) fn normalize_file(&self, file: &File, mode: u32) -> Result<()> {
        fchmod(file, Mode::from_bits_truncate(mode))?;
        futimens(file, &self.times)?;
        Ok(())
    }

    pub(super) fn finish(self) -> Result<()> {
        for directory in self.directories.iter().rev() {
            self.normalize_file(&self.root.dir(directory)?, 0o755)?;
        }
        self.normalize_file(self.root.as_file(), 0o755)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        io::Write as _,
        os::unix::fs::{MetadataExt, symlink},
    };

    use super::*;

    #[test]
    fn staging_writes_beneath_the_open_directory() -> Result<()> {
        let work = tempfile::tempdir()?;
        let original = work.path().join("stage");
        let moved = work.path().join("moved");
        fs::create_dir(&original)?;
        let mut tree = StagedTree::open(&original, 123)?;
        fs::rename(&original, &moved)?;
        fs::create_dir(&original)?;
        symlink(&original, moved.join("link"))?;
        assert!(tree.create("link/escaped").is_err());
        let mut file = tree.create("nested/file")?;
        file.write_all(b"payload")?;
        tree.normalize_file(&file, 0o444)?;
        tree.finish()?;
        assert_eq!(fs::read(moved.join("nested/file"))?, b"payload");
        assert_eq!(fs::metadata(&moved)?.mtime(), 123);
        assert!(fs::read_dir(original)?.next().is_none());
        Ok(())
    }
}
