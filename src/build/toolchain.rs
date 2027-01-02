//! Materialize a resolved toolchain as the root directory of build sandboxes.
//!
//! A toolchain has tens of thousands of files, and creating, removing and
//! flushing them takes longer than many builds. With a cache directory, CPS
//! keeps a few trees between builds and changes only what differs from the
//! closest one. Every build sees the tree that a fresh one would be.
//!
//! Payloads are verified when they enter a tree. A later build trusts them if
//! the inode and change time of every path are still those recorded after the
//! last update. Programs cannot set a change time, and since Linux 6.13 a write
//! gets a new one even in the clock tick of that update. New contents are
//! flushed to disk before they are recorded, and trusted until the next boot.

use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Seek, Write},
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{AtFlags, FlockOperation, flock, statat, syncfs, utimensat};
use serde::{Deserialize, Serialize};

use super::{MOUNTS, ResolvedToolchain, build_times, packaged_payload, sandbox::remove_tree};
use crate::{
    image::root::Root,
    model::{Node, copy_and_digest},
    parallel,
    repo::release::{copy_compressed_payload, pack_cache::PayloadStore},
};

/// Trees to keep for builds that do not run at the same time. Building the
/// whole Canopa catalog in order, four trees avoid 85% of the file changes,
/// one tree 70%, and eight trees 88%.
const TREES: usize = 4;

/// The mount destination of the build script, which must exist before the root
/// is mounted read-only.
const SCRIPT: &str = "recipe/build.sh";

/// What a tree holds at one path.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
enum Entry {
    Dir,
    File {
        sha256: String,
        size: u64,
        executable: bool,
    },
    Symlink(String),
    /// A link to another path of the tree and what that path holds.
    Hardlink(String, Box<Entry>),
    /// The mount destination of a file.
    Empty,
}

/// Identifies the state of an inode: any change to its data, metadata or, for
/// a directory, its entries sets a new change time.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
struct Stamp {
    inode: u64,
    changed: (i64, i64),
}

type Entries = BTreeMap<String, Entry>;

/// The recorded state of a complete tree.
#[derive(Deserialize, Serialize)]
struct Index {
    boot: String,
    epoch: u32,
    entries: Entries,
    /// The stamp of the root directory, then of each entry in order.
    stamps: Vec<Stamp>,
}

/// A toolchain root. A cached one stays locked until this is dropped.
pub(super) struct ToolchainTree {
    path: PathBuf,
    _lock: Option<File>,
}

impl ToolchainTree {
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Materialize `toolchain` in `work`, or in a tree of `cache` if given.
    /// Every path gets the time `epoch`.
    pub(super) fn prepare(
        toolchain: &ResolvedToolchain,
        work: &Path,
        cache: Option<&Path>,
        epoch: u32,
    ) -> Result<Self> {
        let wanted = entries(toolchain)?;
        let Some(cache) = cache else {
            let path = work.join("toolchain");
            create_dir(&path)?;
            update(toolchain, &path, &Entries::new(), &wanted)?;
            set_times(&path, &Entries::new(), &wanted, epoch)?;
            return Ok(Self { path, _lock: None });
        };
        let slot = Slot::choose(cache, &wanted)
            .with_context(|| format!("opening the toolchain cache {}", cache.display()))?;
        slot.prepare(toolchain, wanted, epoch)
            .with_context(|| format!("updating {}", slot.directory.display()))?;
        Ok(Self {
            path: slot.root(),
            _lock: Some(slot.lock),
        })
    }
}

/// A locked directory of the cache: a tree and its index. The index is absent
/// while the tree changes.
struct Slot {
    directory: PathBuf,
    lock: File,
    index: Option<Index>,
}

