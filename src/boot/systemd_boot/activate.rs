use std::{
    fs::{self, File},
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use rustix::fs::FlockOperation;

use super::{
    Activation, BootEntry, BootFiles, BootMode, BootRoot, BtrfsRecord, BtrfsVolume, Entry,
    EspSession, Inventory, LoaderPolicy, NO_SELECTION, Verify, canonical_partuuid, check_esp_space,
    command_line, ensure_dir, find_known_good, install_checked, install_split, install_text,
    loader, manage, policy, require_valid, same_root, uefi, verify_fallback_artifacts,
};
use crate::{
    boot::{btrfs_boot::mark_registered, check_image_integrity, entry_id, uki, usr_index},
    image::{Image, root::Root},
};

pub(in crate::boot) fn activate(
    root: &Path,
    esp: &Path,
    activation: &Activation,
    volume: &BtrfsVolume,
    mode: BootMode,
) -> Result<String> {
    activate_as(root, esp, activation, volume, mode, false, None)
}

/// Register a read-only backup of the running Btrfs root as a known-good
/// environment without selecting it.
pub(in crate::boot) fn register_backup(
    root: &Path,
    esp: &Path,
    activation: &Activation,
    volume: &BtrfsVolume,
    mode: BootMode,
    name: Option<&str>,
) -> Result<String> {
    activate_as(root, esp, activation, volume, mode, true, name)
}

fn activate_as(
    root: &Path,
    esp: &Path,
    activation: &Activation,
    volume: &BtrfsVolume,
    mode: BootMode,
    backup: bool,
    name: Option<&str>,
) -> Result<String> {
    ensure!(
        backup || name.is_none(),
        "only a known-good backup is named when it is registered"
    );
    ensure!(
        !backup || activation.known_good,
        "a backup is a known-good Btrfs environment"
    );
    ensure!(
        !activation.auto_staged || (!activation.known_good && !backup),
        "only a trial boot environment can be auto-staged"
    );
    let sign_uki = mode != BootMode::Split;
    let direct = mode == BootMode::Uefi;
    ensure!(
        sign_uki || activation.pcr_key.is_none(),
        "signed PCR 11 policies need UKIs; use --uki or --uefi"
    );
    let boot_root = volume.boot_root(activation.root_partuuid.as_deref())?;
    activation.check()?;
    ensure!(
        !direct || activation.tries == 1,
        "direct UEFI trials allow exactly one boot attempt"
    );
    let root = fs::canonicalize(root)?;
    let esp = fs::canonicalize(esp).context("opening the EFI system partition")?;
    ensure!(
        root != Path::new("/")
            && esp != Path::new("/")
            && !esp.starts_with(&root)
            && !root.starts_with(&esp),
        "use separate, inactive image and EFI directories"
    );
    // The ESP lock comes before the image lock (see crate::lock_order).
    let mut session = EspSession::lock(&esp, FlockOperation::LockExclusive)?;
    let image = Image::open_query(&root)?;
    if !activation.known_good {
        image.root.offline_path()?;
    }
    let btrfs = volume.record(&image.root, &root)?;
    if backup {
        // A backup is a snapshot of the running root, which was just checked.
        crate::verify::require_quick(&image)?;
    } else {
        check_image_integrity(&image)?;
    }
    let signer = activation
        .pcr_key
        .as_ref()
        .map(|key| key.signer(&image.root))
        .transpose()?;
    let state = image.state()?;
    let settings = &state.settings;
    let image_id = canonical_partuuid(&settings.id).context("invalid image identity")?;
    let boot_revision = settings.boot_revision();
    let id = entry_id(&image_id, boot_revision);
    let fallback = match (activation.known_good, &settings.boot_parent) {
        (true, None) => None,
        (false, Some(parent)) => {
            let parent_id =
                canonical_partuuid(&parent.id).context("invalid base image identity")?;
            let parent = entry_id(&parent_id, parent.revision);
            policy::check_parent(&parent, &id)
                .context("the staged image does not descend from its recorded base")?;
            Some(parent)
        }
        (true, Some(_)) => bail!("a staged environment must be activated as a counted trial"),
        (false, None) => {
            bail!("stage an upgrade first, or use --known-good to bootstrap the base entry")
        }
    };

    let files = BootFiles::open(&image, &state, activation)?;
    ensure!(
        !matches!(boot_root, BootRoot::Btrfs(_)) || files.initrd.is_some(),
        "booting by Btrfs filesystem UUID requires an initramfs"
    );
    ensure!(
        !sign_uki || files.initrd.is_some(),
        "UKI activation requires an initramfs"
    );
    session.check_device(volume, &boot_root)?;
    ensure!(
        direct || !uefi::present(&esp)?,
        "this ESP uses direct UEFI boot; use --uefi or configure uefi=#true"
    );
    let Inventory {
        policy,
        entries: existing,
        invalid,
        firmware,
    } = session.inventory(direct)?;
    // Writing this environment's entry would leave two files that claim it.
    require_valid(&invalid, &id)?;
    if let Some(firmware) = &firmware {
        firmware.check_next(&existing, false)?;
        if activation.known_good && !backup {
            let running = Root::open(Path::new("/"))?;
            ensure!(
                same_root(&running, &image.root)?,
                "bootstrap direct UEFI boot from the running root"
            );
        }
    }
    let retiring = super::destroy::pending(&esp)?;
    ensure!(
        !retiring.iter().any(|entry| entry.id == id),
        "this boot environment is retiring; finish it with `cps boot destroy`"
    );
    let existing_entry = existing.iter().find(|entry| entry.id == id);
    if let Some(name) = name {
        manage::require_unused_name(existing.iter().chain(&retiring), name, &id)?;
    }
    if let Some(entry) = existing_entry {
        ensure!(
            sign_uki == entry.uki.is_some(),
            "this environment already has a different boot artifact type"
        );
    }
    let mut cmdline = command_line(&boot_root, &btrfs, &activation.options, sign_uki);
    // Only a signature on the command line makes the digest worth checking.
    if sign_uki && let Some(digest) = usr_index::digest(&image.root)? {
        cmdline = format!("{cmdline} {}", usr_index::mount_argument(&digest));
    }
    let artifacts = PreparedArtifacts::prepare(
        &esp,
        &id,
        cmdline,
        files,
        sign_uki,
        existing_entry,
        signer.as_ref(),
    )?;

    let mut description = Entry {
        id: &id,
        revision: boot_revision,
        parent: fallback.as_deref(),
        auto_staged: activation.auto_staged,
        cmdline: &artifacts.cmdline,
        btrfs: &btrfs,
        linux_sha256: &artifacts.files.linux_sha256,
        initrd_sha256: artifacts.files.initrd_sha256.as_deref(),
        uki_sha256: artifacts.uki.as_ref().map(|(_, hash)| hash.as_str()),
        kernel_release: artifacts.files.kernel_release.as_deref(),
        backup,
    }
    .render();
    if let Some(firmware) = &firmware
        && fallback.is_some()
    {
        description.push_str(&format!(
            "{}{}\n",
            uefi::ARMED,
            firmware.armed_boot(existing_entry)?
        ));
    }
    if let Some(name) = name.or_else(|| existing_entry.and_then(|entry| entry.name.as_deref())) {
        description = manage::named_description(&description, name);
    }
    ensure!(
        description.len() <= policy::MAX_ENTRY_BYTES,
        "boot entry exceeds 64 KiB"
    );
    if let Some(entry) = existing_entry {
        ensure!(
            !activation.known_good || entry.tries.is_none(),
            "the registered boot environment is a trial"
        );
        ensure!(
            entry.tries != Some(0)
                || firmware
                    .as_ref()
                    .map(|fw| fw.can_arm(entry))
                    .transpose()?
                    .unwrap_or(false),
            "boot attempts are exhausted; remove the failed trial with \
             `cps boot discard-trial`, then stage again"
        );
        ensure!(
            entry.description == description,
            "this environment already has a different boot entry"
        );
    }
    let select_trial = fallback.is_some()
        && existing_entry.is_none_or(|entry| entry.tries.is_some())
        && !policy
            .as_ref()
            .and_then(|policy| policy.selected(&existing))
            .is_some_and(|entry| entry.id == id);
    // CPS names every systemd-boot selection in `default` and `preferred`,
    // and only systemd-boot 262 or newer reads `preferred`.
    if firmware.is_none() {
        loader::require_preferred(&esp)?;
    }
    let prefer_trial = firmware.is_none() && select_trial;
    let mut _fallback_lock = None;
    if let Some(fallback) = fallback.as_deref().filter(|_| select_trial) {
        let base = find_known_good(&existing, fallback)
            .context("the base must have a known-good boot entry")?;
        ensure!(
            policy
                .as_ref()
                .and_then(|policy| policy.selected(&existing))
                .is_some_and(|entry| entry.id == fallback),
            "select the known-good base environment {fallback} before activating its upgrade"
        );
        ensure!(
            sign_uki == base.uki.is_some(),
            "the known-good fallback must use the same boot artifact type as its trial"
        );
        verify_fallback_artifacts(&esp, base)?;
        let parent = session
            .open_entry(volume, base, Verify::Quick)
            .context("checking the Btrfs fallback root")?;
        ensure!(
            parent.settings()?.revision
                == settings
                    .boot_parent
                    .as_ref()
                    .context("missing boot parent")?
                    .image_revision(),
            "the base changed after staging; prepare a new upgrade"
        );
        _fallback_lock = Some(parent);
        ensure!(
            !existing.iter().any(|entry| entry.id != id
                && if entry.btrfs.fsid == btrfs.fsid {
                    entry.btrfs.same_subvolume(&btrfs)
                } else {
                    entry.root == boot_root
                }),
            "each environment requires a distinct Btrfs subvolume"
        );
    } else if backup && existing_entry.is_none() {
        check_backup(policy.as_ref(), &existing, &btrfs)?;
    } else if existing_entry.is_none() {
        ensure!(
            existing.is_empty(),
            "--known-good is only used to bootstrap the first environment"
        );
        ensure!(
            policy.is_none(),
            "EFI partition is already configured for another boot environment"
        );
    }

    let new_entry = existing_entry.is_none();
    artifacts.check_space(&esp, &id, new_entry.then_some(description.len() as u64))?;
    if !sign_uki {
        mark_registered(&image.root, &id)?;
    }
    let efi = ensure_dir(&esp, "EFI")?;
    let entries = if direct {
        ensure_dir(&efi, "cps-uefi")?
    } else {
        ensure_dir(&ensure_dir(&esp, "loader")?, "entries")?
    };
    let config_path = esp.join("loader/loader.conf");
    let directory = ensure_dir(&ensure_dir(&efi, "cps")?, &id)?;
    artifacts.install(&esp, &directory, new_entry)?;
    if sign_uki {
        mark_registered(&image.root, &id)?;
    }
    if backup && let Some(firmware) = &firmware {
        firmware.register(&id)?;
    }
    if let Some(entry) = existing_entry {
        File::open(&entry.path)?.sync_all()?;
        File::open(&entries)?.sync_all()?;
    } else {
        let file = match fallback {
            None => format!("{id}.conf"),
            Some(_) => format!("{id}+{}.conf", if direct { 1 } else { activation.tries }),
        };
        install_text(&entries.join(&file), &description)?;
    }
    // The first environment becomes the default once its entry is durable,
    // including when retrying a bootstrap that stopped before loader.conf.
    if should_pin_bootstrap_default(
        fallback.as_deref(),
        direct,
        backup,
        policy.as_ref(),
        &existing,
        &id,
    ) {
        LoaderPolicy::pinned(&id).write(&config_path)?;
    }
    if let Some(firmware) = firmware {
        if !backup && (fallback.is_none() || select_trial) {
            firmware.activate(&id, fallback.is_some())?;
        }
    } else if let Some(fallback) = fallback.as_deref().filter(|_| prefer_trial) {
        // The counted entry and its files are durable before selection.
        LoaderPolicy::trial(fallback, &id).write(&config_path)?;
    }

    Ok(id)
}

/// Whether a bootstrap activation should write `loader/loader.conf` pointing at
/// `id`: either for a brand-new first entry, or when retrying an interrupted
/// bootstrap whose matching entry exists without any loader policy yet.
pub(super) fn should_pin_bootstrap_default(
    fallback: Option<&str>,
    direct: bool,
    backup: bool,
    policy: Option<&LoaderPolicy>,
    existing: &[BootEntry],
    id: &str,
) -> bool {
    fallback.is_none()
        && !direct
        && !backup
        && policy.is_none()
        && existing.iter().all(|entry| entry.id == id)
}

/// Check that a new backup can join `existing` without changing the next
/// boot. The selection names its entries, so a new entry never changes it.
pub(super) fn check_backup(
    policy: Option<&LoaderPolicy>,
    existing: &[BootEntry],
    record: &BtrfsRecord,
) -> Result<()> {
    let policy = policy.context(NO_SELECTION)?;
    let selected = policy.selected(existing).context(NO_SELECTION)?;
    ensure!(
        selected.tries.is_none(),
        "a trial is selected for the next boot; boot it or cancel it before backing up"
    );
    ensure!(
        !existing
            .iter()
            .any(|entry| entry.btrfs.fsid == record.fsid && entry.btrfs.same_subvolume(record)),
        "each environment requires a distinct Btrfs subvolume"
    );
    Ok(())
}

struct PreparedArtifacts {
    files: BootFiles,
    cmdline: String,
    uki: Option<(File, String)>,
}

impl PreparedArtifacts {
    fn prepare(
        esp: &Path,
        id: &str,
        mut cmdline: String,
        mut files: BootFiles,
        sign_uki: bool,
        existing: Option<&BootEntry>,
        signer: Option<&uki::PcrSigner>,
    ) -> Result<Self> {
        let uki = if sign_uki {
            cmdline = cmdline
                .split_ascii_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let registered_digest = existing
                .and_then(|entry| entry.uki.as_ref())
                .map(|uki| uki.sha256.as_str());
            Some(uki::prepare(
                esp,
                id,
                &cmdline,
                (&mut files.kernel, &files.linux_sha256),
                (
                    files.initrd.as_mut().context("missing UKI initramfs")?,
                    files
                        .initrd_sha256
                        .as_deref()
                        .context("missing initramfs digest")?,
                ),
                registered_digest,
                signer,
            )?)
        } else {
            None
        };
        Ok(Self {
            files,
            cmdline,
            uki,
        })
    }

    fn check_space(&self, esp: &Path, id: &str, new_entry_bytes: Option<u64>) -> Result<()> {
        // Check before the first write. Existing files are reused on retries.
        let artifacts = esp.join("EFI/cps").join(id);
        let mut files = Vec::new();
        if let Some((uki, _)) = &self.uki {
            files.push((artifacts.join(uki::NAME), uki.metadata()?.len()));
        } else {
            files.push((
                artifacts.join("vmlinuz.efi"),
                self.files.kernel.metadata()?.len(),
            ));
            if let Some(initrd) = &self.files.initrd {
                files.push((artifacts.join("initramfs.img"), initrd.metadata()?.len()));
            }
        }
        if let Some(bytes) = new_entry_bytes {
            files.push((esp.join("loader/entries/new.conf"), bytes));
        }
        // loader.conf is replaced through a temporary copy.
        files.push((esp.join("loader/loader.conf.new"), 64 * 1024));
        check_esp_space(esp, id, &files)
    }

    fn install(self, esp: &Path, directory: &Path, new_entry: bool) -> Result<()> {
        if let Some((uki, hash)) = self.uki {
            install_checked(&directory.join(uki::NAME), uki, &hash, |candidate| {
                // sbctl's verification sandbox can read the mounted ESP.
                if new_entry {
                    uki::verify_signature(esp, candidate)?;
                }
                Ok(())
            })?;
        } else {
            let BootFiles {
                kernel,
                linux_sha256,
                initrd,
                initrd_sha256,
                ..
            } = self.files;
            install_split(
                directory,
                kernel,
                &linux_sha256,
                initrd,
                initrd_sha256.as_deref(),
            )?;
        }
        Ok(())
    }
}
