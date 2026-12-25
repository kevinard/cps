mod activate;
pub(super) use activate::{activate, register_backup};
mod destroy;
pub(super) mod handover;
pub(super) mod loader;
mod manage;
pub(super) mod policy;
mod prepared;
mod prune;
mod session;
mod uefi;
mod undo;
pub(crate) use destroy::destroy_btrfs_boot_environment;
pub(crate) use manage::validate_name as validate_environment_name;
pub(crate) use manage::{
    mount_boot_environment, rename_boot_environment, unmount_boot_environment,
};
pub(crate) use prepared::cancel_prepared_trial;
pub(crate) use prune::{
    BootPruneReport, BootRemoval, TrialDiscard, discard_auto_staged_btrfs_trial,
    discard_btrfs_trial, prune_btrfs_boot_environments,
};

use std::{
    fs::{self, File},
    io::{self, Read, Seek},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use self::session::{EspSession, Inventory, Verify};
use anyhow::{Context, Result, bail, ensure};
use rustix::fs::FlockOperation;

use super::{
    btrfs_boot::{BtrfsRecord, BtrfsVolume},
    device::is_fat,
    kernel, uki,
};
use crate::{
    image::{
        Image, State,
        diff::{ImageDiff, diff_open_images},
        history::HistoryEntry,
        root::Root,
    },
    model::{digest, digest_reader, is_uuid, validate_digest},
};

use self::policy::{BootEntry, BootRoot, InvalidEntry, LoaderPolicy, field};

const LINUX_HASH: &str = "# cps-linux-sha256 ";
const INITRD_HASH: &str = "# cps-initrd-sha256 ";
const NO_SELECTION: &str = "loader/loader.conf selects no CPS boot environment; select a \
    known-good environment with `cps boot activate ID`";
/// Free space kept on the ESP beyond the boot files of an activation.
const ESP_MARGIN: u64 = 1024 * 1024;

#[derive(Debug, serde::Serialize)]
pub(crate) struct BootEnvironment {
    pub id: String,
    pub name: Option<String>,
    pub title: String,
    /// Empty when the entry boots by Btrfs filesystem UUID.
    pub root_partuuid: String,
    pub root_uuid: Option<String>,
    pub tries_left: Option<u32>,
    pub auto_staged: bool,
    pub is_default: bool,
    pub is_retiring: bool,
    /// Why the entry cannot be read. CPS never selects an invalid entry.
    pub invalid: Option<String>,
}

/// Refuse a change that must know every boot entry, such as removing a root
/// that an unreadable entry might still boot.
fn require_readable(invalid: &[InvalidEntry]) -> Result<()> {
    if let Some(entry) = invalid.first() {
        bail!(
            "{}; repair or remove it before removing boot environments",
            entry.describe()
        );
    }
    Ok(())
}

/// Explain why `selector` names no usable environment when it is the ID of
/// an unreadable entry.
fn require_valid(invalid: &[InvalidEntry], selector: &str) -> Result<()> {
    if let Some(entry) = invalid.iter().find(|entry| entry.id == selector) {
        bail!(entry.describe());
    }
    Ok(())
}

pub(crate) fn list_boot_environments(esp: &Path) -> Result<Vec<BootEnvironment>> {
    let esp = fs::canonicalize(esp).context("opening the EFI system partition")?;
    let session = EspSession::lock(&esp, FlockOperation::LockShared)?;
    let Inventory {
        policy,
        entries,
        invalid,
        firmware: _firmware,
    } = session.inventory(false)?;
    let selected = policy
        .as_ref()
        .and_then(|policy| policy.selected(&entries))
        .map(|entry| entry.id.clone());
    let mut all: Vec<_> = entries.into_iter().map(|entry| (entry, false)).collect();
    for entry in destroy::pending(&esp)? {
        ensure!(
            !all.iter().any(|(live, _)| live.id == entry.id),
            "duplicate live and retiring boot environment {}",
            entry.id
        );
        all.push((entry, true));
    }
    all.sort_by(|(a, _), (b, _)| (b.revision, &b.id).cmp(&(a.revision, &a.id)));
    let unreadable = invalid.into_iter().map(|entry| BootEnvironment {
        id: entry.id,
        name: None,
        title: entry.path.display().to_string(),
        root_partuuid: String::new(),
        root_uuid: None,
        tries_left: None,
        auto_staged: false,
        is_default: false,
        is_retiring: false,
        invalid: Some(entry.error),
    });
    Ok(all
        .into_iter()
        .map(|(entry, is_retiring)| {
            let auto_staged = entry.is_auto_staged_trial();
            BootEnvironment {
                is_default: selected.as_deref() == Some(&entry.id),
                id: entry.id,
                name: entry.name,
                title: entry.title,
                root_partuuid: entry.root.partuuid().unwrap_or_default().to_owned(),
                root_uuid: match entry.root {
                    BootRoot::Btrfs(uuid) => Some(uuid),
                    BootRoot::Partition(_) => None,
                },
                tries_left: entry.tries,
                auto_staged,
                is_retiring,
                invalid: None,
            }
        })
        .chain(unreadable)
        .collect())
}

/// A UKI boot environment as a TPM verifier sees it: the command line that
/// selects its root and subvolume, its artifacts, and the PCR 11 value each
/// boot phase reaches.
#[derive(Debug, serde::Serialize)]
pub(crate) struct BootMeasurement {
    pub id: String,
    pub name: Option<String>,
    pub revision: u64,
    pub tries_left: Option<u32>,
    pub is_default: bool,
    pub cmdline: String,
    pub subvolid: u64,
    pub uki_sha256: String,
    pub linux_sha256: String,
    pub initrd_sha256: String,
    /// The PEM public key of the signed PCR 11 policy, embedded as `.pcrpkey`.
    pub pcr_public_key: Option<String>,
    /// Whether the UKI carries a PCR 11 policy signature (`.pcrsig`).
    pub pcr_signed: bool,
    pub pcr11: Vec<uki::PhaseValue>,
}

/// Measure every registered UKI environment, newest first. Split
/// environments are not measured by systemd-stub and have no record.
pub(crate) fn boot_measurements(esp: &Path) -> Result<Vec<BootMeasurement>> {
    let esp = fs::canonicalize(esp).context("opening the EFI system partition")?;
    let session = EspSession::lock(&esp, FlockOperation::LockShared)?;
    let Inventory {
        policy, entries, ..
    } = session.inventory(false)?;
    let selected = policy
        .as_ref()
        .and_then(|policy| policy.selected(&entries))
        .map(|entry| entry.id.clone());
    let artifacts = Root::open(&esp)?;
    let mut measurements = entries
        .into_iter()
        .filter_map(|mut entry| Some((entry.uki.take()?, entry)))
        .map(|(uki, entry)| {
            let path = format!("EFI/cps/{}/{}", entry.id, uki::NAME);
            let mut file = artifacts.file(&path)?;
            ensure!(
                digest_reader(&mut file)? == uki.sha256,
                "boot artifact digest mismatch at {path}"
            );
            uki::verify_contents(&mut file, &uki.cmdline, None)?;
            let measurement =
                uki::measure(&mut file).with_context(|| format!("measuring {path}"))?;
            Ok(BootMeasurement {
                is_default: selected.as_deref() == Some(&entry.id),
                id: entry.id,
                name: entry.name,
                revision: entry.revision,
                tries_left: entry.tries,
                cmdline: uki.cmdline,
                subvolid: entry.btrfs.subvolid,
                uki_sha256: uki.sha256,
                linux_sha256: measurement.linux_sha256,
                initrd_sha256: measurement.initrd_sha256,
                pcr_public_key: measurement.pcr_public_key,
                pcr_signed: measurement.pcr_signed,
                pcr11: measurement.pcr11,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    measurements.sort_by(|a, b| (b.revision, &b.id).cmp(&(a.revision, &a.id)));
    Ok(measurements)
}

/// The environment that a rollback selects.
#[derive(Debug)]
pub(crate) struct Rollback {
    pub id: String,
    /// The transactions it undoes, newest first. Only a rollback that names
    /// no environment reports them.
    pub undone: Vec<HistoryEntry>,
}

/// Select environment `id` for the next boot, or without one the environment
/// from before the last change.
pub(super) fn rollback(esp: &Path, id: Option<&str>, volume: &BtrfsVolume) -> Result<Rollback> {
    let esp = fs::canonicalize(esp).context("opening the EFI system partition")?;
    let mut session = EspSession::lock(&esp, FlockOperation::LockExclusive)?;
    let Inventory {
        policy,
        entries,
        invalid,
        firmware,
    } = session.inventory(false)?;
    if let Some(id) = id {
        require_valid(&invalid, id)?;
    }
    ensure!(!entries.is_empty(), "no CPS boot environments registered");
    // An explicit ID can restore a selection after the `default` line was removed.
    let current = match &policy {
        Some(policy) => rollback_source(policy, &entries, firmware.as_ref())?,
        None => {
            ensure!(id.is_some(), NO_SELECTION);
            None
        }
    };
    let (target, before) = match id {
        Some(id) => (find_known_good(&entries, id)?, None),
        None => {
            let current = current.context("no configured default CPS boot environment")?;
            // Rolling back is also the way out of a root that is damaged.
            let before = session
                .open_entry(volume, current, Verify::Identity)
                .and_then(|image| Ok((image.settings()?.revision, image)))
                .inspect_err(|error| {
                    eprintln!(
                        "Warning: could not read what {} changed: {error:#}",
                        current.id
                    );
                })
                .ok();
            let revision = before.as_ref().map(|(revision, _)| *revision);
            let target = undo::undo_target(current, revision, &entries)?;
            (target, before.map(|(_, image)| image))
        }
    };
    verify_fallback_artifacts(&esp, target)?;
    let image = session
        .open_entry(volume, target, Verify::Quick)
        .context("checking the Btrfs rollback root")?;
    let undone = match before {
        Some(before) => before.changes_since(&image).unwrap_or_else(|error| {
            eprintln!("Warning: could not read what the rollback undoes: {error:#}");
            Vec::new()
        }),
        None => Vec::new(),
    };
    // A backup stays read-only until it is selected to boot.
    super::btrfs::make_writable(&image.root)?;
    if let Some(firmware) = firmware {
        firmware.rollback(&esp, &target.id, &entries)?;
    } else {
        LoaderPolicy::pinned(&target.id).write(&esp.join("loader/loader.conf"))?;
    }
    Ok(Rollback {
        id: target.id.clone(),
        undone,
    })
}

pub(super) fn with_registered_images<T>(
    esp: &Path,
    volume: &BtrfsVolume,
    partuuid: Option<&str>,
    action: impl FnOnce(&[(String, Image)]) -> Result<T>,
) -> Result<T> {
    let esp = fs::canonicalize(esp).context("opening the EFI system partition")?;
    let mut session = EspSession::lock(&esp, FlockOperation::LockShared)?;
    let root = volume.boot_root(partuuid)?;
    session.check_device(volume, &root)?;
    let Inventory {
        entries,
        firmware: _firmware,
        ..
    } = session.inventory(false)?;
    let mut images = Vec::new();
    for entry in entries {
        if entry.root != root && !volume.has_fsid(&entry.btrfs.fsid) {
            continue;
        }
        let image = session
            .open_entry(volume, &entry, Verify::Identity)
            .with_context(|| format!("opening registered root {}", entry.id))?;
        images.push((entry.id, image));
    }
    ensure!(
        !images.is_empty(),
        "no registered roots on the configured Btrfs volume"
    );
    action(&images)
}

pub(super) fn preview_btrfs_rollback(
    esp: &Path,
    volume: &BtrfsVolume,
    id: Option<&str>,
    paths: bool,
) -> Result<(Rollback, ImageDiff)> {
    let esp = fs::canonicalize(esp).context("opening the EFI system partition")?;
    let mut session = EspSession::lock(&esp, FlockOperation::LockShared)?;
    let Inventory {
        policy,
        entries,
        invalid,
        firmware,
    } = session.inventory(false)?;
    if let Some(id) = id {
        require_valid(&invalid, id)?;
    }
    let policy = policy.context(NO_SELECTION)?;
    let current = rollback_source(&policy, &entries, firmware.as_ref())?
        .context("no configured default CPS boot environment")?;
    let before = session
        .open_entry(volume, current, Verify::Identity)
        .context("opening the configured default root")?;
    let target = match id {
        Some(id) => find_known_good(&entries, id)?,
        None => undo::undo_target(current, Some(before.settings()?.revision), &entries)?,
    };
    verify_fallback_artifacts(&esp, target)?;
    let after = session
        .open_entry(volume, target, Verify::Full)
        .context("checking the rollback root")?;
    let rollback = Rollback {
        id: target.id.clone(),
        undone: match id {
            Some(_) => Vec::new(),
            None => before.changes_since(&after)?,
        },
    };
    Ok((rollback, diff_open_images(&before, &after, paths)?))
}

fn rollback_source<'a>(
    policy: &LoaderPolicy,
    entries: &'a [BootEntry],
    firmware: Option<&uefi::Firmware>,
) -> Result<Option<&'a BootEntry>> {
    // Firmware has already consumed BootNext while the trial is running.
    // A rollback still starts from it for that boot.
    let trial = firmware
        .map(|fw| fw.running_trial(entries))
        .transpose()?
        .flatten();
    Ok(trial.or_else(|| policy.selected(entries)))
}

fn find_known_good<'a>(entries: &'a [BootEntry], id: &str) -> Result<&'a BootEntry> {
    let entry = manage::find(entries, id)?;
    ensure!(
        entry.tries.is_none(),
        "boot environment {id} is not known-good"
    );
    Ok(entry)
}

/// Rename a boot record within `directory` without replacing anything, and
/// make the rename durable. On VFAT a renamed record's size is durable only
/// with its inode, so the record is synced as well as the directory.
fn rename_record_at(directory: &File, from: &std::ffi::OsStr, to: &std::ffi::OsStr) -> Result<()> {
    use rustix::fs::{Mode, OFlags, RenameFlags, openat, renameat_with};
    renameat_with(directory, from, directory, to, RenameFlags::NOREPLACE)?;
    File::from(openat(
        directory,
        to,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?)
    .sync_all()?;
    directory.sync_all()?;
    Ok(())
}

/// [`rename_record_at`] for two records named by path in `dir`.
fn rename_record(dir: &Path, from: &Path, to: &Path) -> Result<()> {
    rename_record_at(
        &File::open(dir)?,
        record_name(dir, from)?,
        record_name(dir, to)?,
    )
}

fn record_name<'a>(dir: &Path, path: &'a Path) -> Result<&'a std::ffi::OsStr> {
    path.file_name()
        .filter(|_| path.parent() == Some(dir))
        .with_context(|| format!("{} is not a record in {}", path.display(), dir.display()))
}

