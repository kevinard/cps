//! Offline Btrfs disk images, for installers and VM tests.
//!
//! The volume directory becomes the Btrfs top level. Its root and
//! environments directories become subvolumes, laid out like an installed
//! system, and so does an optional shared /var directory. The ESP gets a known-good systemd-boot entry for the root, as
//! `cps boot activate --known-good` would write on a mounted system.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Output, Stdio},
    str::FromStr,
};

use anyhow::{Context, Result, bail, ensure};
use rustix::fs::FileType;

use super::{
    btrfs_boot::{BtrfsRecord, clear_registration, mark_registered},
    check_image_integrity,
    disk::DiskStage,
    entry_id,
    esp::{Esp, disk_helper},
    is_registered_btrfs, source_date_epoch,
    systemd_boot::{
        Activation, BootFiles, bootstrap_offline, canonical_partuuid, loader, policy::BootRoot,
    },
    tree,
};
use crate::{
    image::{Image, root::Root},
    model::digest_reader,
};

const FILESYSTEM: &str = "root.btrfs";

/// An additional empty top-level Btrfs subvolume and its `/etc/fstab` mount point.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ExtraSubvolume {
    pub path: PathBuf,
    pub mountpoint: String,
}

impl FromStr for ExtraSubvolume {
    type Err = anyhow::Error;

    fn from_str(raw: &str) -> Result<Self> {
        let (path, mountpoint) = raw
            .rsplit_once(':')
            .context("expected DIR:MOUNTPOINT (for example volume/@var-log:/var/log)")?;
        ensure!(
            !path.is_empty(),
            "missing subvolume directory path before ':' in {raw:?}"
        );
        let mountpoint = normalize_mountpoint(mountpoint)?;
        Ok(Self {
            path: PathBuf::from(path),
            mountpoint,
        })
    }
}

fn normalize_mountpoint(raw: &str) -> Result<String> {
    ensure!(
        raw.starts_with('/'),
        "subvolume mount point {raw:?} must be an absolute path"
    );
    ensure!(
        !raw.chars().any(|c| c.is_control() || c.is_whitespace()),
        "subvolume mount point {raw:?} must not contain whitespace or control characters"
    );
    let trimmed = raw.trim_end_matches('/');
    ensure!(!trimmed.is_empty(), "use --root for / instead of --subvol");
    ensure!(trimmed != "/var", "use --var for /var instead of --subvol");
    for segment in trimmed.split('/').skip(1) {
        ensure!(
            !segment.is_empty() && segment != "." && segment != "..",
            "subvolume mount point {raw:?} contains an invalid path component"
        );
    }
    Ok(trimmed.to_owned())
}

/// What `cps image disk` turns into a bootable disk.
pub(crate) struct BootImage<'a> {
    /// Directory that becomes the Btrfs top-level volume.
    pub volume: &'a Path,
    /// Inactive CPS root in the volume directory, for the root subvolume.
    pub root: &'a Path,
    /// Empty directory in the volume directory, for the environments subvolume.
    pub environments: &'a Path,
    /// Empty directory in the volume directory, for the shared /var subvolume
    /// that the root's `/etc/fstab` mounts.
    pub var: Option<&'a Path>,
    /// Additional empty top-level subvolumes and their `/etc/fstab` mount points.
    pub subvolumes: &'a [ExtraSubvolume],
    /// GPT disk with a systemd-boot ESP and the root partition.
    pub disk: &'a Path,
    pub root_partuuid: &'a str,
    pub output: &'a Path,
    pub kernel: String,
    pub initrd: Option<String>,
    pub options: String,
}

