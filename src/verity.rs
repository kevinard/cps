//! fs-verity: the kernel makes a file read-only for good and checks every
//! block it reads against the file's digest.

use std::fs::File;

use anyhow::{Context, Result, ensure};
use rustix::{
    io::Errno,
    ioctl::{Opcode, Updater, ioctl, opcode},
};

/// An fs-verity digest: SHA-256 over 4 KiB blocks, without a salt.
pub(crate) type Digest = [u8; 32];

const SHA256: u16 = 1;
const BLOCK_SIZE: u32 = 4096;

// Linux UAPI fsverity_enable_arg. The unused fields are zeroed.
#[repr(C)]
struct EnableArgs {
    version: u32,
    hash_algorithm: u32,
    block_size: u32,
    salt_size: u32,
    salt_ptr: u64,
    sig_size: u32,
    reserved1: u32,
    sig_ptr: u64,
    reserved2: [u64; 11],
}

// Linux UAPI fsverity_digest with room for a SHA-256 digest.
#[repr(C)]
struct MeasureArgs {
    algorithm: u16,
    size: u16,
    digest: Digest,
}

const _: () = assert!(size_of::<EnableArgs>() == 128);
const _: () = assert!(size_of::<MeasureArgs>() == 36);

/// Seal a file that no one has open for writing, and return its digest. A
/// file that is already sealed keeps its seal.
pub(crate) fn seal(file: &File) -> Result<Digest> {
    if let Some(digest) = measure(file)? {
        return Ok(digest);
    }
    let mut args = EnableArgs {
        version: 1,
        hash_algorithm: SHA256.into(),
        block_size: BLOCK_SIZE,
        salt_size: 0,
        salt_ptr: 0,
        sig_size: 0,
        reserved1: 0,
        sig_ptr: 0,
        reserved2: [0; 11],
    };
    const ENABLE: Opcode = opcode::write::<EnableArgs>(b'f', 133);
    // SAFETY: FS_IOC_ENABLE_VERITY reads the initialized UAPI buffer, which
    // points to no salt and no signature.
    match unsafe { ioctl(file, Updater::<ENABLE, _>::new(&mut args)) } {
        Ok(()) => {}
        Err(Errno::NOTTY | Errno::OPNOTSUPP) => {
            anyhow::bail!("the filesystem does not support fs-verity")
        }
        Err(error) => return Err(error).context("sealing with fs-verity"),
    }
    measure(file)?.context("the kernel reports no fs-verity digest after sealing")
}

/// The digest the kernel enforces for a file, or `None` if it is not sealed.
pub(crate) fn measure(file: &File) -> Result<Option<Digest>> {
    let mut args = MeasureArgs {
        algorithm: 0,
        size: size_of::<Digest>() as u16,
        digest: [0; 32],
    };
    // The UAPI encodes the size of the header alone, without the digest.
    const MEASURE: Opcode = opcode::read_write::<[u16; 2]>(b'f', 134);
    // SAFETY: FS_IOC_MEASURE_VERITY writes at most `size` bytes of digest
    // after the header.
    match unsafe { ioctl(file, Updater::<MEASURE, _>::new(&mut args)) } {
        Ok(()) => {}
        Err(Errno::NODATA | Errno::NOTTY | Errno::OPNOTSUPP) => return Ok(None),
        Err(error) => return Err(error).context("reading the fs-verity digest"),
    }
    ensure!(
        args.algorithm == SHA256 && usize::from(args.size) == size_of::<Digest>(),
        "the file is sealed with another fs-verity algorithm than SHA-256"
    );
    Ok(Some(args.digest))
}
