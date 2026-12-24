//! Build trees kept for later `cps develop` sessions (`cps build --keep-tree`,
//! `cps develop --restore-tree`).
//!
//! A kept tree is a directory with three entries:
//!
//! - `build/`: the sandbox's `/build` as the recipe script left it.
//! - `build.kdl`: the effective recipe, which pins the toolchain and sources.
//! - `attestation.json`: the builder key's signature over both.
//!
//! What a session builds from the tree may be signed and published, as kernel
//! livepatches are, so the tree is an input like any other: a session starts
//! only from a copy that matches the signature, never from the stored files.

use std::{
    collections::HashMap,
    ffi::OsStr,
    fs::{self, File, Metadata},
    io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{CWD, FileType, RenameFlags, renameat_with};
use sha2::{Digest, Sha256};

use super::{parent, sandbox::WorkTree};
use crate::{
    attestation::{self, ATTESTATION_LIMIT},
    kdl_format::build::RECIPE_LIMIT,
    model::{FileDigest, digest_reader},
    repo::{PublicKey, SigningKey, read_limited},
};

const BUILD: &str = "build";
const RECIPE: &str = "build.kdl";
const ATTESTATION: &str = "attestation.json";

/// The tree of a running build, moved into place once it is signed and
/// removed if the build fails.
pub(super) struct KeptTree<'a> {
    stage: WorkTree,
    destination: &'a Path,
}