/// Write a Btrfs root and its known-good boot entry to a new copy of a GPT disk.
pub(crate) fn create_boot_image(spec: BootImage<'_>) -> Result<String> {
    let epoch = source_date_epoch()?;
    let partuuid = canonical_partuuid(spec.root_partuuid)?;
    let activation = Activation {
        root_partuuid: Some(partuuid.clone()),
        kernel: spec.kernel,
        initrd: spec.initrd,
        options: spec.options,
        tries: 1,
        known_good: true,
        auto_staged: false,
        pcr_key: None,
    };
    activation.check()?;
    let volume = fs::canonicalize(spec.volume).context("opening the volume directory")?;
    ensure!(
        volume != Path::new("/"),
        "the volume must be a directory for the new filesystem"
    );
    let root_name = child_name(&volume, spec.root, "--root")?;
    let environments = child_name(&volume, spec.environments, "--environments")?;
    let var = spec
        .var
        .map(|path| child_name(&volume, path, "--var"))
        .transpose()?;
    let mut extras = Vec::with_capacity(spec.subvolumes.len());
    let mut seen_mounts = BTreeSet::new();
    if var.is_some() {
        seen_mounts.insert("/var");
    }
    for extra in spec.subvolumes {
        let name = child_name(&volume, &extra.path, "--subvol")?;
        ensure!(
            seen_mounts.insert(extra.mountpoint.as_str()),
            "duplicate subvolume mount point {}",
            extra.mountpoint
        );
        extras.push((name, extra.mountpoint.as_str()));
    }
    let expected_count = 2 + usize::from(var.is_some()) + extras.len();
    let mut expected = vec![root_name.clone(), environments.clone()];
    expected.extend(var.clone());
    expected.extend(extras.iter().map(|(name, _)| name.clone()));
    expected.sort();
    expected.dedup();
    ensure!(
        expected.len() == expected_count,
        "the root, environments, /var, and --subvol directories must differ"
    );
    let mut names = Vec::new();
    for entry in fs::read_dir(&volume)? {
        names.push(entry?.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    ensure!(
        names == expected,
        if extras.is_empty() {
            "the volume directory must contain only the root, environments, and /var directories"
        } else {
            "the volume directory must contain only the root, environments, /var, and --subvol directories"
        }
    );
    for (name, option) in [
        (Some(environments.as_str()), "environments"),
        (var.as_deref(), "/var"),
    ]
    .into_iter()
    .chain(
        extras
            .iter()
            .map(|(name, mount)| (Some(name.as_str()), *mount)),
    ) {
        let Some(name) = name else { continue };
        let path = volume.join(name);
        ensure!(
            fs::symlink_metadata(&path)?.is_dir() && fs::read_dir(&path)?.next().is_none(),
            "the {option} directory must be empty"
        );
    }
    let output_parent = fs::canonicalize(
        spec.output
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new(".")),
    )
    .context("opening the disk image destination directory")?;
    ensure!(
        !output_parent.starts_with(&volume),
        "the disk image must be outside the volume directory"
    );

    // Exclude package changes until the filesystem is written and checked.
    let image = Image::open(&volume.join(&root_name), true)?;
    image.root.offline_path()?;
    ensure!(
        !is_registered_btrfs(&image.root)?,
        "the root is registered on a Btrfs volume; image an inactive root"
    );
    image.require_clean()?;
    check_image_integrity(&image)?;
    let state = image.state()?;
    let settings = &state.settings;
    ensure!(
        settings.boot_parent.is_none(),
        "the root is a staged trial; an offline image starts from a known-good base"
    );
    let image_id = canonical_partuuid(&settings.id).context("invalid image identity")?;
    let revision = settings.boot_revision();
    let id = entry_id(&image_id, revision);
    let files = BootFiles::open(&image, &state, &activation)?;
    if var.is_some() || !extras.is_empty() {
        image.root.regular_entry("etc/fstab")?.with_context(|| {
            if extras.is_empty() {
                "the root has no /etc/fstab to mount the shared /var subvolume"
            } else {
                "the root has no /etc/fstab to mount the shared subvolumes"
            }
        })?;
        let fstab = String::from_utf8_lossy(&image.root.read_file("etc/fstab")?).into_owned();
        for (name, mountpoint) in var
            .as_deref()
            .map(|name| (name, "/var"))
            .into_iter()
            .chain(extras.iter().map(|(name, mount)| (name.as_str(), *mount)))
        {
            check_subvol_mount(&fstab, mountpoint, name, &partuuid, &image_id).with_context(
                || {
                    format!(
                        "the root's /etc/fstab must mount subvolume {name} of the new filesystem \
                         at {mountpoint}, for example\n  PARTUUID={partuuid} {mountpoint} btrfs \
                         subvol=/{name} 0 0"
                    )
                },
            )?;
        }
    }
    check_tree(&image.root)?;
    let fingerprint = tree::digest(&image.root).context("fingerprinting the root")?;

    let stage = DiskStage::new(spec.disk, spec.output)?;
    let work = stage.directory();
    let partition = stage.disk.root(&partuuid)?;
    let esp_partition = stage.disk.esp()?;
    let esp = Esp::read(&stage.disk, esp_partition, &work, epoch)?;
    esp.require_no_boot_files()?;
    esp.read_loaders()?;
    loader::check_preferred(&esp.tree, None)?;

    let filesystem = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(work.join(FILESYSTEM))?;
    filesystem.set_len(partition.bytes)?;
    let registration = Registration::mark(&image.root, &id)?;
    let mut mkfs = disk_helper("mkfs.btrfs", &work)?;
    if let Some(epoch) = epoch {
        // btrfs-progs then derives its internal UUIDs from the filesystem UUID.
        mkfs.env("SOURCE_DATE_EPOCH", epoch.to_string())
            .env("DETERMINISTIC_SEED", "1");
    }
    let extra_names: Vec<&str> = extras.iter().map(|(name, _)| name.as_str()).collect();
    run(
        mkfs.args(["-q", "-f", "-U", &image_id, "--rootdir"])
            .arg(&volume)
            .arg("--subvol")
            .arg(format!("rw:{root_name}"))
            .arg("--subvol")
            .arg(format!("rw:{environments}"))
            .args(
                var.iter()
                    .map(String::as_str)
                    .chain(extra_names.iter().copied())
                    .flat_map(|subvol| ["--subvol".into(), format!("rw:{subvol}")]),
            )
            .arg(FILESYSTEM),
        "formatting the root filesystem with mkfs.btrfs",
    )?;
    // mkfs.btrfs grows an image file that is too small for the tree.
    ensure!(
        filesystem.metadata()?.len() == partition.bytes,
        "the root does not fit in its {} partition",
        super::mib(partition.bytes)
    );
    run(
        disk_helper("btrfs", &work)?.args(["check", "--readonly", FILESYSTEM]),
        "checking the root filesystem with btrfs check",
    )?;
    let identity = Identity::read(
        &work,
        &root_name,
        &environments,
        var.as_deref(),
        &extra_names,
    )?;
    ensure!(
        identity.fsid == image_id,
        "mkfs.btrfs did not apply the filesystem UUID {image_id}"
    );
    ensure!(
        identity.registration.as_deref() == Some(id.as_str()),
        "mkfs.btrfs did not copy the root's boot registration"
    );
    registration.clear()?;
    ensure!(
        tree::digest(&image.root)? == fingerprint,
        "the root changed while its filesystem was written"
    );
    let record = BtrfsRecord {
        fsid: image_id,
        uuid: identity.root_uuid,
        subvolid: identity.root_id,
        path: root_name,
    };

    let checked = File::open(work.join(FILESYSTEM))?;
    let before = filesystem.metadata()?;
    let after = checked.metadata()?;
    ensure!(
        (before.dev(), before.ino(), partition.bytes) == (after.dev(), after.ino(), after.len()),
        "the checked filesystem image was replaced or resized"
    );
    let sha256 = digest_reader(&checked)?;
    ensure!(
        stage.disk.write_partition(partition, &checked)? == sha256,
        "the root partition differs from the checked filesystem image"
    );
    let written = bootstrap_offline(
        &esp.tree,
        &id,
        revision,
        &record,
        &BootRoot::Partition(partuuid),
        &activation,
        files,
    )?;
    esp.write(
        &stage.disk,
        esp_partition,
        written.iter().map(String::as_str),
    )?;
    stage.publish()?;
    Ok(id)
}

/// Check that an fstab has exactly one entry for `mountpoint`, and that it
/// mounts the top-level subvolume `name` of the filesystem that the image
/// creates, named by its root partition UUID or its filesystem UUID.
fn check_subvol_mount(
    fstab: &str,
    mountpoint: &str,
    name: &str,
    partuuid: &str,
    fsid: &str,
) -> Result<()> {
    let mut entries = fstab
        .lines()
        .map(|line| line.split('#').next().unwrap_or_default())
        .map(|line| line.split_ascii_whitespace().collect::<Vec<_>>())
        .filter(|fields| {
            fields
                .get(1)
                .is_some_and(|target| target.trim_end_matches('/') == mountpoint)
        });
    let fields = entries
        .next()
        .with_context(|| format!("no {mountpoint} entry"))?;
    ensure!(entries.next().is_none(), "more than one {mountpoint} entry");
    let [source, _, kind, options, ..] = fields[..] else {
        bail!("the {mountpoint} entry has no mount options");
    };
    ensure!(kind == "btrfs", "{mountpoint} is not a btrfs mount");
    let identity = |value: &str, expected: &str| value.eq_ignore_ascii_case(expected);
    let source_matches = match source.split_once('=') {
        Some(("PARTUUID", value)) => identity(value, partuuid),
        Some(("UUID", value)) => identity(value, fsid),
        _ => match source.rsplit_once('/') {
            Some(("/dev/disk/by-partuuid", value)) => identity(value, partuuid),
            Some(("/dev/disk/by-uuid", value)) => identity(value, fsid),
            _ => false,
        },
    };
    ensure!(
        source_matches,
        "{mountpoint} mounts {source}, not PARTUUID={partuuid} or UUID={fsid}"
    );
    let mut subvolumes = Vec::new();
    for option in options.split(',') {
        ensure!(
            !option.starts_with("subvolid=") && option != "noauto",
            "the {mountpoint} entry has the conflicting option {option}"
        );
        if let Some(subvolume) = option.strip_prefix("subvol=") {
            subvolumes.push(subvolume.trim_start_matches('/'));
        }
    }
    ensure!(
        subvolumes == [name],
        "the {mountpoint} entry must have exactly one option subvol=/{name}"
    );
    Ok(())
}

/// The name of a directory directly inside the volume directory.
fn child_name(volume: &Path, path: &Path, option: &str) -> Result<String> {
    let path = fs::canonicalize(path).with_context(|| format!("opening {option}"))?;
    ensure!(
        path.parent() == Some(volume),
        "{option} must name a directory directly inside the volume directory"
    );
    let name = path
        .file_name()
        .and_then(OsStr::to_str)
        .with_context(|| format!("{option} must have a UTF-8 name"))?;
    ensure!(
        !name.starts_with('.') && !name.chars().any(|c| c.is_control() || c == ':'),
        "{option} has an unsupported subvolume name {name:?}"
    );
    Ok(name.to_owned())
}

/// Reject content that mkfs.btrfs would copy from another filesystem.
fn check_tree(root: &Root) -> Result<()> {
    let device = root.as_file().metadata()?.dev();
    root.walk(None, |path, _, info| {
        ensure!(
            matches!(
                FileType::from_raw_mode(info.st_mode),
                FileType::Directory | FileType::RegularFile | FileType::Symlink
            ),
            "cannot image special file {path:?}"
        );
        ensure!(
            info.st_dev == device,
            "cannot image {path:?}, which is on another filesystem"
        );
        Ok(true)
    })
}

/// A boot registration on the source root, which mkfs.btrfs copies into the image.
struct Registration<'a>(Option<&'a Root>);