impl Slot {
    /// Lock the free slot whose tree is closest to `wanted`, or a new slot.
    fn choose(cache: &Path, wanted: &Entries) -> Result<Self> {
        fs::create_dir_all(cache)?;
        // One build chooses at a time, so that it sees which slots are free.
        let _choosing = lock(&cache.join("lock"), FlockOperation::LockExclusive)?;
        let boot = boot_id()?;
        let mut count = 0;
        let mut free = Vec::new();
        let mut unused = None;
        for number in 0.. {
            // The name keeps CPS from reusing a directory that it did not create.
            let directory = cache.join(format!("toolchain-{number}"));
            if !directory.try_exists()? {
                unused = Some(directory);
                break;
            }
            count += 1;
            if let Some(lock) = lock(
                &directory.join("lock"),
                FlockOperation::NonBlockingLockExclusive,
            )? {
                free.push((directory, lock));
            }
        }
        let indexes = parallel::map(&free, |(directory, _)| {
            // A missing or unreadable index means that the tree is incomplete.
            let index = fs::read(directory.join("index"))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Index>(&bytes).ok())
                .filter(|index| index.boot == boot);
            let same = index.as_ref().map_or(0, |index| {
                index
                    .entries
                    .iter()
                    .filter(|(path, entry)| wanted.get(*path) == Some(entry))
                    .count()
            });
            let changes = index
                .as_ref()
                .map(|index| index.entries.len() + wanted.len() - 2 * same);
            Ok((index, changes))
        })?;
        let mut slots: Vec<_> = free
            .into_iter()
            .zip(indexes)
            .map(|((directory, lock), (index, changes))| {
                let slot = Self {
                    directory,
                    lock,
                    index,
                };
                (changes.unwrap_or(usize::MAX), slot)
            })
            .collect();
        slots.sort_by_key(|(changes, _)| *changes);
        // Start another tree instead of turning one into a very different one.
        let close = slots
            .first()
            .is_some_and(|(changes, _)| *changes <= wanted.len() / 4);
        if !close && slots.last().is_some_and(|(_, slot)| slot.index.is_none()) {
            slots.reverse();
        } else if !close
            && (slots.is_empty() || count < TREES)
            && let Some(directory) = unused
        {
            fs::create_dir(&directory)?;
            let lock = lock(
                &directory.join("lock"),
                FlockOperation::NonBlockingLockExclusive,
            )?
            .context("another program locked a new cache slot")?;
            return Ok(Self {
                directory,
                lock,
                index: None,
            });
        }
        let (_, slot) = slots.into_iter().next().context("no free cache slot")?;
        Ok(slot)
    }

    fn root(&self) -> PathBuf {
        self.directory.join("root")
    }

    /// Make the tree hold exactly `wanted`.
    fn prepare(&self, toolchain: &ResolvedToolchain, wanted: Entries, epoch: u32) -> Result<()> {
        let root = self.root();
        let path = self.directory.join("index");
        let intact = match &self.index {
            Some(index) => stamps(&root, &index.entries).is_ok_and(|now| now == index.stamps),
            None => false,
        };
        let previous = self.index.as_ref().filter(|_| intact);
        if previous.is_some_and(|index| index.epoch == epoch && index.entries == wanted) {
            return Ok(());
        }
        if path.try_exists()? {
            fs::remove_file(&path)?;
        }
        if previous.is_none() {
            if root.is_symlink() || root.try_exists()? {
                remove_tree(&root)?;
            }
            create_dir(&root)?;
        }
        // Opened first, to learn of any failed write since.
        let filesystem = File::open(&root)?;
        let none = Entries::new();
        let wrote = update(
            toolchain,
            &root,
            previous.map_or(&none, |index| &index.entries),
            &wanted,
        )?;
        // A later build must not trust contents that could not be written back.
        if wrote {
            syncfs(&filesystem).context("flushing the toolchain to disk")?;
        }
        let timed = previous
            .filter(|index| index.epoch == epoch)
            .map_or(&none, |index| &index.entries);
        set_times(&root, timed, &wanted, epoch)?;
        let index = Index {
            boot: boot_id()?,
            epoch,
            stamps: stamps(&root, &wanted)?,
            entries: wanted,
        };
        let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
        let mut writer = io::BufWriter::new(&mut file);
        serde_json::to_writer(&mut writer, &index)?;
        writer.flush()?;
        drop(writer);
        file.persist(&path)?;
        Ok(())
    }
}