/// Clean up after an interrupted CPS run before changing the ESP.
///
/// Every CPS writer holds the exclusive ESP lock, so a temporary file that
/// remains once this process holds it belongs to no running operation and
/// is removed. The states that need a decision are not changed here: an
/// entry marked `.cps-destroy` waits for `cps boot destroy`, which every
/// other operation refuses to touch, and a half-blessed direct UEFI trial
/// waits for `cps boot bless`. See the ESP state specification in
/// docs/reference/formats.md.
fn reconcile(esp: &Path) -> Result<()> {
    let mut directories = vec![
        esp.join("loader"),
        esp.join("loader/entries"),
        esp.join("EFI/cps-uefi"),
    ];
    match fs::read_dir(esp.join("EFI/cps")) {
        Ok(artifacts) => {
            for entry in artifacts {
                let entry = entry?;
                if entry.file_type()?.is_dir() {
                    directories.push(entry.path());
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("listing EFI/cps"),
    }
    for directory in directories {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("listing {}", directory.display()));
            }
        };
        let mut removed = false;
        for entry in entries {
            let entry = entry?;
            if entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(policy::TEMP_PREFIX))
                && entry.file_type()?.is_file()
            {
                fs::remove_file(entry.path())?;
                removed = true;
            }
        }
        if removed {
            File::open(&directory)?.sync_all()?;
        }
    }
    Ok(())
}