impl<'a> Registration<'a> {
    fn mark(root: &'a Root, id: &str) -> Result<Self> {
        mark_registered(root, id).context(
            "marking the root for the image. A root with a stale user.cps.boot-environment \
             attribute from an interrupted image needs it removed first",
        )?;
        Ok(Self(Some(root)))
    }

    fn clear(mut self) -> Result<()> {
        if let Some(root) = self.0.take() {
            clear_registration(root)?;
        }
        Ok(())
    }
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        if let Some(root) = self.0.take()
            && let Err(error) = clear_registration(root)
        {
            eprintln!("Warning: could not clear the root's temporary boot registration: {error:#}");
        }
    }
}

fn run(command: &mut std::process::Command, action: &str) -> Result<Output> {
    let output = command
        .stdin(Stdio::null())
        .output()
        .with_context(|| action.to_owned())?;
    ensure!(
        output.status.success(),
        "{action} failed ({})\n{}{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr).trim_end()
    );
    Ok(output)
}

/// The identifiers mkfs.btrfs assigned, read back from the filesystem image.
#[derive(Debug, Eq, PartialEq)]
struct Identity {
    fsid: String,
    root_id: u64,
    root_uuid: String,
    registration: Option<String>,
}

impl Identity {
    fn read(
        work: &Path,
        root: &str,
        environments: &str,
        var: Option<&str>,
        extras: &[&str],
    ) -> Result<Self> {
        let dump = |args: &[&str]| -> Result<String> {
            let output = run(
                disk_helper("btrfs", work)?
                    .args(["inspect-internal"])
                    .args(args)
                    .arg(FILESYSTEM),
                "reading the root filesystem with btrfs inspect-internal",
            )?;
            Ok(String::from_utf8(output.stdout)?)
        };
        let fsid = superblock_fsid(&dump(&["dump-super"])?)?;
        let subvolumes = subvolumes(&dump(&["dump-tree", "-t", "root"])?)?;
        ensure!(
            subvolumes.contains_key(environments),
            "mkfs.btrfs did not create the environments subvolume"
        );
        ensure!(
            var.is_none_or(|var| subvolumes.contains_key(var)),
            "mkfs.btrfs did not create the /var subvolume"
        );
        for extra in extras {
            ensure!(
                subvolumes.contains_key(*extra),
                "mkfs.btrfs did not create the {extra} subvolume"
            );
        }
        let (root_id, root_uuid) = subvolumes
            .get(root)
            .cloned()
            .context("mkfs.btrfs did not create the root subvolume")?;
        let registration = root_registration(&dump(&["dump-tree", "-t", &root_id.to_string()])?)?;
        Ok(Self {
            fsid,
            root_id,
            root_uuid,
            registration,
        })
    }
}

