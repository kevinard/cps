//! Cancelling a trial that `cps apply --no-select` prepared.
//!
//! A prepared trial is a staged root with no boot entry, so the ESP and the
//! next boot never see it. Cancelling deletes that root. If a selection of
//! it was interrupted, the root may already carry its registration mark,
//! boot artifacts, or an unselected entry; cancelling removes exactly those,
//! and refuses once the trial is selected or running.

use std::path::Path;

use anyhow::{Context, Result, ensure};
use rustix::fs::{FlockOperation, flock};

use super::{BootEntry, EspSession, Inventory, destroy, prune, require_readable, same_root};
use crate::{
    boot::{
        btrfs_boot::{BtrfsVolume, registration},
        entry_id,
    },
    image::{Image, root::Root},
};

/// Remove the trial prepared in `output` (its `root` subvolume), and return
/// its boot entry ID, or `None` when no root is there. A retry after an
/// interruption finishes the removal.
pub(crate) fn cancel_prepared_trial(
    esp: &Path,
    volume_path: &Path,
    output: &Path,
) -> Result<Option<String>> {
    let volume = BtrfsVolume::open(volume_path)?;
    let path = output.join("root");
    let esp = std::fs::canonicalize(esp).context("opening the EFI system partition")?;
    let (id, retiring, attempts_left) = {
        let session = EspSession::lock(&esp, FlockOperation::LockExclusive)?;
        let Inventory {
            policy,
            entries,
            invalid,
            ..
        } = session.inventory(false)?;
        // An unreadable entry might boot the root being removed.
        require_readable(&invalid)?;
        let retiring = destroy::pending(&esp)?;
        if !path.try_exists()? {
            // An interrupted removal may have deleted the root but left its
            // entry retiring.
            let relative = volume.relative(&path)?;
            let Some(entry) = retiring
                .iter()
                .find(|entry| volume.has_fsid(&entry.btrfs.fsid) && entry.btrfs.path == relative)
            else {
                return Ok(None);
            };
            (entry.id.clone(), true, false)
        } else {
            let root = Root::open(&path)?;
            let record = volume.record(&root, &path)?;
            ensure!(
                !same_root(&root, &Root::open(Path::new("/"))?)?,
                "the prepared trial is the running root"
            );
            let entry = entries
                .iter()
                .map(|entry| (entry, false))
                .chain(retiring.iter().map(|entry| (entry, true)))
                .find(|(entry, _)| {
                    volume.has_fsid(&entry.btrfs.fsid) && entry.btrfs.same_subvolume(&record)
                });
            let Some((entry, retiring)) = entry else {
                let id = remove_unregistered(&esp, &volume, &path, root, &entries, &retiring)?;
                let _ = std::fs::remove_dir(output);
                return Ok(Some(id));
            };
            // An interrupted selection registered this root.
            let id = entry.id.clone();
            if !retiring {
                ensure!(
                    policy.as_ref().is_none_or(|policy| {
                        policy.default != id
                            && policy.preferred.as_deref() != Some(id.as_str())
                            && policy.selected(&entries).is_none_or(|e| e.id != id)
                    }),
                    "trial {id} is selected for the next boot; cancel it with `cps boot \
                     discard-trial`"
                );
                ensure!(
                    volume.running()?.is_none_or(|(running, _)| running != id),
                    "trial {id} is running; boot its fallback first"
                );
                ensure!(
                    entry.tries.is_some(),
                    "boot environment {id} is no longer a trial; remove it with `cps boot \
                     destroy`"
                );
            }
            (id, retiring, entry.tries.is_some_and(|tries| tries > 0))
        }
    };
    // Retire the unselected entry with the checks of `cps boot destroy`.
    // Both steps take the ESP lock again and repeat their own checks.
    if !retiring && attempts_left {
        prune::exhaust_trial(&esp, &volume, &id, false)?;
    }
    destroy::prune(&esp, volume_path, &id, false, false)?;
    let _ = std::fs::remove_dir(output);
    Ok(Some(id))
}

/// Delete a staged root that no boot entry references, with any boot
/// artifacts an interrupted selection left for it. Runs under the ESP lock.
fn remove_unregistered(
    esp: &Path,
    volume: &BtrfsVolume,
    path: &Path,
    root: Root,
    entries: &[BootEntry],
    retiring: &[BootEntry],
) -> Result<String> {
    let settings = Image::open_query(path)?.settings()?;
    let id = entry_id(&settings.id, settings.boot_revision());
    let record = volume.record(&root, path)?;
    // A live change can hold the image lock for minutes; fail rather than
    // block every boot operation behind the exclusive ESP lock.
    let state = root.open_image_state()?;
    let lock = state.file("lock")?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive)
        .context("the prepared root is busy with another CPS operation")?;
    destroy::check_inactive(&root)?;
    ensure!(
        volume.default_subvolume()? != record.subvolid,
        "the prepared root is the Btrfs filesystem default subvolume (ID {})",
        record.subvolid
    );
    // Selection marks the root before installing its boot files and entry.
    // Those files belong to this root unless another entry has its ID.
    let marked = registration(&root)?;
    let orphaned = marked.is_some_and(|marked| {
        marked == id.as_bytes() && !entries.iter().chain(retiring).any(|entry| entry.id == id)
    });
    let esp_root = Root::open(esp)?;
    if orphaned {
        destroy::check_artifacts(&esp_root, &id)?;
    }
    volume.destroy(&record, &root)?;
    drop(lock);
    if orphaned {
        destroy::remove_artifacts(&esp_root, &id)?;
    }
    Ok(id)
}