impl<'a> KeptTree<'a> {
    /// Check DESTINATION before the build, so that a long one does not fail
    /// at its end. The tree is moved there from the work directory WORK.
    pub(super) fn new(destination: &'a Path, work: &Path) -> Result<Self> {
        match destination.symlink_metadata() {
            Ok(_) => bail!("build tree {} already exists", destination.display()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        let stage = WorkTree::new_in(parent(destination), ".cps-tree-")
            .with_context(|| format!("opening the parent of {}", destination.display()))?;
        ensure!(
            fs::metadata(stage.path())?.dev() == fs::metadata(work)?.dev(),
            "the build tree {} must be on the filesystem of TMPDIR",
            destination.display()
        );
        Ok(Self { stage, destination })
    }

    /// Where the sandbox moves its `/build`.
    pub(super) fn build(&self) -> PathBuf {
        self.stage.path().join(BUILD)
    }

    pub(super) fn finish(self, recipe: &[u8], key: &SigningKey) -> Result<()> {
        let tree = tree_digest(&self.build())
            .with_context(|| format!("hashing the build tree {}", self.destination.display()))?;
        let stage = self.stage.path();
        fs::write(stage.join(RECIPE), recipe)?;
        fs::write(
            stage.join(ATTESTATION),
            attestation::sign_tree(key, recipe, &tree)?,
        )?;
        renameat_with(CWD, stage, CWD, self.destination, RenameFlags::NOREPLACE)
            .with_context(|| format!("creating {}", self.destination.display()))
    }
}

/// A kept tree whose signature is verified, but not yet its files.
pub(super) struct SignedTree {
    build: PathBuf,
    digest: FileDigest,
}

impl SignedTree {
    /// Open the tree in DIR, which BUILDER_KEY must have signed for exactly
    /// the effective RECIPE.
    pub(super) fn open(dir: &Path, builder_key: &PublicKey, recipe: &[u8]) -> Result<Self> {
        let read = |name: &str, limit| {
            let path = dir.join(name);
            File::open(&path)
                .map_err(Into::into)
                .and_then(|file| read_limited(file, limit))
                .with_context(|| format!("reading {}", path.display()))
        };
        ensure!(
            read(RECIPE, RECIPE_LIMIT)? == recipe,
            "the build tree {} was kept from a different recipe, toolchain or set of options",
            dir.display()
        );
        let digest =
            attestation::verify_tree(&read(ATTESTATION, ATTESTATION_LIMIT)?, builder_key, recipe)
                .with_context(|| format!("verifying the build tree {}", dir.display()))?;
        Ok(Self {
            build: dir.join(BUILD),
            digest,
        })
    }

    /// Copy the tree into the empty directory DESTINATION with its timestamps,
    /// so that make sees it as built, and check the copy against the
    /// signature. The stored files can change while they are copied; the
    /// checked copy is what the session uses.
    pub(super) fn copy_to(&self, destination: &Path) -> Result<()> {
        // Exactly what tree_digest covers: no extended attributes or ACLs.
        let status = Command::new("cp")
            .args([
                "-dR",
                "--preserve=mode,timestamps,links",
                "--no-preserve=xattr",
                "--reflink=auto",
                "--",
            ])
            .arg(self.build.join("."))
            .arg(destination)
            .status()
            .context("starting cp")?;
        ensure!(
            status.success(),
            "copying the build tree {} failed with {status}",
            self.build.display()
        );
        ensure!(
            tree_digest(destination)? == self.digest,
            "the build tree {} changed since the build that kept it",
            self.build.display()
        );
        Ok(())
    }
}

/// The SHA-256 of everything that ROOT holds: the path, type, permissions and
/// modification time of each entry, with file contents, symlink targets and
/// which files are hard links to each other. The size is that of all file
/// contents.
fn tree_digest(root: &Path) -> Result<FileDigest> {
    let mut tree = TreeHasher::default();
    tree.visit(root, OsStr::new(""), &fs::symlink_metadata(root)?)?;
    Ok(FileDigest {
        sha256: hex::encode(tree.hasher.finalize()),
        size: tree.size,
    })
}

#[derive(Default)]
struct TreeHasher {
    hasher: Sha256,
    /// The position of the first entry of each file with several links.
    links: HashMap<(u64, u64), u64>,
    entries: u64,
    size: u64,
}

impl TreeHasher {
    /// Hash the entry at PATH, then its children in name order. Each entry
    /// states its number of children, so nesting is unambiguous.
    fn visit(&mut self, path: &Path, name: &OsStr, info: &Metadata) -> Result<()> {
        let entry = self.entries;
        self.entries += 1;
        self.field(name.as_bytes());
        self.field(&info.mode().to_le_bytes());
        self.field(&info.mtime().to_le_bytes());
        self.field(&info.mtime_nsec().to_le_bytes());
        match FileType::from_raw_mode(info.mode()) {
            FileType::Directory => {
                let mut children = fs::read_dir(path)
                    .with_context(|| format!("reading {}", path.display()))?
                    .collect::<io::Result<Vec<_>>>()?;
                children.sort_unstable_by_key(|child| child.file_name());
                self.field(&(children.len() as u64).to_le_bytes());
                for child in children {
                    self.visit(&child.path(), &child.file_name(), &child.metadata()?)?;
                }
            }
            FileType::RegularFile => {
                if info.nlink() > 1 {
                    let first = *self.links.entry((info.dev(), info.ino())).or_insert(entry);
                    if first != entry {
                        self.field(b"link");
                        self.field(&first.to_le_bytes());
                        return Ok(());
                    }
                }
                let contents = File::open(path)
                    .map_err(Into::into)
                    .and_then(digest_reader)
                    .with_context(|| format!("reading {}", path.display()))?;
                self.field(contents.as_bytes());
                self.size += info.len();
            }
            FileType::Symlink => self.field(fs::read_link(path)?.as_os_str().as_bytes()),
            // A FIFO or socket: its type, in the mode, is all it has.
            _ => {}
        }
        Ok(())
    }

    fn field(&mut self, bytes: &[u8]) {
        self.hasher.update((bytes.len() as u64).to_le_bytes());
        self.hasher.update(bytes);
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use rustix::fs::{AtFlags, Timespec, Timestamps, utimensat};

    use super::*;
    use crate::repo::{generate_signing_key, parse_signing_key};

    const RECIPE_TEXT: &[u8] = b"recipe";

    fn new_key() -> Result<SigningKey> {
        parse_signing_key(&generate_signing_key()?)
    }

    fn set_mtime(path: &Path, tv_sec: i64) -> Result<()> {
        let time = Timespec { tv_sec, tv_nsec: 5 };
        let times = Timestamps {
            last_access: time,
            last_modification: time,
        };
        Ok(utimensat(CWD, path, &times, AtFlags::SYMLINK_NOFOLLOW)?)
    }

    #[test]
    fn restores_only_the_signed_tree() -> Result<()> {
        type Change = fn(&Path) -> Result<()>;
        let dir = tempfile::tempdir()?;
        let builder = new_key()?;
        let tree = dir.path().join("tree");
        let store = || -> Result<()> {
            let kept = KeptTree::new(&tree, dir.path())?;
            let build = kept.build();
            fs::create_dir_all(build.join("sub"))?;
            fs::write(build.join("sub/file"), "same")?;
            fs::write(build.join("other"), "same")?;
            fs::hard_link(build.join("other"), build.join("linked"))?;
            symlink("other", build.join("symlink"))?;
            for name in ["sub/file", "other", "symlink", "sub"] {
                set_mtime(&build.join(name), 1_600_000_000)?;
            }
            kept.finish(RECIPE_TEXT, &builder)
        };
        let restore = |recipe: &[u8]| -> Result<()> {
            let copy = tempfile::tempdir_in(dir.path())?;
            SignedTree::open(&tree, builder.public_key(), recipe)?.copy_to(copy.path())
        };

        store()?;
        restore(RECIPE_TEXT)?;
        assert!(restore(b"other recipe").is_err());

        let changes: [Change; 8] = [
            |build| {
                // Contents alone: same size, same timestamps.
                fs::write(build.join("sub/file"), "evil")?;
                set_mtime(&build.join("sub/file"), 1_600_000_000)
            },
            |build| set_mtime(&build.join("sub/file"), 1_700_000_000),
            |build| {
                let mode = fs::Permissions::from_mode(0o755);
                Ok(fs::set_permissions(build.join("sub/file"), mode)?)
            },
            |build| {
                fs::write(build.join("sub/added"), "")?;
                set_mtime(&build.join("sub"), 1_600_000_000)
            },
            |build| {
                fs::remove_file(build.join("sub/file"))?;
                set_mtime(&build.join("sub"), 1_600_000_000)
            },
            |build| {
                fs::remove_file(build.join("symlink"))?;
                symlink("sub", build.join("symlink"))?;
                set_mtime(&build.join("symlink"), 1_600_000_000)
            },
            |build| {
                // The same file, no longer a link to `other`.
                fs::remove_file(build.join("linked"))?;
                fs::write(build.join("linked"), "same")?;
                set_mtime(&build.join("linked"), 1_600_000_000)
            },
            |build| {
                // A tree signed by another key.
                let dir = build.parent().context("no parent")?;
                let forged =
                    attestation::sign_tree(&new_key()?, RECIPE_TEXT, &tree_digest(build)?)?;
                Ok(fs::write(dir.join(ATTESTATION), forged)?)
            },
        ];
        for (index, change) in changes.into_iter().enumerate() {
            fs::remove_dir_all(&tree)?;
            store()?;
            change(&tree.join(BUILD))?;
            assert!(restore(RECIPE_TEXT).is_err(), "accepted change {index}");
        }
        Ok(())
    }
}