fn same_root(a: &Root, b: &Root) -> Result<bool> {
    let (a, b) = (a.as_file().metadata()?, b.as_file().metadata()?);
    Ok((a.dev(), a.ino()) == (b.dev(), b.ino()))
}

pub(super) fn bless_uefi(esp: &Path, volume: &BtrfsVolume) -> Result<Option<String>> {
    let esp = fs::canonicalize(esp).context("opening the EFI system partition")?;
    let mut session = EspSession::lock(&esp, FlockOperation::LockExclusive)?;
    let Inventory {
        entries, firmware, ..
    } = session.inventory(true)?;
    let firmware = firmware.context("expected the direct UEFI backend")?;
    let Some(trial) = firmware.running_trial(&entries)? else {
        return Ok(None);
    };
    let parent = find_known_good(
        &entries,
        trial
            .parent
            .as_deref()
            .context("missing UEFI trial fallback")?,
    )?;
    let mut verify = |entry: &BootEntry| -> Result<Image> {
        verify_fallback_artifacts(&esp, entry)?;
        session.open_entry(volume, entry, Verify::Quick)
    };
    let _fallback = verify(parent).context("checking the UEFI fallback")?;
    let image = verify(trial).context("checking the UEFI trial's health")?;
    let running = Root::open(Path::new("/"))?;
    ensure!(
        same_root(&running, &image.root)?,
        "running root differs from the firmware trial"
    );
    crate::systemd::require_boot_health()?;
    firmware.bless(&esp, trial, parent)?;
    Ok(Some(trial.id.clone()))
}

/// Whether a pending auto-staged trial may stand beside an operation on `/`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TrialPolicy {
    /// Refuse when any trial or `BootNext` option is scheduled.
    Strict,
    /// Allow a pending auto-staged trial whose fallback is the running root;
    /// manual trials, unblessed running trials, and unrelated `BootNext`
    /// selections are still refused.
    AllowAutoStaged,
}

/// Choose the known-good entry that must match the running root.
fn running_target<'a>(
    policy: &LoaderPolicy,
    entries: &'a [BootEntry],
    firmware_has_next: bool,
    trial_policy: TrialPolicy,
) -> Result<&'a BootEntry> {
    let selected = policy
        .selected(entries)
        .context("no known-good CPS boot environment is selected")?;
    if selected.tries.is_some() {
        if trial_policy == TrialPolicy::AllowAutoStaged
            && selected.is_auto_staged_trial()
            && selected.tries.is_some_and(|tries| tries > 0)
            && selected.parent.as_deref() == Some(policy.default.as_str())
            && policy.preferred.as_deref() == Some(selected.id.as_str())
        {
            return find_known_good(entries, &policy.default)
                .context("the auto-staged trial's fallback is unavailable");
        }
        bail!(
            "a trial is pending ({}); boot it, or cancel it with `cps boot discard-trial`, \
             before making more package changes",
            selected.id
        );
    }
    ensure!(
        !firmware_has_next,
        "a firmware boot is already scheduled; boot the scheduled trial, or cancel it with \
         `cps boot discard-trial`, before making more package changes"
    );
    Ok(selected)
}