fn lock(path: &Path, operation: FlockOperation) -> Result<Option<File>> {
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    match flock(&file, operation) {
        Ok(()) => Ok(Some(file)),
        Err(rustix::io::Errno::WOULDBLOCK) => Ok(None),
        Err(error) => Err(error).with_context(|| format!("locking {}", path.display())),
    }
}

fn boot_id() -> Result<String> {
    fs::read_to_string("/proc/sys/kernel/random/boot_id").context("reading the boot ID")
}

/// The paths of a toolchain root, with the sandbox's mount destinations.
fn entries(toolchain: &ResolvedToolchain) -> Result<Entries> {
    let paths = &toolchain.paths;
    let mut entries = Entries::new();
    for (path, managed) in paths {
        let (top, _) = path.split_once('/').unwrap_or((path, ""));
        if MOUNTS.contains(&top) {
            continue;
        }
        let entry = match &managed.node {
            Node::Hardlink { target } => {
                let node = &paths
                    .get(target)
                    .with_context(|| format!("{path} links to {target}, which is absent"))?
                    .node;
                Entry::Hardlink(target.clone(), Box::new(entry(node)?))
            }
            node => entry(node)?,
        };
        entries.insert(path.clone(), entry);
    }
    for mount in MOUNTS {
        entries.insert((*mount).to_owned(), Entry::Dir);
    }
    entries.insert(SCRIPT.to_owned(), Entry::Empty);
    Ok(entries)
}

fn entry(node: &Node) -> Result<Entry> {
    Ok(match node {
        Node::Dir { .. } => Entry::Dir,
        Node::File {
            mode, sha256, size, ..
        } => Entry::File {
            sha256: sha256.clone(),
            size: *size,
            executable: mode & 0o111 != 0,
        },
        Node::Symlink { target, .. } => Entry::Symlink(target.clone()),
        Node::Hardlink { .. } | Node::Special => bail!("unexpected special file in toolchain"),
    })
}

/// Change the tree at `root` from `previous` to `wanted`. Returns whether that
/// wrote file contents.
fn update(
    toolchain: &ResolvedToolchain,
    root: &Path,
    previous: &Entries,
    wanted: &Entries,
) -> Result<bool> {
    let (directories, files): (Vec<_>, Vec<_>) = previous
        .iter()
        .filter(|(path, entry)| wanted.get(*path) != Some(entry))
        .partition(|(_, entry)| matches!(entry, Entry::Dir));
    parallel::map(&files, |(path, _)| {
        fs::remove_file(root.join(path)).with_context(|| format!("removing {path}"))
    })?;
    for (path, _) in directories.iter().rev() {
        fs::remove_dir(root.join(path)).with_context(|| format!("removing {path}"))?;
    }

    let added = || {
        wanted
            .iter()
            .filter(|(path, entry)| previous.get(*path) != Some(entry))
    };
    let mut files: BTreeMap<&str, Targets<'_>> = BTreeMap::new();
    for (path, entry) in added() {
        let target = root.join(path);
        match entry {
            Entry::Dir => create_dir(&target)?,
            Entry::Symlink(destination) => {
                symlink(destination, &target).with_context(|| format!("creating {path}"))?;
            }
            Entry::Empty => {
                File::create_new(&target).with_context(|| format!("creating {path}"))?;
            }
            Entry::File {
                sha256, executable, ..
            } => {
                let managed = &toolchain.paths[path];
                files
                    .entry(toolchain.file_publisher(managed)?)
                    .or_default()
                    .entry(sha256)
                    .or_insert_with(|| (&managed.node, Vec::new()))
                    .1
                    .push((target, if *executable { 0o555 } else { 0o444 }));
            }
            Entry::Hardlink(..) => {}
        }
    }
    let wrote = !files.is_empty();
    for source in &toolchain.repositories {
        if let Some(targets) = files.remove(source.pin.name.as_str()) {
            write_payloads(&source.repository, &targets).with_context(|| {
                format!("materializing toolchain files from {}", source.pin.name)
            })?;
        }
    }
    ensure!(
        files.is_empty(),
        "toolchain payload has no configured publisher"
    );
    for (path, entry) in added() {
        if let Entry::Hardlink(target, _) = entry {
            fs::hard_link(root.join(target), root.join(path))
                .with_context(|| format!("linking toolchain file {path} to {target}"))?;
        }
    }
    Ok(wrote)
}

