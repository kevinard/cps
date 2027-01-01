use std::{collections::BTreeMap, ffi::OsStr, fs::File, os::unix::ffi::OsStrExt};

use anyhow::{Context, Result, bail};
use rustix::{
    buffer::spare_capacity,
    fs::{FileType, Stat, fstat, getxattr, listxattr, readlinkat},
    io::Errno,
};
use sha2::{Digest, Sha256};

use crate::{image::root::Root, model::digest_reader};

/// Fingerprint the staged root independently of inode numbers and timestamps.
pub(super) fn digest(root: &Root) -> Result<String> {
    let mut hash = Sha256::new();
    hash.update(b"cps-export-tree-v1\0");
    let mut links = BTreeMap::<_, String>::new();

    let mut add = |path: &str, entry: &File, info: &Stat| -> Result<bool> {
        let kind = FileType::from_raw_mode(info.st_mode);
        field(&mut hash, path.as_bytes());
        hash.update(info.st_mode.to_le_bytes());
        hash.update(info.st_uid.to_le_bytes());
        hash.update(info.st_gid.to_le_bytes());
        if kind != FileType::Directory && info.st_nlink > 1 {
            let identity = (info.st_dev, info.st_ino);
            if let Some(first) = links.get(&identity) {
                hash.update([1]);
                field(&mut hash, first.as_bytes());
                return Ok(true);
            }
            links.insert(identity, path.to_owned());
        }
        hash.update([0]);
        let pinned = Root::fd_path(entry);
        match kind {
            FileType::RegularFile => {
                hash.update(digest_reader(File::open(&pinned)?)?.as_bytes());
            }
            FileType::Symlink => {
                field(&mut hash, readlinkat(entry, "", Vec::new())?.as_bytes());
            }
            FileType::Directory => {}
            _ => bail!("cannot fingerprint special file {path:?}"),
        }
        let attrs = xattrs(entry).with_context(|| format!("inspecting {path:?}"))?;
        hash.update((attrs.len() as u64).to_le_bytes());
        for (name, value) in attrs {
            field(&mut hash, &name);
            field(&mut hash, &value);
        }
        Ok(true)
    };
    add("", root.as_file(), &fstat(root.as_file())?)?;
    root.walk(None, add)?;
    Ok(hex::encode(hash.finalize()))
}

/// The name and value of an extended attribute.
pub(super) type Xattr = (Vec<u8>, Vec<u8>);

/// The extended attributes of an entry opened with `O_PATH`, which pins a
/// symlink as well as files and directories, sorted by name.
pub(super) fn xattrs(entry: &File) -> Result<Vec<Xattr>> {
    let pinned = Root::fd_path(entry);
    // Linux caps both the list of names and each individual value at 64 KiB.
    let mut names = Vec::with_capacity(64 * 1024);
    match listxattr(&pinned, spare_capacity(&mut names)) {
        Ok(_) | Err(Errno::NOTSUP) => {}
        Err(error) => return Err(error).context("listing extended attributes"),
    }
    let mut attrs = names
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .map(|name| {
            let mut value = Vec::with_capacity(64 * 1024);
            getxattr(&pinned, OsStr::from_bytes(name), spare_capacity(&mut value))
                .context("reading an extended attribute")?;
            value.shrink_to_fit();
            Ok((name.to_vec(), value))
        })
        .collect::<Result<Vec<_>>>()?;
    attrs.sort_unstable();
    Ok(attrs)
}

fn field(hash: &mut Sha256, value: &[u8]) {
    hash.update((value.len() as u64).to_le_bytes());
    hash.update(value);
}