fn superblock_fsid(text: &str) -> Result<String> {
    let mut found = text.lines().filter_map(|line| {
        let mut fields = line.split_ascii_whitespace();
        (fields.next() == Some("fsid"))
            .then(|| fields.next())
            .flatten()
    });
    let fsid = found.next().context("btrfs dump-super printed no fsid")?;
    ensure!(found.next().is_none(), "btrfs dump-super printed two fsids");
    canonical_partuuid(fsid)
}

/// Subvolume IDs and UUIDs by name, for the subvolumes directly below the top level.
fn subvolumes(text: &str) -> Result<BTreeMap<String, (u64, String)>> {
    let mut names = BTreeMap::new();
    let mut uuids = BTreeMap::new();
    let mut item: Option<(&str, u64)> = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(key) = line
            .strip_prefix("item ")
            .and_then(|rest| rest.split_once(" key ("))
            .and_then(|(_, key)| key.split_once(')'))
            .map(|(key, _)| key)
        {
            let fields: Vec<_> = key.split_ascii_whitespace().collect();
            item = match fields[..] {
                ["FS_TREE", "ROOT_REF", id] => Some(("ref", id.parse()?)),
                [id, "ROOT_ITEM", _] => id.parse().ok().map(|id| ("item", id)),
                _ => None,
            };
            continue;
        }
        match item {
            Some(("ref", id)) => {
                if let Some(name) = line
                    .strip_prefix("root ref key dirid 256 ")
                    .and_then(|rest| rest.split_once(" name "))
                    .map(|(_, name)| name)
                {
                    ensure!(
                        names.insert(name.to_owned(), id).is_none(),
                        "duplicate Btrfs subvolume name {name}"
                    );
                    item = None;
                }
            }
            Some(("item", id)) => {
                if let Some(uuid) = line.strip_prefix("uuid ") {
                    uuids.insert(id, canonical_partuuid(uuid.trim())?);
                    item = None;
                }
            }
            _ => {}
        }
    }
    names
        .into_iter()
        .map(|(name, id)| {
            let uuid = uuids
                .get(&id)
                .with_context(|| format!("Btrfs subvolume {name} has no root item"))?;
            Ok((name, (id, uuid.clone())))
        })
        .collect()
}

