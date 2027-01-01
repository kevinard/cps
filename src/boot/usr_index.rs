//! The index of a verified read-only `/usr`.
//!
//! Every file in `/usr` is sealed with fs-verity, and the index records the
//! tree around those files: names, modes, owners, extended attributes, and
//! for each file its path in the environment and the digest it must have.
//! The initramfs mounts the index over `/usr` with `mount.composefs`, so the
//! index's own digest, on the signed kernel command line, covers all of
//! `/usr`. docs/developer/verified-usr.md describes the design.
//!
//! An environment has an index only while it matches `/usr`: staging writes it
//! last, and a transaction removes it before it changes a file.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{BufWriter, Seek, Write},
    os::unix::fs::{FileExt, MetadataExt},
    path::Path,
    process::Stdio,
};

use anyhow::{Context, Result, bail, ensure};
use rustix::{
    fs::{FileType, Stat, readlinkat},
    io::Errno,
};

use crate::{
    image::{STATE_DIRECTORY, root::Root},
    verity::{self, Digest},
};

use super::{artifact_helper, tree};

pub(super) const INDEX: &str = ".cps/usr.erofs";
/// The index while it is written, in the staging directory.
const NEW_INDEX: &str = "usr.erofs";
const USR: &str = "usr";
/// How many unexpected paths an error names.
const NAMED_PATHS: usize = 5;
/// Btrfs metadata that one sealed file takes, rounded up from the 3 KiB
/// measured for a server's `/usr` under the `DUP` profile.
const SEAL_BYTES: u64 = 4096;

/// Seal the files in the `/usr` of a staged root and write its index.
///
/// Fails if `/usr` holds a path that `accounted` rejects, so that signing the
/// index never vouches for a file that no package or trigger put there.
pub(super) fn write(staged: &Path, root: &Root, accounted: impl Fn(&str) -> bool) -> Result<()> {
    let mut tar = tempfile::tempfile()?;
    describe(root, accounted, &mut tar).context("sealing /usr")?;
    tar.rewind()?;
    let stage = staged.join(STATE_DIRECTORY).join("stage");
    let new = stage.join(NEW_INDEX);
    match fs::remove_file(&new) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("removing an unfinished /usr index"),
    }
    let output = artifact_helper("mkfs.erofs", &stage)
        .stdin(Stdio::from(tar))
        // The entries carry the size of each file but no contents, and a
        // fixed time, UUID and worker count keep the image reproducible.
        .args([
            "--quiet",
            "--tar=headerball",
            "--workers=1",
            "-b4096",
            "-T0",
        ])
        .arg("-U00000000-0000-0000-0000-000000000000")
        .arg(NEW_INDEX)
        .output()
        .context("running mkfs.erofs (install erofs-utils)")?;
    ensure!(
        output.status.success(),
        "mkfs.erofs failed with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let file = File::options().write(true).open(&new)?;
    file.write_all_at(&composefs_header(), 0)?;
    file.sync_all()?;
    // A file cannot be sealed while it is open for writing.
    drop(file);
    verity::seal(&File::open(&new)?).context("sealing the /usr index")?;
    fs::rename(&new, staged.join(INDEX))?;
    root.subdir(STATE_DIRECTORY)?.sync()
}

/// The digest of an environment's index, or `None` if `/usr` is not verified.
pub(super) fn digest(root: &Root) -> Result<Option<Digest>> {
    let file = match root.file(INDEX) {
        Ok(file) => file,
        Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error).context("opening the /usr index"),
    };
    verity::measure(&file)?
        .context("the /usr index is not sealed; stage the change again")
        .map(Some)
}

/// Whether `root` is the running system and booted with its `/usr` verified.
///
/// The kernel command line names the digest of the index that the initramfs
/// mounted, so this stays true if something later unmounts it.
pub(crate) fn is_running(root: &Root) -> Result<bool> {
    let (image, running) = (root.as_file().metadata()?, fs::metadata("/")?);
    if (image.dev(), image.ino()) != (running.dev(), running.ino()) {
        return Ok(false);
    }
    let Some(digest) = digest(root)? else {
        return Ok(false);
    };
    let argument = mount_argument(&digest);
    Ok(fs::read_to_string("/proc/cmdline")
        .context("reading the kernel command line")?
        .split_ascii_whitespace()
        .any(|used| used == argument))
}

/// Remove the index before a transaction makes it stale.
pub(crate) fn invalidate(root: &Root) -> Result<()> {
    if root.exists(INDEX)? {
        root.remove_file(INDEX).context("removing the /usr index")?;
    }
    Ok(())
}

/// The kernel argument that makes systemd mount the index over `/usr` in the
/// initramfs, before it switches to the root.
pub(super) fn mount_argument(digest: &Digest) -> String {
    format!(
        "rd.systemd.mount-extra=/sysroot/{INDEX}:/sysroot/{USR}:composefs:ro,basedir=/sysroot,digest={}",
        hex::encode(digest)
    )
}

/// Space that sealing `files` takes beyond their contents.
pub(super) fn sealing_space(files: usize) -> u64 {
    (files as u64).saturating_mul(SEAL_BYTES)
}

