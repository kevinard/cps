//! What `cps boot rollback` returns to when no environment is named.

use std::path::Path;

use anyhow::{Context, Result};

use super::{
    find_known_good,
    policy::{BootEntry, entry_identity},
};
use crate::boot::backup_source;

/// The environment from before the last change to `current`: the newest
/// backup that a live change to it left, or else its recorded parent, which
/// a staged change left.
///
/// `revision` is the current revision of the root. A backup of that same
/// revision precedes a change that was never applied, so it is skipped.
///
/// A backup that was itself selected has neither until it changes. Undoing
/// then continues from the environment it was taken from, so that repeated
/// rollbacks go back one change at a time.
pub(super) fn undo_target<'a>(
    current: &BootEntry,
    revision: Option<u64>,
    entries: &'a [BootEntry],
) -> Result<&'a BootEntry> {
    let (mut image, _) = entry_identity(&current.id)?;
    let mut parent = current.parent.as_deref();
    let mut source = source(current);
    let mut before = revision;
    loop {
        if let Some(backup) = newest_backup(entries, image, before) {
            return Ok(backup);
        }
        if let Some(parent) = parent {
            return find_known_good(entries, parent)
                .context("the recorded parent is unavailable; see `cps boot list`");
        }
        let (origin, taken_at) = source.context(
            "no boot environment from before the last change is left; select one from \
             `cps boot list` with `cps boot activate ID`",
        )?;
        let origin_entry = entries
            .iter()
            .find(|entry| entry_identity(&entry.id).is_ok_and(|(id, _)| id == origin));
        (image, before) = (origin, Some(taken_at));
        parent = origin_entry.and_then(|entry| entry.parent.as_deref());
        source = origin_entry.and_then(self::source);
    }
}

/// The newest backup of `image`, taken before revision `before` if given.
fn newest_backup<'a>(
    entries: &'a [BootEntry],
    image: &str,
    before: Option<u64>,
) -> Option<&'a BootEntry> {
    entries
        .iter()
        .filter(|entry| entry.tries.is_none())
        .filter_map(|entry| Some((source(entry)?, entry)))
        .filter(|((origin, revision), _)| {
            *origin == image && before.is_none_or(|before| *revision < before)
        })
        .max_by_key(|((_, revision), _)| *revision)
        .map(|(_, entry)| entry)
}

/// The backup of `image` at exactly `revision`.
pub(super) fn backup_of<'a>(
    entries: &'a [BootEntry],
    image: &str,
    revision: u64,
) -> Option<&'a BootEntry> {
    entries
        .iter()
        .find(|entry| source(entry) == Some((image, revision)))
}

/// The image and revision a backup was taken from.
fn source(entry: &BootEntry) -> Option<(&str, u64)> {
    let directory = Path::new(&entry.btrfs.path).parent()?.file_name()?;
    backup_source(directory.to_str()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boot::{backup_directory, btrfs_boot::BtrfsRecord, systemd_boot::policy::BootRoot};

    const A: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const B: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    const C: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
    const D: &str = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";

    fn entry(image: &str, revision: u64, parent: Option<&str>, directory: &str) -> BootEntry {
        let id = format!("cps-{image}-{revision}");
        BootEntry {
            path: format!("{id}.conf").into(),
            id,
            name: None,
            revision,
            tries: None,
            auto_staged: false,
            description: String::new(),
            title: String::new(),
            root: BootRoot::Partition("7adff456-af50-498f-b39a-dcf87cb4a7c1".into()),
            parent: parent.map(str::to_owned),
            btrfs: BtrfsRecord {
                fsid: "11111111-1111-4111-8111-111111111111".into(),
                uuid: "22222222-2222-4222-8222-222222222222".into(),
                subvolid: 256,
                path: format!("@environments/{directory}/root"),
            },
            uki: None,
        }
    }

    fn backup(image: &str, of: &str, revision: u64) -> BootEntry {
        entry(image, revision, None, &backup_directory(of, revision))
    }

    #[test]
    fn rollback_undoes_the_last_live_change_then_the_staged_one() -> Result<()> {
        let base = entry(A, 3, None, "original");
        let current = entry(B, 4, Some(&base.id), "upgrade-plan");
        let entries = [base, current, backup(C, B, 4), backup(D, B, 6)];
        let current = &entries[1];
        let target =
            |revision| Ok::<_, anyhow::Error>(&undo_target(current, revision, &entries)?.id);
        assert_eq!(*target(Some(7))?, entries[3].id);
        // The change that the newest backup precedes was never applied.
        assert_eq!(*target(Some(6))?, entries[2].id);
        // No live change yet: the staged upgrade is the last one.
        assert_eq!(*target(Some(4))?, entries[0].id);
        // An unreadable root may have changed, so its newest backup is used.
        assert_eq!(*target(None)?, entries[3].id);
        Ok(())
    }

    #[test]
    fn repeated_rollbacks_go_back_one_change_at_a_time() -> Result<()> {
        let base = entry(A, 3, None, "original");
        let current = entry(B, 4, Some(&base.id), "upgrade-plan");
        let entries = [base, current, backup(C, B, 4), backup(D, B, 6)];
        assert_eq!(
            undo_target(&entries[3], Some(6), &entries)?.id,
            entries[2].id
        );
        assert_eq!(
            undo_target(&entries[2], Some(4), &entries)?.id,
            entries[0].id
        );
        let error = undo_target(&entries[0], Some(3), &entries).unwrap_err();
        assert!(
            error.to_string().contains("cps boot activate ID"),
            "{error}"
        );
        // The root that a backup was taken from may be gone.
        let left = [backup(C, B, 4), backup(D, B, 6)];
        assert_eq!(undo_target(&left[1], Some(6), &left)?.id, left[0].id);
        assert!(undo_target(&left[0], Some(4), &left).is_err());
        Ok(())
    }
}