fn create_dir(path: &Path) -> Result<()> {
    fs::create_dir(path).with_context(|| format!("creating {}", path.display()))?;
    Ok(fs::set_permissions(
        path,
        fs::Permissions::from_mode(0o755),
    )?)
}

/// The paths and modes to create for each payload digest.
type Targets<'a> = BTreeMap<&'a str, (&'a Node, Vec<(PathBuf, u32)>)>;

/// Write and verify payloads of one repository.
fn write_payloads(repository: &Path, targets: &Targets<'_>) -> Result<()> {
    let create = |path: &Path| {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)
            .with_context(|| format!("creating {}", path.display()))
    };
    // Each payload is written to its first path and copied to the others.
    let first = |hash: &str| create(&targets[hash].1[0].0);
    let finish = |mut payload: File, hash: &str| -> Result<()> {
        let paths = &targets[hash].1;
        for (path, mode) in &paths[1..] {
            let mut copy = create(path)?;
            payload.rewind()?;
            copy_and_digest(&payload, &mut copy, u64::MAX)
                .with_context(|| format!("copying to {}", path.display()))?;
            copy.set_permissions(fs::Permissions::from_mode(*mode))?;
        }
        Ok(payload.set_permissions(fs::Permissions::from_mode(paths[0].1))?)
    };
    let blobs: Vec<(&str, &Node)> = targets
        .iter()
        .map(|(&hash, &(node, _))| (hash, node))
        .collect();
    // A mirror cache can hold payloads as it downloaded them.
    let root = Root::open(repository)?;
    let compressed = parallel::map(&blobs, |&(hash, node)| {
        let Node::File { size, .. } = node else {
            bail!("expected a file payload");
        };
        let Some(source) = packaged_payload(&root, hash)? else {
            return Ok(false);
        };
        let mut file = first(hash)?;
        copy_compressed_payload(source, &mut file, hash, *size)?;
        finish(file, hash)?;
        Ok(true)
    })?;
    let blobs: Vec<_> = blobs
        .into_iter()
        .zip(compressed)
        .filter_map(|(blob, compressed)| (!compressed).then_some(blob))
        .collect();
    PayloadStore::open(repository)?.stage_blobs_into(&blobs, first, |file| file, finish)?;
    Ok(())
}

/// Set the time of every path that `previous` does not hold at this epoch, and
/// of every directory, since changing its entries changed its time.
fn set_times(root: &Path, previous: &Entries, wanted: &Entries, epoch: u32) -> Result<()> {
    let times = build_times(epoch);
    let changed: Vec<_> = wanted
        .iter()
        .filter(|(path, entry)| **entry == Entry::Dir || previous.get(*path) != Some(entry))
        .map(|(path, _)| path.as_str())
        .chain([""])
        .collect();
    let root = open_root(root)?;
    parallel::map(&changed, |path| {
        utimensat(&root, relative(path), &times, AtFlags::SYMLINK_NOFOLLOW)
            .with_context(|| format!("setting the time of {path}"))
    })?;
    Ok(())
}

/// The stamps of the root and of every entry.
fn stamps(root: &Path, entries: &Entries) -> Result<Vec<Stamp>> {
    let root = open_root(root)?;
    let paths: Vec<_> = [""]
        .into_iter()
        .chain(entries.keys().map(String::as_str))
        .collect();
    parallel::map(&paths, |path| {
        let stat = statat(&root, relative(path), AtFlags::SYMLINK_NOFOLLOW)
            .with_context(|| format!("inspecting {path}"))?;
        Ok(Stamp {
            inode: stat.st_ino,
            changed: (stat.st_ctime, stat.st_ctime_nsec as i64),
        })
    })
}