/// What `mount.composefs` expects in the bytes that EROFS leaves unused at the
/// start of an image: a magic number and the format's version.
fn composefs_header() -> [u8; 32] {
    let mut header = [0; 32];
    header[..4].copy_from_slice(&0xd078_629a_u32.to_le_bytes());
    header[4..8].copy_from_slice(&1_u32.to_le_bytes());
    header
}

/// Seal every file in `/usr` and describe the tree as a tar stream.
fn describe(root: &Root, accounted: impl Fn(&str) -> bool, output: &mut File) -> Result<()> {
    let usr = root.subdir(USR)?;
    let mut tar = Tar(BufWriter::new(output));
    let mut links = BTreeMap::<_, String>::new();
    let mut unexpected = Vec::new();
    let top = rustix::fs::fstat(usr.as_file())?;
    tar.entry(".", &top, Content::Directory, &tree::xattrs(usr.as_file())?)?;
    usr.walk(None, |name, entry, info| {
        let path = format!("{USR}/{name}");
        if !accounted(&path) {
            unexpected.push(path);
            return Ok(false);
        }
        let mut add = || -> Result<()> {
            let kind = FileType::from_raw_mode(info.st_mode);
            if kind != FileType::Directory && info.st_nlink > 1 {
                if let Some(first) = links.get(&info.st_ino) {
                    return tar.entry(name, info, Content::Hardlink(first.as_bytes()), &[]);
                }
                links.insert(info.st_ino, name.to_owned());
            }
            let mut xattrs = tree::xattrs(entry)?;
            ensure!(
                !xattrs
                    .iter()
                    .any(|(name, _)| name.starts_with(b"trusted.overlay.")),
                "it has overlayfs attributes, which would redirect its contents"
            );
            match kind {
                FileType::Directory => tar.entry(name, info, Content::Directory, &xattrs),
                FileType::Symlink => {
                    let target = readlinkat(entry, "", Vec::new())?;
                    tar.entry(name, info, Content::Symlink(target.as_bytes()), &xattrs)
                }
                FileType::RegularFile => {
                    // An empty file has no contents to look up.
                    if info.st_size > 0 {
                        let digest = verity::seal(&File::open(Root::fd_path(entry))?)?;
                        xattrs.push((b"trusted.overlay.metacopy".to_vec(), metacopy(&digest)));
                        xattrs.push((
                            b"trusted.overlay.redirect".to_vec(),
                            format!("/{path}").into_bytes(),
                        ));
                    }
                    tar.entry(name, info, Content::File, &xattrs)
                }
                _ => bail!("/usr cannot hold a special file"),
            }
        };
        add().with_context(|| format!("indexing /{path}"))?;
        Ok(true)
    })?;
    if !unexpected.is_empty() {
        let more = match unexpected.len().saturating_sub(NAMED_PATHS) {
            0 => String::new(),
            more => format!(" and {more} more"),
        };
        unexpected.truncate(NAMED_PATHS);
        bail!(
            "no package or trigger accounts for /{}{more}. Remove what you added to /usr, or \
             package it, then retry",
            unexpected.join(", /")
        );
    }
    tar.finish()
}

/// The overlayfs attribute that requires a file's contents to have `digest`.
fn metacopy(digest: &Digest) -> Vec<u8> {
    // Version 0, the attribute's length, no flags, and SHA-256.
    let mut value = vec![0, 36, 0, 1];
    value.extend_from_slice(digest);
    value
}