pub(super) fn with_running_environment<T>(
    volume: &BtrfsVolume,
    esp: &Path,
    partuuid: Option<&str>,
    trial_policy: TrialPolicy,
    action: impl FnOnce(Root, &str, u64) -> Result<T>,
) -> Result<T> {
    let esp = fs::canonicalize(esp).context("opening the EFI system partition")?;
    let mut session = EspSession::lock(&esp, FlockOperation::LockShared)?;
    let root = volume.boot_root(partuuid)?;
    session.check_device(volume, &root)?;
    let Inventory {
        policy,
        entries,
        invalid,
        firmware,
    } = session.inventory(false)?;
    let policy = policy.context(NO_SELECTION)?;
    require_valid(&invalid, &policy.default)?;
    if let Some(preferred) = &policy.preferred {
        require_valid(&invalid, preferred)?;
    }
    let selected = running_target(
        &policy,
        &entries,
        firmware.as_ref().is_some_and(uefi::Firmware::has_next),
        trial_policy,
    )?;
    if let (BootRoot::Partition(expected), BootRoot::Partition(selected)) = (&root, &selected.root)
    {
        ensure!(
            selected == expected,
            "the selected root uses a different partition"
        );
    }
    if selected.root != root {
        session.check_device(volume, &selected.root)?;
    }
    let registered = volume.open_registered(&selected.btrfs, &selected.id)?;
    let running = Root::open(Path::new("/"))?;
    ensure!(
        same_root(&registered, &running)?,
        "a different system is selected for the next boot; reboot before changing packages"
    );
    let (id, revision) = policy::entry_identity(&selected.id)?;
    action(running, id, revision)
}

/// A trial selected for the next boot whose fallback is the running root.
pub(crate) struct PendingTrial {
    pub id: String,
    pub parent: String,
    pub root: Root,
    pub auto_staged: bool,
}

/// The trial that the next boot starts in place of the running root, if any.
pub(super) fn pending_trial(
    volume: &BtrfsVolume,
    esp: &Path,
    partuuid: Option<&str>,
) -> Result<Option<PendingTrial>> {
    let esp = fs::canonicalize(esp).context("opening the EFI system partition")?;
    let mut session = EspSession::lock(&esp, FlockOperation::LockShared)?;
    let root = volume.boot_root(partuuid)?;
    session.check_device(volume, &root)?;
    let Some((running, _)) = volume.running()? else {
        return Ok(None);
    };
    let Inventory {
        policy, entries, ..
    } = session.inventory(false)?;
    let Some(trial) = policy
        .as_ref()
        .filter(|policy| policy.default == running)
        .and_then(|policy| policy.selected(&entries))
        .filter(|entry| entry.tries.is_some_and(|tries| tries > 0))
    else {
        return Ok(None);
    };
    if trial.parent.as_deref() != Some(running.as_str()) {
        return Ok(None);
    }
    if trial.root != root {
        session.check_device(volume, &trial.root)?;
    }
    let trial_root = volume.open_registered(&trial.btrfs, &trial.id)?;
    ensure!(
        !same_root(&trial_root, &Root::open(Path::new("/"))?)?,
        "the pending trial is the running root"
    );
    Ok(Some(PendingTrial {
        id: trial.id.clone(),
        parent: running,
        root: trial_root,
        auto_staged: trial.is_auto_staged_trial(),
    }))
}

#[derive(Clone)]
pub(crate) struct Activation {
    /// Boot the root by this GPT partition instead of the Btrfs filesystem UUID.
    pub root_partuuid: Option<String>,
    pub kernel: String,
    pub initrd: Option<String>,
    pub options: String,
    pub tries: u32,
    pub known_good: bool,
    /// Mark a trial as auto-staged so subsequent live changes or newer upgrades may replace it.
    pub auto_staged: bool,
    /// Sign a PCR 11 policy into each UKI with this key.
    pub pcr_key: Option<uki::PcrKey>,
}

