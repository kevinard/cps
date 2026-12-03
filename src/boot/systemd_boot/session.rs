use std::{
    fs::{self, File},
    path::Path,
};

use anyhow::{Result, ensure};
use rustix::fs::{FlockOperation, flock};

use super::{
    BtrfsVolume,
    policy::{self, BootEntry, BootRoot, InvalidEntry, LoaderPolicy},
    reconcile, uefi,
};
use crate::{
    boot::check_image_integrity,
    image::Image,
    lock_order::{Held, Level},
};

pub(super) struct Inventory {
    pub(super) policy: Option<LoaderPolicy>,
    pub(super) entries: Vec<BootEntry>,
    /// CPS entry files that cannot be read. No command selects them.
    pub(super) invalid: Vec<InvalidEntry>,
    pub(super) firmware: Option<uefi::Firmware>,
}

pub(super) enum Verify {
    Identity,
    Quick,
    Full,
}

/// Holds the ESP lock and reuses successful device checks while it is held.
pub(super) struct EspSession<'a> {
    esp: &'a Path,
    lock: Held,
    checked: Vec<(&'a BtrfsVolume, BootRoot)>,
}

impl<'a> EspSession<'a> {
    pub(super) fn lock(esp: &'a Path, operation: FlockOperation) -> Result<Self> {
        ensure!(
            esp != Path::new("/"),
            "specify a dedicated EFI system partition"
        );
        let file = File::open(esp)?;
        ensure!(
            file.metadata()?.is_dir(),
            "expected an EFI system partition directory"
        );
        flock(&file, operation)?;
        let lock = Held::new(Level::Esp, file);
        if operation == FlockOperation::LockExclusive {
            reconcile(esp)?;
        }
        Ok(Self {
            esp,
            lock,
            checked: Vec::new(),
        })
    }

    pub(super) fn check_device(&mut self, volume: &'a BtrfsVolume, root: &BootRoot) -> Result<()> {
        if !self
            .checked
            .iter()
            .any(|(checked, previous)| std::ptr::eq(*checked, volume) && previous == root)
        {
            volume.check_boot_device(self.esp, &self.lock, root)?;
            self.checked.push((volume, root.clone()));
        }
        Ok(())
    }

    pub(super) fn open_entry(
        &mut self,
        volume: &'a BtrfsVolume,
        entry: &BootEntry,
        verify: Verify,
    ) -> Result<Image> {
        self.check_device(volume, &entry.root)?;
        let (id, revision) = policy::entry_identity(&entry.id)?;
        let image = volume.open_image(&entry.btrfs, id, revision)?;
        match verify {
            Verify::Identity => {}
            Verify::Quick => crate::verify::require_quick(&image)?,
            Verify::Full => check_image_integrity(&image)?,
        }
        Ok(image)
    }

    pub(super) fn inventory(&self, direct: bool) -> Result<Inventory> {
        let esp = self.esp;
        let lock = &self.lock;
        if direct || uefi::present(esp)? {
            if policy::directory_exists(&esp.join("loader/entries"))? {
                for entry in fs::read_dir(esp.join("loader/entries"))? {
                    let name = entry?.file_name();
                    ensure!(
                        !name
                            .to_string_lossy()
                            .to_ascii_lowercase()
                            .starts_with("cps-"),
                        "the ESP already contains CPS systemd-boot entries"
                    );
                }
            }
            let firmware = uefi::Firmware::open(esp, lock)?;
            let (mut entries, invalid) = if uefi::present(esp)? {
                policy::read_entries(&esp.join(uefi::DIRECTORY))?
            } else {
                Default::default()
            };
            let policy = firmware.inventory(&mut entries)?;
            return Ok(Inventory {
                policy,
                entries,
                invalid,
                firmware: Some(firmware),
            });
        }
        let (policy, (entries, invalid)) = policy::inventory(esp)?;
        // systemd-boot gives these EFI variables precedence over loader.conf.
        if let Some(overrides) = uefi::loader_overrides(esp, lock)? {
            overrides.check(policy.as_ref())?;
        }
        Ok(Inventory {
            policy,
            entries,
            invalid,
            firmware: None,
        })
    }
}
