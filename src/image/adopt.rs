//! Hand an image that an unprivileged user built to root.
//!
//! CPS trusts only image state that the user running it owns, so root never
//! reads an image that another user could have configured. An image that a
//! user built without privileges, such as a disk image made by
//! `cps image disk`, belongs to that user, and every file in it does too:
//! the user could not give files to other accounts, so the image maps every
//! owner name to its creator. Adoption is root's explicit decision to take
//! such an image over. It checks that the installed files still match their
//! packages, hands everything the creator owns on the image's filesystem to
//! root, creates the accounts the packages name, gives each package path the
//! owner its manifest names, and records root as the image's owner.
//!
//! Handing a file to root clears its set-ID bits and file capabilities, and
//! only package paths whose manifests declare them get them back. A file the
//! creator placed outside any package never becomes privileged. Each directory
//! is handed over before its entries are read, so the creator cannot swap an
//! entry while root works on it.
//!
//! The ownership changes cannot be one atomic step. The image records its
//! new owner only once every file has it, so an interrupted adoption leaves
//! the image the creator's, and running the command again finishes it.

use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs::{self, File},
    os::fd::AsRawFd,
    path::Path,
};

use anyhow::{Context, Result, ensure};
use rustix::{
    fs::{AtFlags, FileType, Mode, OFlags, Stat, chownat, fchmod, fchown, fstat, openat, statat},
    io::Errno,
    process::{Gid, Uid, geteuid},
};

use super::{
    Image,
    accounts::ROOT,
    root::{Root, settle},
};
use crate::model::Node;

/// Adopt the image at `path` for root. Returns the UID it belonged to.
pub(crate) fn adopt_image(path: &Path) -> Result<u32> {
    ensure!(geteuid().is_root(), "only root can adopt an image");
    let path = fs::canonicalize(path).with_context(|| format!("opening {}", path.display()))?;
    let mut image = Image::open_for_adoption(Root::open(&path)?)?;
    image.require_clean()?;
    let state = image.state()?;
    let resumed = image.adoption()?;
    let creator = resumed.unwrap_or((state.settings.uid, state.settings.gid));
    if resumed.is_some() && state.settings.uid == 0 {
        // The adoption was recorded; only its marker remained.
        image.finish_adoption()?;
        return Ok(creator.0);
    }
    if resumed.is_none() {
        // Check before changing anything, so a damaged image fails while it
        // is still the creator's. The final check below is what root trusts.
        crate::verify::require_quick(&image).context("checking the image before adopting it")?;
        image.begin_adoption(creator)?;
    }
    let records = image.file_records(None)?;

    // Every step below can run again: an owner that is already root's or
    // already the one a manifest names is left as it is, except on files
    // with set-ID bits or capabilities, which are taken back and checked again.
    let info = fstat(image.root.as_file())?;
    hand_over_entry(image.root.as_file(), None, &info, creator)?;
    hand_over_tree(image.root.as_file(), creator, info.st_dev)?;

    let mut adopted = state.clone();
    adopted.settings.uid = 0;
    adopted.settings.gid = 0;
    adopted.paths = crate::plan::effective_paths(&adopted.settings, &adopted.installed)?;
    let accounts = image.root.accounts();
    accounts.map_by_name();
    let unresolved = adopted
        .paths
        .values()
        .filter_map(|managed| managed.node.ownership())
        .any(|(owner, group)| accounts.ids(owner, group).is_err());
    if unresolved {
        crate::systemd::create_adopted_accounts(&image.root, &adopted, path == Path::new("/"))
            .context("creating the accounts that the image's packages name")?;
    }
    for (name, managed) in &adopted.paths {
        // A path that verification allows to be missing, such as a removed
        // preserved file, has no owner to set.
        if managed.implicit || !image.root.exists(name)? {
            continue;
        }
        set_owner(&image.root, name, &managed.node)
            .with_context(|| format!("giving /{name} its owner"))?;
    }
    image.root.sync()?;

    // Check every package path against root's ownership. Every file whose
    // owner changed is hashed again, and its new fingerprint is recorded
    // once it has settled.
    std::thread::sleep(settle());
    let checked = crate::verify::check_uncommitted(&image, &adopted)?;
    if let Some(finding) = checked.errors().next() {
        anyhow::bail!(
            "the adopted image does not match its packages: {}; correct that path in the \
             image and run `cps image adopt` again",
            finding.message
        );
    }
    let mut observed: BTreeMap<_, _> = records
        .into_iter()
        .filter(|(name, _)| !checked.stale.contains(name) && adopted.paths.contains_key(name))
        .map(|(name, record)| (name, record.observation))
        .collect();
    observed.extend(checked.observed);
    image.record_adoption(&adopted.settings, &adopted.paths, &observed)?;
    image.finish_adoption()?;
    Ok(creator.0)
}