impl Activation {
    /// Check the settings that live activation and offline images share.
    pub(super) fn check(&self) -> Result<()> {
        validate_options(&self.options)?;
        ensure!(
            !self
                .options
                .split_ascii_whitespace()
                .any(|arg| matches!(arg.split('=').next(), Some("rootflags" | "rootfstype"))),
            "Btrfs activation supplies rootflags and rootfstype"
        );
        ensure!(
            (1..=99).contains(&self.tries),
            "tries must be between 1 and 99"
        );
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum BootMode {
    Split,
    Uki,
    Uefi,
}

/// The kernel and initramfs that boot one environment, with their digests.
pub(super) struct BootFiles {
    pub kernel: File,
    pub initrd: Option<File>,
    pub linux_sha256: String,
    pub initrd_sha256: Option<String>,
    pub kernel_release: Option<String>,
}

impl BootFiles {
    pub(super) fn open(image: &Image, state: &State, activation: &Activation) -> Result<Self> {
        if let Some(artifacts) = kernel::selected(&state.installed, &state.paths)? {
            ensure!(
                activation.kernel == "boot/vmlinuz" && activation.initrd.is_none(),
                "the image uses kernel-install artifacts; omit --kernel and --initrd"
            );
            let (kernel, initrd) = artifacts.open_prepared(&image.state_dir)?;
            return Ok(Self {
                kernel,
                initrd,
                linux_sha256: artifacts.linux_sha256.clone(),
                initrd_sha256: artifacts.prepared_initrd_sha256(&image.state_dir)?,
                kernel_release: Some(artifacts.kernel.release.clone()),
            });
        }
        let mut kernel = image
            .root
            .file(&activation.kernel)
            .context("opening the environment kernel")?;
        let mut initrd = activation
            .initrd
            .as_deref()
            .map(|path| image.root.file(path))
            .transpose()
            .context("opening the environment initramfs")?;
        Ok(Self {
            linux_sha256: digest_artifact(&mut kernel)?,
            initrd_sha256: initrd.as_mut().map(digest_artifact).transpose()?,
            kernel,
            initrd,
            kernel_release: None,
        })
    }
}

/// The kernel command line that selects a Btrfs root subvolume. A signed
/// UKI also gets `lockdown=integrity` unless `options` names its own
/// `lockdown=` mode: upstream Linux leaves lockdown off under Secure Boot.
fn command_line(root: &BootRoot, record: &BtrfsRecord, options: &str, signed: bool) -> String {
    let mut cmdline = format!(
        "root={} rootwait rootfstype=btrfs rootflags=subvolid={} {options}",
        root.argument(),
        record.subvolid
    );
    if signed
        && !options
            .split_ascii_whitespace()
            .any(|arg| arg.starts_with("lockdown="))
    {
        cmdline = format!("{} lockdown=integrity", cmdline.trim_end());
    }
    cmdline
}

/// Register the first, known-good environment of an offline disk on a
/// detached copy of its ESP, and return the ESP paths written.
pub(super) fn bootstrap_offline(
    esp: &Path,
    id: &str,
    revision: u64,
    record: &BtrfsRecord,
    root: &BootRoot,
    activation: &Activation,
    files: BootFiles,
) -> Result<Vec<String>> {
    let (policy, (entries, invalid)) = policy::inventory(esp)?;
    ensure!(
        entries.is_empty()
            && invalid.is_empty()
            && destroy::pending(esp)?.is_empty()
            && !uefi::present(esp)?,
        "the EFI partition already has CPS boot environments"
    );
    ensure!(
        policy.is_none(),
        "the EFI partition's loader.conf already selects another boot entry"
    );
    let cmdline = command_line(root, record, &activation.options, false);
    let description = Entry {
        id,
        revision,
        parent: None,
        auto_staged: false,
        cmdline: &cmdline,
        btrfs: record,
        linux_sha256: &files.linux_sha256,
        initrd_sha256: files.initrd_sha256.as_deref(),
        uki_sha256: None,
        kernel_release: files.kernel_release.as_deref(),
        backup: false,
    }
    .render();
    let efi = ensure_dir(esp, "EFI")?;
    let artifacts = ensure_dir(&ensure_dir(&efi, "cps")?, id)?;
    let mut written = vec![format!("EFI/cps/{id}/vmlinuz.efi")];
    if files.initrd.is_some() {
        written.push(format!("EFI/cps/{id}/initramfs.img"));
    }
    install_split(
        &artifacts,
        files.kernel,
        &files.linux_sha256,
        files.initrd,
        files.initrd_sha256.as_deref(),
    )?;
    let entries = ensure_dir(&ensure_dir(esp, "loader")?, "entries")?;
    install_text(&entries.join(format!("{id}.conf")), &description)?;
    LoaderPolicy::pinned(id).write(&esp.join("loader/loader.conf"))?;
    written.push(format!("loader/entries/{id}.conf"));
    written.push("loader/loader.conf".into());
    Ok(written)
}

fn install_split(
    artifacts: &Path,
    kernel: File,
    linux_sha256: &str,
    initrd: Option<File>,
    initrd_sha256: Option<&str>,
) -> Result<()> {
    install(&artifacts.join("vmlinuz.efi"), kernel, linux_sha256)?;
    if let Some(initrd) = initrd {
        install(
            &artifacts.join("initramfs.img"),
            initrd,
            initrd_sha256.context("missing initramfs digest")?,
        )?;
    }
    Ok(())
}

/// Fail before writing boot files that would not fit on the ESP.
fn check_esp_space(esp: &Path, id: &str, files: &[(PathBuf, u64)]) -> Result<()> {
    let stat = rustix::fs::statvfs(esp).context("reading EFI system partition free space")?;
    let cluster = stat.f_frsize.max(1);
    let mut needed = ESP_MARGIN;
    for (path, bytes) in files {
        if !path.try_exists()? {
            // Each new file and directory occupies whole clusters.
            needed = needed.saturating_add(bytes.div_ceil(cluster).saturating_add(1) * cluster);
        }
    }
    needed = needed.saturating_add(2 * cluster);
    let available = stat.f_bavail.saturating_mul(stat.f_frsize);
    ensure!(
        available >= needed,
        "insufficient free space on the EFI system partition for {id}: {} available, {} \
         needed for its boot files and a {} margin. Remove old boot environments with \
         `cps boot prune`, or free space on the ESP, then retry",
        super::mib(available),
        super::mib(needed),
        super::mib(ESP_MARGIN),
    );
    Ok(())
}

struct Entry<'a> {
    id: &'a str,
    revision: u64,
    cmdline: &'a str,
    btrfs: &'a BtrfsRecord,
    parent: Option<&'a str>,
    auto_staged: bool,
    linux_sha256: &'a str,
    initrd_sha256: Option<&'a str>,
    uki_sha256: Option<&'a str>,
    kernel_release: Option<&'a str>,
    backup: bool,
}

impl Entry<'_> {
    fn render(&self) -> String {
        let Self {
            id,
            revision,
            cmdline,
            btrfs,
            parent,
            auto_staged,
            linux_sha256,
            initrd_sha256,
            uki_sha256,
            kernel_release,
            backup,
        } = self;
        let name = if *backup { "Canopa backup" } else { "Canopa" };
        let title = match kernel_release {
            Some(release) => format!("{name} ({id}, Linux {release})"),
            None => format!("{name} ({id})"),
        };
        let mut entry = format!(
            "title {title}\nsort-key cps\nversion {revision}\n{}{}\n",
            policy::ENTRY_FORMAT_FIELD,
            policy::ENTRY_FORMAT,
        );
        if uki_sha256.is_some() {
            entry.push_str(&format!("uki /EFI/cps/{id}/{}\n", uki::NAME));
        } else {
            entry.push_str(&format!("linux /EFI/cps/{id}/vmlinuz.efi\n"));
        }
        if let Some(parent) = parent {
            entry.push_str(&format!("# cps-parent {parent}\n"));
        }
        if *auto_staged {
            entry.push_str(&format!("{}true\n", policy::AUTO_STAGED_FIELD));
        }
        if let Some(sha256) = uki_sha256 {
            entry.push_str(&format!("{}{sha256}\n", uki::HASH));
        } else {
            entry.push_str(&format!("{LINUX_HASH}{linux_sha256}\n"));
            if let Some(initrd_sha256) = initrd_sha256 {
                entry.push_str(&format!("initrd /EFI/cps/{id}/initramfs.img\n"));
                entry.push_str(&format!("{INITRD_HASH}{initrd_sha256}\n"));
            }
        }
        entry.push_str(&btrfs.render());
        if uki_sha256.is_some() {
            entry.push_str(&format!("{}{cmdline}\n", uki::CMDLINE));
        } else {
            entry.push_str(&format!("options {cmdline}\n"));
        }
        entry
    }
}

fn verify_fallback_artifacts(esp: &Path, boot: &BootEntry) -> Result<()> {
    let esp = Root::open(esp)?;
    let id = &boot.id;
    if let Some(uki) = &boot.uki {
        let path = format!("EFI/cps/{id}/{}", uki::NAME);
        let mut file = esp
            .file(&path)
            .context("opening the known-good fallback UKI")?;
        ensure!(
            digest_reader(&mut file)? == uki.sha256,
            "boot artifact digest mismatch at {path}"
        );
        return uki::verify_contents(&mut file, &uki.cmdline, None);
    }
    let entry = &boot.description;
    let kernel = format!("EFI/cps/{id}/vmlinuz.efi");
    let mut linux = None;
    let mut initrd = None;
    // systemd-boot recognizes tabs as separators and skips leading whitespace.
    for (key, value) in entry
        .lines()
        .filter_map(|line| line.trim_ascii_start().split_once([' ', '\t']))
    {
        match key {
            "linux" => ensure!(
                linux.replace(value.trim_ascii()).is_none(),
                "duplicate fallback kernel path"
            ),
            "initrd" => ensure!(
                initrd.replace(value.trim_ascii()).is_none(),
                "duplicate fallback initramfs path"
            ),
            "efi" | "uki" | "uki-url" => bail!("unexpected fallback loader type {key}"),
            _ => {}
        }
    }
    ensure!(
        linux.and_then(|path| path.strip_prefix('/')) == Some(kernel.as_str()),
        "unexpected fallback kernel path"
    );
    let linux_sha256 = field(entry, LINUX_HASH)?.context("missing boot kernel digest")?;
    let initrd_sha256 = field(entry, INITRD_HASH)?;
    ensure!(
        initrd_sha256.is_some() == initrd.is_some(),
        "incomplete boot artifact digests in entry {id}"
    );
    verify_artifact(&esp, &kernel, linux_sha256)
        .context("checking the known-good fallback kernel")?;
    if let (Some(path), Some(initrd_sha256)) = (initrd, initrd_sha256) {
        let expected = format!("EFI/cps/{id}/initramfs.img");
        ensure!(
            path.strip_prefix('/') == Some(expected.as_str()),
            "unexpected fallback initramfs path"
        );
        verify_artifact(&esp, &expected, initrd_sha256)
            .context("checking the known-good fallback initramfs")?;
    }
    Ok(())
}

