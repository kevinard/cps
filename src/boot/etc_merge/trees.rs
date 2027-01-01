//! The same merge over three `/etc` trees given as paths, for callers that
//! manage their own roots. No image state or package policy is involved.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use rustix::{
    fs::{AtFlags, FileType, FlockOperation, RenameFlags, flock, renameat_with, statat, syncfs},
    io::Errno,
};
use serde::Serialize;

use super::{
    ETC, EtcMergeReport, Manifest, Policy, Reason, Scan,
    decision::plan,
    tree::{Builder, Source, remove_tree, scan},
};
use crate::image::root::Root;

/// How one side changed a path since the base.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Change {
    Unchanged,
    Added,
    Modified,
    Removed,
}

impl Change {
    fn since(base: &Manifest, side: &Manifest, path: &str) -> Self {
        match (base.entries.get(path), side.entries.get(path)) {
            (before, after) if before == after => Self::Unchanged,
            (None, _) => Self::Added,
            (_, None) => Self::Removed,
            _ => Self::Modified,
        }
    }
}

#[derive(Debug, Eq, PartialEq, Serialize)]
pub(crate) struct TreeConflict {
    pub path: String,
    kind: Reason,
    ours: Change,
    theirs: Change,
}

impl TreeConflict {
    pub(crate) fn describe(&self) -> &'static str {
        self.kind.describe()
    }
}

/// The outcome of [`merge_trees`]. With conflicts, nothing was written, and
/// the other lists are empty.
#[derive(Debug, Default, Eq, PartialEq, Serialize)]
pub(crate) struct TreeMerge {
    /// Paths copied from, or removed as in, the local tree.
    pub applied: Vec<String>,
    /// Account databases merged record by record.
    pub merged: Vec<String>,
    pub conflicts: Vec<TreeConflict>,
}

/// Merge the local changes that `ours` made to `base` into `theirs`, and
/// publish the result as `into`, replacing any directory there.
///
/// The merged tree is built in a scratch directory beside `into` and renamed
/// into place, so `into` is either untouched or fully merged. A conflict
/// leaves it untouched. `into` can be one of the merged trees.
pub(crate) fn merge_trees(
    base: &Path,
    theirs: &Path,
    ours: &Path,
    into: &Path,
) -> Result<TreeMerge> {
    let (parent, name) = destination(into)?;
    let target = parent.join(&name);
    let open = |path: &Path| -> Result<Root> {
        let path = path
            .canonicalize()
            .with_context(|| format!("opening {}", path.display()))?;
        // Replacing `into` removes the tree that was there.
        ensure!(
            path == target || !(path.starts_with(&target) || target.starts_with(&path)),
            "{} and {} are inside one another",
            path.display(),
            target.display()
        );
        Root::open(&path)
    };
    let (base_tree, theirs_tree, ours_tree) = (open(base)?, open(theirs)?, open(ours)?);
    let read = |path: &Path, tree: &Root| -> Result<Scan> {
        let scan =
            scan(Source::Etc(tree), true).with_context(|| format!("reading {}", path.display()))?;
        if let Some(mount) = scan.manifest.opaque.first() {
            anyhow::bail!(
                "{} has a mount point or nested subvolume at {mount}",
                path.display()
            );
        }
        Ok(scan)
    };

    let parent_dir = Root::open(&parent)?;
    flock(
        parent_dir.as_file(),
        FlockOperation::NonBlockingLockExclusive,
    )
    .with_context(|| format!("another merge is writing in {}", parent.display()))?;
    let scratch_name = format!(
        ".{}.cps-etc-merge",
        name.to_str().context("--into has a non-UTF-8 name")?
    );
    // An interrupted run left an unfinished tree or the one it replaced.
    remove_tree(&parent_dir, &scratch_name)?;

    let base_scan = read(base, &base_tree)?.manifest.into_base()?;
    let theirs_scan = read(theirs, &theirs_tree)?;
    let ours_scan = read(ours, &ours_tree)?;
    let policy = Policy {
        paths: &BTreeMap::new(),
        generated: Vec::new(),
        accounts: theirs_tree.accounts(),
    };
    let actions = plan(
        &base_scan,
        &ours_scan.manifest,
        &theirs_scan.manifest,
        &policy,
    )?;
    let scratch = parent_dir.ensure_dir(&scratch_name)?;
    let result = (|| -> Result<TreeMerge> {
        let mut report = EtcMergeReport::default();
        let mut builder = Builder {
            trial: Source::Etc(&theirs_tree),
            running: Source::Etc(&ours_tree),
            replaces_trial: false,
            scratch: &scratch,
            ours: &ours_scan,
            theirs: &theirs_scan.manifest,
            links: BTreeMap::new(),
            dir_owner: {
                let owner = rustix::fs::fstat(scratch.as_file())?;
                (owner.st_uid, owner.st_gid)
            },
            stash_prefix: String::new(),
            report: &mut report,
            conflicts: Vec::new(),
        };
        builder.clone_theirs(&theirs_scan)?;
        // Conflicts that depend on the merged tree appear only here.
        builder.apply(&actions, &policy, 0)?;
        let conflicts = builder.conflicts;
        if !conflicts.is_empty() {
            return Ok(TreeMerge {
                conflicts: conflicts
                    .into_iter()
                    .map(|conflict| TreeConflict {
                        ours: Change::since(&base_scan, &ours_scan.manifest, &conflict.path),
                        theirs: Change::since(&base_scan, &theirs_scan.manifest, &conflict.path),
                        kind: conflict.reason,
                        path: conflict.path,
                    })
                    .collect(),
                ..TreeMerge::default()
            });
        }
        syncfs(scratch.as_file()).context("flushing the merged tree")?;
        let flags = match statat(parent_dir.as_file(), &name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(info) if FileType::from_raw_mode(info.st_mode) == FileType::Directory => {
                RenameFlags::EXCHANGE
            }
            Ok(_) => anyhow::bail!("{} is not a directory", target.display()),
            Err(Errno::NOENT) => RenameFlags::NOREPLACE,
            Err(error) => return Err(error).context("inspecting the merge destination"),
        };
        renameat_with(scratch.as_file(), ETC, parent_dir.as_file(), &name, flags)
            .with_context(|| format!("publishing the merged tree as {}", target.display()))?;
        parent_dir.as_file().sync_all()?;
        Ok(TreeMerge {
            applied: report.applied,
            merged: report.merged,
            conflicts: Vec::new(),
        })
    })();
    // After an exchange this is the tree that the merge replaced.
    let removed = remove_tree(&parent_dir, &scratch_name);
    let merge = result?;
    removed?;
    Ok(merge)
}

