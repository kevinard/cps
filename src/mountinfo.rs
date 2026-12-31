use std::{fs, os::unix::ffi::OsStringExt, path::PathBuf};

use anyhow::{Context, Result, ensure};

use crate::image::root::Root;

pub(crate) struct MountRecord<'a> {
    pub id: &'a [u8],
    pub parent: &'a [u8],
    pub device: &'a [u8],
    pub root: &'a [u8],
    pub mount_point: &'a [u8],
    pub options: &'a [u8],
    pub filesystem: Option<&'a [u8]>,
}

impl MountRecord<'_> {
    pub(crate) fn path(&self) -> Result<PathBuf> {
        decode_mount_path(self.mount_point)
    }
}

pub(crate) fn records(bytes: &[u8]) -> impl Iterator<Item = Option<MountRecord<'_>>> {
    bytes
        .split(|&byte| byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| {
            let mut fields = line.split(|&byte| byte == b' ');
            Some(MountRecord {
                id: fields.next()?,
                parent: fields.next()?,
                device: fields.next()?,
                root: fields.next()?,
                mount_point: fields.next()?,
                options: fields.next()?,
                filesystem: fields.skip_while(|field| *field != b"-").nth(1),
            })
        })
}

/// The path of an inactive image, which may contain mounts only at or beneath
/// its `allowed` directories.
pub(crate) fn offline_path(root: &Root, allowed: &[&str]) -> Result<PathBuf> {
    let path = root.offline_path()?;
    let mounts = fs::read("/proc/self/mountinfo").context("checking image mount boundaries")?;
    for record in records(&mounts) {
        let mount = record.context("invalid mountinfo line")?.path()?;
        ensure!(
            mount == path
                || !mount.starts_with(&path)
                || allowed
                    .iter()
                    .any(|directory| mount.starts_with(path.join(directory))),
            "offline image contains a mounted path: {}",
            mount.display()
        );
    }
    Ok(path)
}

fn decode_mount_path(encoded: &[u8]) -> Result<PathBuf> {
    let mut remaining = encoded;
    let mut decoded = Vec::with_capacity(encoded.len());
    while let Some((&first, rest)) = remaining.split_first() {
        if first == b'\\' {
            let escape = rest.get(..3).context("invalid mountinfo escape")?;
            let byte = u8::from_str_radix(std::str::from_utf8(escape)?, 8)?;
            decoded.push(byte);
            remaining = &rest[3..];
        } else {
            decoded.push(first);
            remaining = rest;
        }
    }
    Ok(std::ffi::OsString::from_vec(decoded).into())
}