fn verify_artifact(esp: &Root, path: &str, sha256: &str) -> Result<()> {
    validate_digest(sha256)?;
    ensure!(
        digest_reader(esp.file(path)?)? == sha256,
        "boot artifact digest mismatch at {path}"
    );
    Ok(())
}

fn digest_artifact(file: &mut File) -> Result<String> {
    let hash = digest_reader(&mut *file)?;
    file.rewind()?;
    Ok(hash)
}

pub(super) fn canonical_partuuid(value: &str) -> Result<String> {
    ensure!(is_uuid(value), "expected a GPT PARTUUID in UUID form");
    Ok(value.to_ascii_lowercase())
}

fn validate_options(options: &str) -> Result<()> {
    ensure!(
        options.bytes().all(|c| c == b' ' || c.is_ascii_graphic()),
        "invalid boot options"
    );
    ensure!(
        !options.split_ascii_whitespace().any(|arg| arg.contains('"')
            || matches!(arg.split('=').next(), Some("root" | "cps.handover"))),
        "boot options must be unquoted tokens; CPS supplies root= and reserves cps.handover="
    );
    Ok(())
}

fn ensure_dir(parent: &Path, name: &str) -> Result<PathBuf> {
    let path = parent.join(name);
    match fs::create_dir(&path) {
        Ok(()) => File::open(parent)?.sync_all()?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            ensure!(
                fs::symlink_metadata(&path)?.is_dir(),
                "{} is not a directory",
                path.display()
            );
        }
        Err(error) => return Err(error.into()),
    }
    Ok(path)
}