/// The resolved directory that holds `into`, and its name there.
fn destination(into: &Path) -> Result<(PathBuf, OsString)> {
    let name = into
        .file_name()
        .with_context(|| format!("{} does not name a directory to write", into.display()))?;
    let parent = match into.parent() {
        Some(parent) if parent != Path::new("") => parent,
        _ => Path::new("."),
    };
    let parent = parent
        .canonicalize()
        .with_context(|| format!("opening {}", parent.display()))?;
    Ok((parent, name.to_owned()))
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::MetadataExt};

    use super::*;

    /// The old factory, new factory and local `/etc` of a zone.
    struct Trees {
        dir: tempfile::TempDir,
    }

    impl Trees {
        fn new(base: &[(&str, &str)]) -> Result<Self> {
            let trees = Self {
                dir: tempfile::tempdir()?,
            };
            for tree in ["base", "theirs", "ours"] {
                trees.write(tree, base)?;
            }
            Ok(trees)
        }

        fn write(&self, tree: &str, files: &[(&str, &str)]) -> Result<()> {
            for (path, text) in files {
                let path = self.path(tree).join(path);
                fs::create_dir_all(path.parent().unwrap())?;
                fs::write(path, text)?;
            }
            Ok(())
        }

        fn path(&self, tree: &str) -> PathBuf {
            self.dir.path().join(tree)
        }

        fn merge(&self, into: &str) -> Result<TreeMerge> {
            let [base, theirs, ours, into] = ["base", "theirs", "ours", into].map(|t| self.path(t));
            merge_trees(&base, &theirs, &ours, &into)
        }

        fn read(&self, path: &str) -> Result<String> {
            Ok(fs::read_to_string(self.path(path))?)
        }

        fn assert_no_scratch(&self) -> Result<()> {
            for entry in fs::read_dir(self.dir.path())? {
                let name = entry?.file_name();
                ensure!(!name.to_string_lossy().starts_with('.'), "left {name:?}");
            }
            Ok(())
        }
    }

    #[test]
    fn local_changes_merge_into_the_new_factory_tree() -> Result<()> {
        let trees = Trees::new(&[
            ("passwd", "root:x:0:0::/root:/bin/sh\n"),
            ("motd", "hello"),
            ("app/app.conf", "1"),
            ("old.conf", "old"),
        ])?;
        trees.write(
            "theirs",
            &[
                (
                    "passwd",
                    "root:x:0:0::/root:/bin/sh\nsysd:x:9:9::/:/bin/false\n",
                ),
                ("app/app.conf", "2"),
            ],
        )?;
        trees.write(
            "ours",
            &[
                (
                    "passwd",
                    "root:x:0:0::/root:/bin/sh\nada:x:1000:1000::/:/bin/sh\n",
                ),
                ("motd", "local"),
                ("site/new.conf", "new"),
            ],
        )?;
        fs::remove_file(trees.path("ours/old.conf"))?;
        // A factory tree can share its files with the rest of its image.
        fs::hard_link(trees.path("theirs/app/app.conf"), trees.path("package"))?;

        for into in ["out", "ours"] {
            let merge = trees.merge(into)?;
            assert_eq!(merge.conflicts, []);
            assert_eq!(merge.merged, ["etc/passwd"]);
            assert_eq!(
                merge.applied,
                ["etc/motd", "etc/old.conf", "etc/site", "etc/site/new.conf"]
            );
            assert_eq!(
                trees.read(&format!("{into}/passwd"))?,
                "root:x:0:0::/root:/bin/sh\nsysd:x:9:9::/:/bin/false\n\
                 ada:x:1000:1000::/:/bin/sh\n"
            );
            assert_eq!(trees.read(&format!("{into}/app/app.conf"))?, "2");
            assert_eq!(trees.read(&format!("{into}/motd"))?, "local");
            assert_eq!(trees.read(&format!("{into}/site/new.conf"))?, "new");
            assert!(!trees.path(into).join("old.conf").exists());
            // Editing the merged tree must not reach the factory's file.
            assert_eq!(
                fs::metadata(trees.path(into).join("app/app.conf"))?.nlink(),
                1
            );
            trees.assert_no_scratch()?;
        }
        Ok(())
    }

    #[test]
    fn conflicts_are_listed_and_leave_the_destination_untouched() -> Result<()> {
        let trees = Trees::new(&[("a.conf", "1"), ("dir/b.conf", "1"), ("gone.conf", "1")])?;
        trees.write("theirs", &[("a.conf", "2"), ("gone.conf", "2")])?;
        fs::remove_dir_all(trees.path("theirs/dir"))?;
        trees.write("ours", &[("a.conf", "3"), ("dir/c.conf", "new")])?;
        fs::remove_file(trees.path("ours/gone.conf"))?;
        trees.write("out", &[("kept", "kept")])?;

        let merge = trees.merge("out")?;
        let conflict = |path: &str, kind, ours, theirs| TreeConflict {
            path: path.into(),
            kind,
            ours,
            theirs,
        };
        assert_eq!(
            merge,
            TreeMerge {
                conflicts: vec![
                    conflict(
                        "etc/a.conf",
                        Reason::BothChanged,
                        Change::Modified,
                        Change::Modified
                    ),
                    conflict(
                        "etc/dir/c.conf",
                        Reason::ParentRemoved,
                        Change::Added,
                        Change::Unchanged
                    ),
                    conflict(
                        "etc/gone.conf",
                        Reason::BothChanged,
                        Change::Removed,
                        Change::Modified
                    ),
                ],
                ..TreeMerge::default()
            }
        );
        assert_eq!(trees.read("out/kept")?, "kept");
        assert_eq!(fs::read_dir(trees.path("out"))?.count(), 1);
        trees.assert_no_scratch()
    }

    #[test]
    fn a_destination_around_a_merged_tree_is_refused() -> Result<()> {
        let trees = Trees::new(&[("a.conf", "1")])?;
        trees.write("out/inner", &[("a.conf", "1")])?;
        let error = merge_trees(
            &trees.path("base"),
            &trees.path("theirs"),
            &trees.path("out/inner"),
            &trees.path("out"),
        )
        .unwrap_err();
        assert!(error.to_string().contains("inside one another"), "{error}");
        assert_eq!(trees.read("out/inner/a.conf")?, "1");
        Ok(())
    }
}