/// Hand every entry below `directory` on the image's filesystem that the
/// creator owns to root. `directory` itself is already root's. Mount points
/// and nested subvolumes are other filesystems and stay as they are.
fn hand_over_tree(directory: &File, creator: (u32, u32), device: u64) -> Result<()> {
    for entry in fs::read_dir(Root::fd_path(directory))? {
        let name = entry?.file_name();
        let info = match statat(directory, &name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(info) => info,
            Err(Errno::NOENT) => continue,
            Err(error) => return Err(error).with_context(|| format!("checking {name:?}")),
        };
        if info.st_dev != device {
            continue;
        }
        if FileType::from_raw_mode(info.st_mode) != FileType::Directory {
            hand_over_entry(directory, Some(&name), &info, creator)?;
            continue;
        }
        let child: File = openat(
            directory,
            &name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?
        .into();
        // The directory that was opened, which is the one handed over.
        let info = fstat(&child)?;
        if info.st_dev != device {
            continue;
        }
        hand_over_entry(&child, None, &info, creator)?;
        hand_over_tree(&child, creator, device)?;
    }
    Ok(())
}

/// Give one entry root's IDs in place of the creator's. The kernel clears
/// a file's set-ID bits and file capabilities as its owner changes, and they
/// stay cleared: [`set_owner`] restores them on package paths that declare
/// them.
fn hand_over_entry(
    directory: &File,
    name: Option<&OsStr>,
    info: &Stat,
    (uid, gid): (u32, u32),
) -> Result<()> {
    let owner = if info.st_uid == uid { 0 } else { info.st_uid };
    let group = if info.st_gid == gid { 0 } else { info.st_gid };
    if (owner, group) == (info.st_uid, info.st_gid) {
        return Ok(());
    }
    let name = name.unwrap_or(OsStr::new("."));
    chownat(
        directory,
        name,
        Some(Uid::from_raw(owner)),
        Some(Gid::from_raw(group)),
        AtFlags::SYMLINK_NOFOLLOW,
    )
    .with_context(|| format!("changing the owner of {name:?}"))?;
    Ok(())
}

/// Give a package path the owner, group and mode its manifest names, and
/// the set-ID bits and file capabilities it declares. Those privileges go
/// only to a file that nobody else can change and that holds the package's
/// contents, since the final check runs after this.
fn set_owner(root: &Root, path: &str, node: &Node) -> Result<()> {
    match node {
        Node::File {
            sha256,
            mode,
            owner,
            group,
            capabilities,
            ..
        } if owner != ROOT || group != ROOT || mode & 0o6000 != 0 || capabilities.is_some() => {
            let mut file = root.file(path)?;
            if mode & 0o6000 != 0 || capabilities.is_some() {
                // An adoption that runs again finds the owner it gave the
                // file the first time.
                let (uid, _) = root.accounts().ids(owner, group)?;
                let current = fstat(&file)?.st_uid;
                ensure!(
                    current == 0 || current == uid,
                    "/{path} belongs to neither root nor {owner}"
                );
                fchown(&file, Some(Uid::ROOT), None)?;
                fchmod(&file, Mode::from_raw_mode(0o600))?;
                require_no_writers(&file).with_context(|| format!("checking /{path}"))?;
                ensure!(
                    crate::model::digest_reader(&mut file)? == *sha256,
                    "/{path} does not hold its package's contents"
                );
                // An access ACL that the creator set would apply again once
                // the file has its mode.
                ensure!(
                    !Root::has_xattrs(&file, capabilities.is_some())?,
                    "/{path} has unexpected extended attributes"
                );
            }
            root.set_file_metadata(&file, node)
        }
        Node::Dir { owner, group, .. } if owner != ROOT || group != ROOT => {
            let directory = root.dir(path)?;
            root.set_directory_metadata(&directory, node)
        }
        Node::Symlink { owner, group, .. } if owner != ROOT || group != ROOT => {
            let (uid, gid) = root.accounts().ids(owner, group)?;
            root.set_link_owner(path, uid, gid)
        }
        _ => Ok(()),
    }
}

/// Fail if any process holds `file` open for writing. A descriptor that the
/// creator opened before the handover stays writable after root takes the
/// file, and the kernel refuses a read lease while such a descriptor exists.
fn require_no_writers(file: &File) -> Result<()> {
    // SAFETY: F_SETLEASE takes an integer argument and accesses no memory.
    let lease =
        |kind: libc::c_int| unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLEASE, kind) };
    if lease(libc::F_RDLCK) == -1 {
        let error = std::io::Error::last_os_error();
        ensure!(
            error.raw_os_error() != Some(libc::EAGAIN),
            "a process has it open for writing"
        );
        return Err(error).context("taking a read lease");
    }
    if lease(libc::F_UNLCK) == -1 {
        return Err(std::io::Error::last_os_error()).context("releasing a read lease");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_writers_are_detected() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("file");
        let writer = File::create(&path)?;
        let reader = File::open(&path)?;
        let error = require_no_writers(&reader).unwrap_err();
        assert!(error.to_string().contains("open for writing"), "{error:#}");
        drop(writer);
        // A child that another test forks meanwhile holds a copy of the
        // writer until it executes its program.
        for _ in 0..100 {
            if require_no_writers(&reader).is_ok() {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        require_no_writers(&reader)
    }
}