/// The boot registration on the top directory of a subvolume's tree dump.
fn root_registration(text: &str) -> Result<Option<String>> {
    let mut lines = text.lines().map(str::trim);
    let mut found = None;
    while let Some(line) = lines.next() {
        if !line.contains(" key (256 XATTR_ITEM ") {
            continue;
        }
        let mut name = None;
        for line in lines.by_ref() {
            if let Some(value) = line.strip_prefix("name: ") {
                name = Some(value);
            } else if let Some(value) = line.strip_prefix("data ") {
                if name == Some(super::btrfs_boot::REGISTRATION)
                    && found.replace(value.to_owned()).is_some()
                {
                    bail!("duplicate boot registration in the root subvolume");
                }
                break;
            }
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT_TREE: &str = "\
root tree
leaf 30539776 items 18 free space 11117 generation 9 owner ROOT_TREE
fs uuid 11111111-2222-4333-8444-555555555555
\titem 3 key (FS_TREE ROOT_ITEM 0) itemoff 14949 itemsize 439
\t\tgeneration 6 root_dirid 256 bytenr 30408704 byte_limit 0 bytes_used 16384
\t\tuuid ca43c0f5-4a8f-40be-b815-04170b80fea6
\t\tparent_uuid 00000000-0000-0000-0000-000000000000
\titem 4 key (FS_TREE ROOT_REF 256) itemoff 14918 itemsize 31
\t\troot ref key dirid 256 sequence 2 name @environments
\titem 5 key (FS_TREE ROOT_REF 257) itemoff 14899 itemsize 19
\t\troot ref key dirid 256 sequence 3 name @
\titem 13 key (256 ROOT_ITEM 0) itemoff 12495 itemsize 439
\t\tgeneration 6 root_dirid 256 bytenr 30425088 byte_limit 0 bytes_used 16384
\t\tlast_snapshot 0 flags 0x0(none) refs 1
\t\tuuid 333FB1EC-9AEA-4E96-AEE5-DD5FB9A5C0B8
\t\tparent_uuid 00000000-0000-0000-0000-000000000000
\titem 14 key (256 ROOT_BACKREF 5) itemoff 12476 itemsize 19
\t\troot backref key dirid 256 sequence 2 name @environments
\titem 15 key (257 ROOT_ITEM 0) itemoff 12037 itemsize 439
\t\tuuid 03c23ede-5c3e-4f12-a51f-a744dad9511f
\t\tparent_uuid 00000000-0000-0000-0000-000000000000
\titem 16 key (257 ROOT_BACKREF 5) itemoff 12006 itemsize 31
\t\troot backref key dirid 256 sequence 3 name @
";

    #[test]
    fn reads_subvolume_identities_from_the_root_tree() -> Result<()> {
        let found = subvolumes(ROOT_TREE)?;
        assert_eq!(
            found.get("@"),
            Some(&(257, "03c23ede-5c3e-4f12-a51f-a744dad9511f".to_owned()))
        );
        assert_eq!(
            found.get("@environments"),
            Some(&(256, "333fb1ec-9aea-4e96-aee5-dd5fb9a5c0b8".to_owned()))
        );
        assert_eq!(found.len(), 2);
        // A reference whose root item is missing is an error, not a guess.
        let truncated = &ROOT_TREE[..ROOT_TREE.find("\titem 15").unwrap()];
        assert!(subvolumes(truncated).is_err());
        Ok(())
    }

    #[test]
    fn reads_the_filesystem_uuid_and_registration() -> Result<()> {
        let super_block = "superblock: bytenr=65536, device=root.btrfs\n\
            csum_type\t\t0 (crc32c)\n\
            fsid\t\t\tA47593C2-E985-42D2-92B6-44C7057E1E96\n\
            metadata_uuid\t\t00000000-0000-0000-0000-000000000000\n";
        assert_eq!(
            superblock_fsid(super_block)?,
            "a47593c2-e985-42d2-92b6-44c7057e1e96"
        );
        assert!(superblock_fsid("csum_type 0\n").is_err());

        let tree = "\
\titem 1 key (256 INODE_REF 256) itemoff 16111 itemsize 12
\t\tindex 0 namelen 2 name: ..
\titem 2 key (256 XATTR_ITEM 1368964456) itemoff 16051 itemsize 60
\t\tlocation key (0 UNKNOWN.0 0) type XATTR
\t\ttransid 0 data_len 5 name_len 25
\t\tname: user.cps.boot-environment
\t\tdata cps-a47593c2-e985-42d2-92b6-44c7057e1e96-2
\titem 3 key (256 XATTR_ITEM 9) itemoff 16000 itemsize 50
\t\tname: security.selinux
\t\tdata system_u:object_r:root_t:s0
";
        assert_eq!(
            root_registration(tree)?.as_deref(),
            Some("cps-a47593c2-e985-42d2-92b6-44c7057e1e96-2")
        );
        assert_eq!(
            root_registration("\titem 2 key (257 XATTR_ITEM 1)\n")?,
            None
        );
        Ok(())
    }

    #[test]
    fn fstab_must_mount_the_shared_var_subvolume_of_the_new_filesystem() {
        const PARTUUID: &str = "3f93dbde-d29d-4c3f-9a3b-3d165490c830";
        const FSID: &str = "11111111-1111-4111-8111-111111111111";
        let check = |fstab: &str| check_subvol_mount(fstab, "/var", "@var", PARTUUID, FSID);
        let fstab = format!(
            "# comment /var btrfs subvol=/@var\n\
             PARTUUID={PARTUUID} / btrfs defaults 0 0\n\
             PARTUUID={PARTUUID} /var btrfs noatime,subvol=/@var 0 0\n"
        );
        assert!(check(&fstab).is_ok());
        assert!(check_subvol_mount(&fstab, "/var", "@other", PARTUUID, FSID).is_err());
        // Either identity of the new filesystem, in any of its forms.
        for source in [
            format!("UUID={}", FSID.to_uppercase()),
            format!("/dev/disk/by-uuid/{FSID}"),
            format!("/dev/disk/by-partuuid/{PARTUUID}"),
        ] {
            assert!(check(&format!("{source} /var/ btrfs subvol=@var 0 0")).is_ok());
        }
        for fstab in [
            // Commented out, or a different mount point or filesystem type.
            format!("# PARTUUID={PARTUUID} /var btrfs subvol=/@var 0 0"),
            format!("PARTUUID={PARTUUID} /var/log btrfs subvol=/@var 0 0"),
            "tmpfs /var tmpfs subvol=/@var 0 0".to_owned(),
            // A stale or placeholder identity, or a device name.
            "PARTUUID=x /var btrfs subvol=/@var 0 0".to_owned(),
            format!("UUID={PARTUUID} /var btrfs subvol=/@var 0 0"),
            "/dev/sda2 /var btrfs subvol=/@var 0 0".to_owned(),
            // Conflicting options or entries.
            format!("PARTUUID={PARTUUID} /var btrfs subvol=/@var,subvolid=258 0 0"),
            format!("PARTUUID={PARTUUID} /var btrfs subvol=/@var,subvol=/@old 0 0"),
            format!("PARTUUID={PARTUUID} /var btrfs noauto,subvol=/@var 0 0"),
            format!("{fstab}tmpfs /var tmpfs defaults 0 0\n"),
        ] {
            assert!(check(&fstab).is_err(), "{fstab}");
        }
    }

    #[test]
    fn subvolumes_are_direct_children_of_the_volume() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let volume = fs::canonicalize(dir.path())?;
        fs::create_dir_all(volume.join("@/nested"))?;
        assert_eq!(child_name(&volume, &volume.join("@"), "--root")?, "@");
        assert!(child_name(&volume, &volume.join("@/nested"), "--root").is_err());
        assert!(child_name(&volume, &volume, "--root").is_err());
        fs::create_dir(volume.join("rw:@"))?;
        assert!(child_name(&volume, &volume.join("rw:@"), "--root").is_err());
        Ok(())
    }

    #[test]
    fn parses_extra_subvolumes_and_validates_hardened_fstab_mounts() -> Result<()> {
        const PARTUUID: &str = "3f93dbde-d29d-4c3f-9a3b-3d165490c830";
        const FSID: &str = "11111111-1111-4111-8111-111111111111";

        let parsed: ExtraSubvolume = "volume/@var-log:/var/log/".parse()?;
        assert_eq!(parsed.path, PathBuf::from("volume/@var-log"));
        assert_eq!(parsed.mountpoint, "/var/log");

        for invalid in [
            "volume/@home",
            ":/home",
            "volume/@home:home",
            "volume/@root:/",
            "volume/@var:/var",
            "volume/@var:/var/",
            "volume/@bad:/var/../tmp",
            "volume/@bad:/var//log",
            "volume/@bad:/var/ log",
        ] {
            assert!(invalid.parse::<ExtraSubvolume>().is_err(), "{invalid}");
        }

        let fstab = format!(
            "PARTUUID={PARTUUID} / btrfs defaults 0 0\n\
             PARTUUID={PARTUUID} /var btrfs nodev,nosuid,subvol=/@var 0 0\n\
             PARTUUID={PARTUUID} /var/log btrfs nodev,nosuid,noexec,subvol=/@var-log 0 0\n\
             PARTUUID={PARTUUID} /var/log/audit btrfs nodev,nosuid,noexec,subvol=/@var-log-audit 0 0\n\
             PARTUUID={PARTUUID} /home btrfs nodev,nosuid,noexec,subvol=/@home 0 0\n"
        );
        for (mount, subvol) in [
            ("/var", "@var"),
            ("/var/log", "@var-log"),
            ("/var/log/audit", "@var-log-audit"),
            ("/home", "@home"),
        ] {
            check_subvol_mount(&fstab, mount, subvol, PARTUUID, FSID)?;
        }
        assert!(check_subvol_mount(&fstab, "/var/tmp", "@var-tmp", PARTUUID, FSID).is_err());
        Ok(())
    }
}