fn open_root(path: &Path) -> Result<File> {
    File::open(path).with_context(|| format!("opening {}", path.display()))
}

/// `path` relative to the root, which itself is the empty path.
fn relative(path: &str) -> &str {
    if path.is_empty() { "." } else { path }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;

    use super::{super::ToolchainRepository, *};
    use crate::{
        image::{Installed, Managed},
        kdl_format::build::PublisherPin,
        model::digest,
        repo::Published,
    };

    const MANIFEST: &str = "schema-version 1 kind=\"package-manifest\"\npackage \"tools/all\" publisher=\"test\" version=\"1.0.0-0\" summary=\"Tools\"\n";

    /// A toolchain of one package whose payloads are in `repo`.
    fn toolchain(repo: &Path, paths: &[(&str, Node)]) -> Result<ResolvedToolchain> {
        Ok(ResolvedToolchain {
            repositories: vec![ToolchainRepository {
                pin: PublisherPin {
                    name: "test".into(),
                    catalog_sha256: String::new(),
                    key_sha256: String::new(),
                },
                repository: repo.to_owned(),
                key: Vec::new(),
                build_trust: None,
            }],
            installed: [(
                "tools/all".to_owned(),
                Installed {
                    published: Published::from_stored(
                        digest(MANIFEST.as_bytes()),
                        MANIFEST.to_owned(),
                    )?,
                    explicit: true,
                },
            )]
            .into(),
            paths: paths
                .iter()
                .map(|(path, node)| {
                    let managed = Managed {
                        node: node.clone(),
                        owners: ["tools/all".to_owned()].into(),
                        preserve: false,
                        implicit: false,
                        original_name: None,
                    };
                    ((*path).to_owned(), managed)
                })
                .collect(),
            absent: Default::default(),
        })
    }

    fn file(repo: &Path, text: &str, mode: u32) -> Result<Node> {
        let sha256 = digest(text.as_bytes());
        fs::create_dir_all(repo.join("blobs"))?;
        fs::write(repo.join("blobs").join(&sha256), text)?;
        Ok(Node::File {
            mode,
            sha256,
            size: text.len() as u64,
            owner: "root".into(),
            group: "root".into(),
            capabilities: None,
        })
    }

    /// Everything that a build can see in a tree.
    fn contents(root: &Path) -> Result<Vec<String>> {
        let mut found = Vec::new();
        let mut pending = vec![root.to_owned()];
        while let Some(path) = pending.pop() {
            let metadata = path.symlink_metadata()?;
            let holds = if metadata.is_dir() {
                for entry in fs::read_dir(&path)? {
                    pending.push(entry?.path());
                }
                String::new()
            } else if metadata.is_symlink() {
                fs::read_link(&path)?.display().to_string()
            } else {
                format!("{} links {}", metadata.nlink(), fs::read_to_string(&path)?)
            };
            found.push(format!(
                "{} {:o} {} {}: {holds}",
                path.strip_prefix(root)?.display(),
                metadata.mode(),
                metadata.mtime(),
                metadata.mtime_nsec(),
            ));
        }
        found.sort();
        Ok(found)
    }

    #[test]
    fn a_cached_tree_equals_a_fresh_one() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (repo, cache) = (temp.path().join("repo"), temp.path().join("cache"));
        let dir = || Node::Dir {
            mode: 0o755,
            owner: "root".into(),
            group: "root".into(),
        };
        let link = |target: &str| Node::Symlink {
            target: target.into(),
            owner: "root".into(),
            group: "root".into(),
        };
        let hardlink = |target: &str| Node::Hardlink {
            target: target.into(),
        };
        let first = toolchain(
            &repo,
            &[
                ("usr", dir()),
                ("usr/bin", dir()),
                ("usr/bin/cc", file(&repo, "cc 1", 0o755)?),
                ("usr/bin/gcc", hardlink("usr/bin/cc")),
                ("usr/bin/sh", file(&repo, "sh", 0o755)?),
                ("usr/lib", dir()),
                ("usr/lib/old", dir()),
                ("usr/lib/old/file", file(&repo, "old", 0o644)?),
                ("usr/lib/was-dir", dir()),
                ("usr/share", link("lib")),
            ],
        )?;
        let second = toolchain(
            &repo,
            &[
                ("usr", dir()),
                ("usr/bin", dir()),
                ("usr/bin/cc", file(&repo, "cc 2", 0o755)?),
                ("usr/bin/gcc", hardlink("usr/bin/cc")),
                ("usr/bin/sh", file(&repo, "sh", 0o755)?),
                ("usr/bin/copy", file(&repo, "sh", 0o644)?),
                ("usr/lib", dir()),
                ("usr/lib/was-dir", link("../bin")),
                ("usr/share", link("bin")),
            ],
        )?;
        let fresh = |toolchain, epoch| -> Result<_> {
            let work = tempfile::tempdir()?;
            contents(ToolchainTree::prepare(toolchain, work.path(), None, epoch)?.path())
        };
        let cached =
            |toolchain, epoch| ToolchainTree::prepare(toolchain, temp.path(), Some(&cache), epoch);

        // One slot goes back and forth, as all but one tree are in use.
        let busy: Vec<_> = (1..TREES)
            .map(|_| cached(&first, 1))
            .collect::<Result<_>>()?;
        let inode = |tree: &ToolchainTree| -> Result<u64> {
            Ok(tree.path().join("usr/bin/sh").metadata()?.ino())
        };
        let tree = cached(&first, 1)?;
        let (slot, kept) = (tree.path().to_owned(), inode(&tree)?);
        drop(tree);
        for (toolchain, epoch) in [(&first, 1), (&second, 1), (&first, 2), (&second, 3)] {
            let tree = cached(toolchain, epoch)?;
            assert_eq!(tree.path(), slot);
            assert_eq!(inode(&tree)?, kept, "the unchanged file was replaced");
            assert_eq!(contents(tree.path())?, fresh(toolchain, epoch)?);
        }

        // A change is found even if the size and times look the same.
        let shell = slot.join("usr/bin/sh");
        fs::set_permissions(&shell, fs::Permissions::from_mode(0o755))?;
        fs::write(&shell, "SH")?;
        fs::set_permissions(&shell, fs::Permissions::from_mode(0o555))?;
        utimensat(
            rustix::fs::CWD,
            &shell,
            &build_times(3),
            AtFlags::SYMLINK_NOFOLLOW,
        )?;
        assert_eq!(contents(cached(&second, 3)?.path())?, fresh(&second, 3)?);
        fs::write(slot.join("usr/lib/added"), "")?;
        assert_eq!(contents(cached(&first, 3)?.path())?, fresh(&first, 3)?);

        // A symlink in place of the tree is replaced, and its target kept.
        let moved = temp.path().join("moved");
        fs::rename(&slot, &moved)?;
        symlink(&moved, &slot)?;
        assert_eq!(contents(cached(&second, 3)?.path())?, fresh(&second, 3)?);
        assert!(!slot.is_symlink() && moved.join("usr/bin/sh").exists());
        assert_eq!(contents(cached(&first, 3)?.path())?, fresh(&first, 3)?);

        // So is a tree that an update left incomplete.
        fs::remove_file(slot.with_file_name("index"))?;
        fs::remove_file(slot.join("usr/bin/sh"))?;
        assert_eq!(contents(cached(&first, 3)?.path())?, fresh(&first, 3)?);

        // A build never waits for a tree that another one uses.
        let last = cached(&first, 3)?;
        assert_ne!(cached(&first, 3)?.path(), last.path());
        drop(busy);
        Ok(())
    }
}