enum Content<'a> {
    Directory,
    /// A file whose contents stay out of the stream.
    File,
    Symlink(&'a [u8]),
    Hardlink(&'a [u8]),
}

/// Writes the pax tar stream that `mkfs.erofs --tar=headerball` reads.
struct Tar<W>(W);

impl<W: Write> Tar<W> {
    fn entry(
        &mut self,
        path: &str,
        info: &Stat,
        content: Content<'_>,
        xattrs: &[tree::Xattr],
    ) -> Result<()> {
        let (kind, size, target): (_, _, &[u8]) = match content {
            Content::Directory => (b'5', 0, b""),
            Content::File => (b'0', info.st_size as u64, b""),
            Content::Symlink(target) => (b'2', 0, target),
            Content::Hardlink(target) => (b'1', 0, target),
        };
        let mut header = Header::new(kind, info.st_mode & 0o7777);
        let mut records = Vec::new();
        header.text(0..100, path.as_bytes(), "path", &mut records);
        header.text(157..257, target, "linkpath", &mut records);
        header.number(108..116, info.st_uid.into(), "uid", &mut records);
        header.number(116..124, info.st_gid.into(), "gid", &mut records);
        header.number(124..136, size, "size", &mut records);
        for (name, value) in xattrs {
            record(
                &mut records,
                &[b"SCHILY.xattr.", name.as_slice()].concat(),
                value,
            );
        }
        if !records.is_empty() {
            let mut extended = Header::new(b'x', 0o644);
            extended.number(124..136, records.len() as u64, "size", &mut Vec::new());
            self.0.write_all(&extended.finish())?;
            records.resize(records.len().next_multiple_of(512), 0);
            self.0.write_all(&records)?;
        }
        self.0.write_all(&header.finish())?;
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        self.0.write_all(&[0; 1024])?;
        self.0.flush()?;
        Ok(())
    }
}

/// A ustar header. Fields too long for it go to pax records instead.
struct Header([u8; 512]);

impl Header {
    fn new(kind: u8, mode: u32) -> Self {
        let mut header = [0; 512];
        header[100..107].copy_from_slice(format!("{mode:07o}").as_bytes());
        header[136..147].copy_from_slice(b"00000000000");
        header[156] = kind;
        header[257..265].copy_from_slice(b"ustar\x0000");
        Self(header)
    }

    fn text(
        &mut self,
        field: std::ops::Range<usize>,
        value: &[u8],
        name: &str,
        records: &mut Vec<u8>,
    ) {
        match self.0[field].get_mut(..value.len()) {
            Some(field) => field.copy_from_slice(value),
            None => record(records, name.as_bytes(), value),
        }
    }

    fn number(
        &mut self,
        field: std::ops::Range<usize>,
        value: u64,
        name: &str,
        records: &mut Vec<u8>,
    ) {
        let digits = field.len() - 1;
        let octal = format!("{value:0digits$o}");
        if octal.len() == digits {
            self.0[field][..digits].copy_from_slice(octal.as_bytes());
        } else {
            record(records, name.as_bytes(), value.to_string().as_bytes());
        }
    }

    fn finish(mut self) -> [u8; 512] {
        self.0[148..156].fill(b' ');
        let sum: u32 = self.0.iter().map(|&byte| u32::from(byte)).sum();
        self.0[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
        self.0
    }
}

/// Append a pax record, which starts with its own length.
fn record(records: &mut Vec<u8>, name: &[u8], value: &[u8]) {
    // A space, an equals sign and a newline.
    let rest = name.len() + value.len() + 3;
    let mut length = rest;
    while length != rest + length.to_string().len() {
        length = rest + length.to_string().len();
    }
    records.extend_from_slice(length.to_string().as_bytes());
    records.push(b' ');
    records.extend_from_slice(name);
    records.push(b'=');
    records.extend_from_slice(value);
    records.push(b'\n');
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn pax_records_count_their_own_length() {
        for (value, length) in [(0, 5), (4, 9), (5, 11), (92, 98), (93, 99), (94, 101)] {
            let mut records = Vec::new();
            record(&mut records, b"a", &vec![b'x'; value]);
            assert_eq!(records.len(), length, "value of {value} bytes");
            assert!(records.starts_with(format!("{length} a=").as_bytes()));
        }
    }

    /// Needs fs-verity, as on Btrfs, so it does nothing on a build directory
    /// without it.
    #[test]
    fn the_index_covers_every_file_and_only_accounted_ones() -> Result<()> {
        let temp = tempfile::tempdir_in(Path::new(env!("CARGO_MANIFEST_DIR")).join("target"))?;
        let probe = temp.path().join("probe");
        fs::write(&probe, "probe")?;
        if let Err(error) = verity::seal(&File::open(&probe)?) {
            eprintln!("skipped: {error:#}");
            return Ok(());
        }
        let build = |name: &str, contents: &str| -> Result<Root> {
            let root = temp.path().join(name);
            fs::create_dir_all(root.join(".cps/stage"))?;
            fs::create_dir_all(root.join("usr/bin"))?;
            fs::write(root.join("usr/bin/tool"), contents)?;
            fs::write(root.join("usr/empty"), "")?;
            fs::hard_link(root.join("usr/bin/tool"), root.join("usr/bin/alias"))?;
            symlink("tool", root.join("usr/bin/link"))?;
            fs::write(root.join("usr").join("n".repeat(150)), "long name")?;
            Root::open(&root)
        };
        let index = |name: &str, root: &Root| write(&temp.path().join(name), root, |_| true);

        let first = build("first", "contents")?;
        assert_eq!(digest(&first)?, None);
        index("first", &first)?;
        let expected = digest(&first)?.context("missing index")?;
        // Sealing again changes nothing, and another root gives the same index.
        index("first", &first)?;
        assert_eq!(digest(&first)?, Some(expected));
        let second = build("second", "contents")?;
        index("second", &second)?;
        assert_eq!(digest(&second)?, Some(expected));
        let changed = build("changed", "Contents")?;
        index("changed", &changed)?;
        assert_ne!(digest(&changed)?, Some(expected));

        let sealed = temp.path().join("first/usr/bin/tool");
        assert!(fs::write(&sealed, "tampered").is_err());
        assert_eq!(fs::read_to_string(&sealed)?, "contents");

        invalidate(&first)?;
        assert_eq!(digest(&first)?, None);
        let error = write(&temp.path().join("first"), &first, |path| {
            path != "usr/empty"
        })
        .expect_err("an unaccounted file was indexed");
        assert!(format!("{error:#}").contains("accounts for /usr/empty."));
        assert_eq!(digest(&first)?, None);
        Ok(())
    }
}