fn read_regular(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(
                metadata.is_file(),
                "{} is not a regular file",
                path.display()
            );
            Ok(Some(fs::read(path)?))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn install_text(path: &Path, text: &str) -> Result<()> {
    install(path, text.as_bytes(), &digest(text.as_bytes()))?;
    Ok(())
}

fn install(path: &Path, bytes: impl Read, sha256: &str) -> Result<bool> {
    install_checked(path, bytes, sha256, |_| Ok(()))
}

fn install_checked(
    path: &Path,
    mut bytes: impl Read,
    sha256: &str,
    verify: impl FnOnce(&Path) -> Result<()>,
) -> Result<bool> {
    let parent = path.parent().context("missing EFI destination directory")?;
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(
                metadata.is_file(),
                "{} is not a regular file",
                path.display()
            );
            let current = File::open(path)?;
            ensure!(
                digest_reader(&current)? == sha256,
                "boot file {} already exists with different contents",
                path.display()
            );
            verify(path)?;
            current.sync_all()?;
            File::open(parent)?.sync_all()?;
            return Ok(false);
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let mut temp = policy::esp_temp(parent)?;
    io::copy(&mut bytes, &mut temp)?;
    temp.as_file_mut().rewind()?;
    ensure!(
        digest_reader(temp.as_file())? == sha256,
        "boot file {} changed while being copied",
        path.display()
    );
    verify(temp.path())?;
    temp.as_file().sync_all()?;
    // VFAT writes a renamed file's size and first cluster with its inode,
    // not with the directory, so sync the file again after the rename.
    temp.persist_noclobber(path)?.sync_all()?;
    File::open(parent)?.sync_all()?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::{
        BootEntry, BtrfsRecord, Entry, LoaderPolicy, NO_SELECTION,
        activate::{check_backup, should_pin_bootstrap_default},
        check_esp_space, digest, install_checked,
        policy::BootRoot,
    };

    fn record(subvolid: u64) -> BtrfsRecord {
        BtrfsRecord {
            fsid: "11111111-1111-4111-8111-111111111111".into(),
            uuid: format!("22222222-2222-4222-8222-{subvolid:012}"),
            subvolid,
            path: format!("@environments/{subvolid}/root"),
        }
    }

    #[test]
    fn signed_ukis_default_to_integrity_lockdown() {
        let root = BootRoot::Partition("3f93dbde-d29d-4c3f-9a3b-3d165490c830".into());
        let record = record(256);
        let base = "root=PARTUUID=3f93dbde-d29d-4c3f-9a3b-3d165490c830 rootwait rootfstype=btrfs rootflags=subvolid=256";
        assert_eq!(
            super::command_line(&root, &record, "rw", false),
            format!("{base} rw")
        );
        assert_eq!(
            super::command_line(&root, &record, "", true),
            format!("{base} lockdown=integrity")
        );
        assert_eq!(
            super::command_line(&root, &record, "rw", true),
            format!("{base} rw lockdown=integrity")
        );
        // An explicit mode, including none, replaces the default.
        for mode in ["none", "confidentiality"] {
            assert_eq!(
                super::command_line(&root, &record, &format!("lockdown={mode}"), true),
                format!("{base} lockdown={mode}")
            );
        }
    }

    fn entry(id: &str, revision: u64, tries: Option<u32>, subvolid: u64) -> BootEntry {
        BootEntry {
            path: format!("{id}.conf").into(),
            id: id.into(),
            name: None,
            revision,
            tries,
            auto_staged: false,
            description: String::new(),
            title: String::new(),
            root: BootRoot::Btrfs("11111111-1111-4111-8111-111111111111".into()),
            parent: None,
            btrfs: record(subvolid),
            uki: None,
        }
    }

    #[test]
    fn backups_never_change_the_next_boot() -> anyhow::Result<()> {
        let running = entry("cps-a47593c2-e985-42d2-92b6-44c7057e1e96-4", 4, None, 256);
        let existing = [running];
        let pinned = LoaderPolicy::pinned(&existing[0].id);
        check_backup(Some(&pinned), &existing, &record(300))?;
        // The backup needs its own subvolume.
        assert!(check_backup(Some(&pinned), &existing, &record(256)).is_err());
        // No backup while a trial waits for the next boot.
        let trial = entry(
            "cps-0f6a2c1e-3b1d-4c9e-8a55-2d0e4c3b9f10-5",
            5,
            Some(2),
            257,
        );
        let with_trial = [
            entry("cps-a47593c2-e985-42d2-92b6-44c7057e1e96-4", 4, None, 256),
            trial,
        ];
        let policy = LoaderPolicy::trial(&existing[0].id, &with_trial[1].id);
        let error = check_backup(Some(&policy), &with_trial, &record(300))
            .unwrap_err()
            .to_string();
        assert!(error.contains("a trial is selected"), "{error}");
        let missing_policy = check_backup(None, &existing, &record(300))
            .unwrap_err()
            .to_string();
        assert_eq!(missing_policy, NO_SELECTION);
        assert!(missing_policy.contains("cps boot activate ID"));
        Ok(())
    }

    #[test]
    fn bootstrap_retry_pins_default_only_when_policy_is_missing() {
        let first = entry("cps-a47593c2-e985-42d2-92b6-44c7057e1e96-4", 4, None, 256);
        let other = entry("cps-0f6a2c1e-3b1d-4c9e-8a55-2d0e4c3b9f10-5", 5, None, 257);
        let id = first.id.clone();
        let pinned = LoaderPolicy::pinned(&id);

        // Fresh bootstrap with no existing entries or policy writes loader.conf.
        assert!(should_pin_bootstrap_default(
            None,
            false,
            false,
            None,
            &[],
            &id
        ));
        // Retrying after the entry was written but before loader.conf also writes it.
        assert!(should_pin_bootstrap_default(
            None,
            false,
            false,
            None,
            std::slice::from_ref(&first),
            &id
        ));
        // Existing loader policy, extra entries, trials, backups, or direct UEFI do not.
        assert!(!should_pin_bootstrap_default(
            None,
            false,
            false,
            Some(&pinned),
            std::slice::from_ref(&first),
            &id
        ));
        assert!(!should_pin_bootstrap_default(
            None,
            false,
            false,
            None,
            &[first, other],
            &id
        ));
        assert!(!should_pin_bootstrap_default(
            Some(&id),
            false,
            false,
            None,
            &[],
            &id
        ));
        assert!(!should_pin_bootstrap_default(
            None,
            true,
            false,
            None,
            &[],
            &id
        ));
        assert!(!should_pin_bootstrap_default(
            None,
            false,
            true,
            None,
            &[],
            &id
        ));
    }

    #[test]
    fn exclusive_esp_locks_remove_interrupted_temporary_files() -> anyhow::Result<()> {
        use std::fs;
        let esp = tempfile::tempdir()?;
        let path = |relative: &str| esp.path().join(relative);
        for directory in ["loader/entries", "EFI/cps/cps-a-1", "EFI/cps-uefi"] {
            fs::create_dir_all(path(directory))?;
        }
        let stale = [
            "loader/.cps-tmp-1a2b3c",
            "loader/entries/.cps-tmp-4d5e6f",
            "EFI/cps/cps-a-1/.cps-tmp-abcdef",
            "EFI/cps-uefi/.cps-tmp-012345",
        ];
        for file in stale {
            fs::write(path(file), "partial")?;
        }
        let kept = ["loader/loader.conf", "EFI/cps/cps-a-1/vmlinuz.efi"];
        for file in kept {
            fs::write(path(file), "kept")?;
        }
        // A shared lock only reads the ESP.
        drop(super::EspSession::lock(
            esp.path(),
            super::FlockOperation::LockShared,
        )?);
        assert!(stale.iter().all(|file| path(file).exists()));
        drop(super::EspSession::lock(
            esp.path(),
            super::FlockOperation::LockExclusive,
        )?);
        assert!(stale.iter().all(|file| !path(file).exists()));
        assert!(kept.iter().all(|file| path(file).exists()));
        Ok(())
    }

    #[test]
    fn backup_entries_are_titled_as_backups() {
        let record = record(256);
        let render = |backup| {
            Entry {
                id: "cps-a47593c2-e985-42d2-92b6-44c7057e1e96-4",
                revision: 4,
                cmdline: "root=UUID=x rw",
                btrfs: &record,
                parent: None,
                auto_staged: false,
                linux_sha256: "a",
                initrd_sha256: None,
                uki_sha256: None,
                kernel_release: Some("6.12.0"),
                backup,
            }
            .render()
        };
        assert!(render(true).starts_with(
            "title Canopa backup (cps-a47593c2-e985-42d2-92b6-44c7057e1e96-4, Linux 6.12.0)\n"
        ));
        assert!(render(false).starts_with("title Canopa (cps-"));
        // A backup is known-good: no fallback and no boot counter.
        assert!(!render(true).contains("# cps-parent"));
    }

    #[test]
    fn esp_space_counts_only_missing_files_and_suggests_pruning() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let existing = dir.path().join("vmlinuz.efi");
        std::fs::write(&existing, b"kernel")?;
        let id = "cps-a47593c2-e985-42d2-92b6-44c7057e1e96-2";
        check_esp_space(dir.path(), id, &[(dir.path().join("initramfs.img"), 4096)])?;
        // A retry reuses the file that is already in place.
        check_esp_space(dir.path(), id, &[(existing, u64::MAX / 2)])?;
        let message = check_esp_space(
            dir.path(),
            id,
            &[(dir.path().join("uki.efi"), u64::MAX / 2)],
        )
        .unwrap_err()
        .to_string();
        assert!(message.contains("insufficient free space on the EFI system partition"));
        assert!(message.contains(id) && message.contains("cps boot prune"));
        Ok(())
    }

    #[test]
    fn rejected_boot_artifact_stays_unpublished() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("uki.efi");
        let bytes = b"fixture UKI";
        let hash = digest(bytes);
        let result = install_checked(&path, bytes.as_slice(), &hash, |candidate| {
            assert_eq!(std::fs::read(candidate)?, bytes);
            anyhow::bail!("signature rejected")
        });
        assert_eq!(result.unwrap_err().to_string(), "signature rejected");
        assert!(!path.exists());
        assert_eq!(std::fs::read_dir(dir.path())?.count(), 0);
        Ok(())
    }

    #[test]
    fn running_target_allows_only_auto_staged_trials_matching_the_default_fallback()
    -> anyhow::Result<()> {
        let base_id = "cps-a47593c2-e985-42d2-92b6-44c7057e1e96-4";
        let other_id = "cps-11111111-1111-4111-8111-111111111111-3";
        let trial_id = "cps-0f6a2c1e-3b1d-4c9e-8a55-2d0e4c3b9f10-5";
        let base = entry(base_id, 4, None, 256);
        let pinned = LoaderPolicy::pinned(base_id);
        let with_trial = LoaderPolicy::trial(base_id, trial_id);

        // Known-good default with no BootNext works under both policies.
        for policy in [
            super::TrialPolicy::Strict,
            super::TrialPolicy::AllowAutoStaged,
        ] {
            let target =
                super::running_target(&pinned, std::slice::from_ref(&base), false, policy)?;
            assert_eq!(target.id, base_id);
            // An unrelated firmware BootNext always blocks.
            assert!(
                super::running_target(&pinned, std::slice::from_ref(&base), true, policy).is_err()
            );
        }

        // A manual trial always blocks.
        let mut manual = entry(trial_id, 5, Some(2), 257);
        manual.parent = Some(base_id.into());
        let manual_entries = [entry(base_id, 4, None, 256), manual];
        for policy in [
            super::TrialPolicy::Strict,
            super::TrialPolicy::AllowAutoStaged,
        ] {
            assert!(super::running_target(&with_trial, &manual_entries, false, policy).is_err());
        }

        // An auto-staged trial whose parent is the default blocks under Strict
        // and yields the known-good default under AllowAutoStaged (both split/UKI
        // and direct UEFI where firmware_has_next is true).
        let mut auto = entry(trial_id, 5, Some(2), 257);
        auto.parent = Some(base_id.into());
        auto.auto_staged = true;
        let auto_entries = [entry(base_id, 4, None, 256), auto];
        assert!(
            super::running_target(
                &with_trial,
                &auto_entries,
                false,
                super::TrialPolicy::Strict
            )
            .is_err()
        );
        for firmware_next in [false, true] {
            let target = super::running_target(
                &with_trial,
                &auto_entries,
                firmware_next,
                super::TrialPolicy::AllowAutoStaged,
            )?;
            assert_eq!(target.id, base_id);
        }

        // An auto-staged trial whose parent differs from default is refused.
        let mut mismatched = entry(trial_id, 5, Some(2), 257);
        mismatched.parent = Some(other_id.into());
        mismatched.auto_staged = true;
        let mismatched_entries = [entry(base_id, 4, None, 256), mismatched];
        assert!(
            super::running_target(
                &with_trial,
                &mismatched_entries,
                false,
                super::TrialPolicy::AllowAutoStaged
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn list_boot_environments_reports_auto_staged_only_for_unblessed_trials() -> anyhow::Result<()>
    {
        use std::fs;
        let esp = tempfile::tempdir()?;
        let entries_dir = esp.path().join("loader/entries");
        fs::create_dir_all(&entries_dir)?;
        let base_id = "cps-a47593c2-e985-42d2-92b6-44c7057e1e96-4";
        let trial_id = "cps-0f6a2c1e-3b1d-4c9e-8a55-2d0e4c3b9f10-5";
        let blessed_id = "cps-5713ac62-4310-4ad4-8272-4825bb09a546-3";
        let render = |id: &str, rev: u64, parent: Option<&str>, auto_staged: bool, subvol: u64| {
            let rec = record(subvol);
            Entry {
                id,
                revision: rev,
                cmdline: &format!(
                    "root=PARTUUID=3f93dbde-d29d-4c3f-9a3b-3d165490c830 rootfstype=btrfs rootflags=subvolid={subvol}"
                ),
                btrfs: &rec,
                parent,
                auto_staged,
                linux_sha256: &"a".repeat(64),
                initrd_sha256: None,
                uki_sha256: None,
                kernel_release: None,
                backup: false,
            }
            .render()
        };
        fs::write(
            entries_dir.join(format!("{blessed_id}.conf")),
            render(blessed_id, 3, Some(base_id), true, 255),
        )?;
        fs::write(
            entries_dir.join(format!("{base_id}.conf")),
            render(base_id, 4, None, false, 256),
        )?;
        fs::write(
            entries_dir.join(format!("{trial_id}+2.conf")),
            render(trial_id, 5, Some(base_id), true, 257),
        )?;
        LoaderPolicy::trial(base_id, trial_id).write(&esp.path().join("loader/loader.conf"))?;
        let envs = super::list_boot_environments(esp.path())?;
        let by_id = |id: &str| envs.iter().find(|e| e.id == id).unwrap();
        assert!(by_id(trial_id).auto_staged);
        assert!(by_id(trial_id).is_default);
        assert_eq!(by_id(trial_id).tries_left, Some(2));
        assert!(!by_id(base_id).auto_staged);
        assert!(!by_id(blessed_id).auto_staged);
        Ok(())
    }

    #[test]
    fn boot_measurements_cover_uki_environments_only() -> anyhow::Result<()> {
        use std::fs;
        let esp = tempfile::tempdir()?;
        let entries = esp.path().join("loader/entries");
        fs::create_dir_all(&entries)?;
        let uki_id = "cps-a47593c2-e985-42d2-92b6-44c7057e1e96-2";
        let split_id = "cps-5713ac62-4310-4ad4-8272-4825bb09a546-1";
        let cmdline = "root=UUID=11111111-1111-4111-8111-111111111111 rootfstype=btrfs rootflags=subvolid=277 rw";
        let uki = super::uki::tests::pe(&[
            (".linux", b"kernel image"),
            (".initrd", b"initramfs image"),
            (".cmdline", cmdline.as_bytes()),
        ]);
        fs::create_dir_all(esp.path().join("EFI/cps").join(uki_id))?;
        fs::write(
            esp.path().join("EFI/cps").join(uki_id).join("uki.efi"),
            &uki,
        )?;
        let record = record(277);
        let render = |id, revision, uki_sha256| {
            Entry {
                id,
                revision,
                cmdline,
                btrfs: &record,
                parent: None,
                auto_staged: false,
                linux_sha256: &"a".repeat(64),
                initrd_sha256: None,
                uki_sha256,
                kernel_release: None,
                backup: false,
            }
            .render()
        };
        let uki_sha256 = digest(&uki);
        fs::write(
            entries.join(format!("{uki_id}.conf")),
            render(uki_id, 2, Some(&uki_sha256)),
        )?;
        fs::write(
            entries.join(format!("{split_id}.conf")),
            render(split_id, 1, None),
        )?;
        LoaderPolicy::pinned(uki_id).write(&esp.path().join("loader/loader.conf"))?;
        let [measurement] = super::boot_measurements(esp.path())?
            .try_into()
            .expect("one UKI environment");
        assert_eq!(measurement.id, uki_id);
        assert!(measurement.is_default && !measurement.pcr_signed);
        assert_eq!(measurement.subvolid, 277);
        assert_eq!(measurement.cmdline, cmdline);
        assert_eq!(measurement.linux_sha256, digest(b"kernel image"));
        assert_eq!(measurement.pcr11.len(), 4);

        fs::write(
            esp.path().join("EFI/cps").join(uki_id).join("uki.efi"),
            b"changed",
        )?;
        let error = super::boot_measurements(esp.path())
            .unwrap_err()
            .to_string();
        assert!(error.contains("digest mismatch"), "{error}");
        Ok(())
    }
}
