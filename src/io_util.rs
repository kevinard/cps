//! Fast reusable I/O buffers, thread-local Zstandard contexts, and open
//! repository directory handles.
//!
//! Allocating a 128 KiB buffer or a multi-megabyte Zstandard context per file
//! dominates CPU time when processing hundreds of thousands of small objects.
//! Keeping one buffer and one compression/decompression context per worker
//! thread eliminates those allocations without shared locking.

use std::{
    cell::RefCell,
    fs::File,
    io::{self, Read, Write},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use rustix::fs::{Mode, OFlags, ResolveFlags, open, openat2};
use sha2::{Digest, Sha256};
use zstd::stream::raw::{CParameter, DParameter, Decoder, Encoder, InBuffer, Operation, OutBuffer};

/// Buffer size for streaming copies and hashes: large enough to amortize
/// syscalls on multi-megabyte files while staying thread-local (never freed
/// back to the OS per file).
pub(crate) const IO_BUF_SIZE: usize = 128 * 1024;

thread_local! {
    static IO_BUF: RefCell<Vec<u8>> = RefCell::new(vec![0u8; IO_BUF_SIZE]);
    static ZSTD_IN_BUF: RefCell<Vec<u8>> = RefCell::new(vec![0u8; IO_BUF_SIZE]);
    static ZSTD_OUT_BUF: RefCell<Vec<u8>> = RefCell::new(vec![0u8; IO_BUF_SIZE]);
    static ZSTD_ENCODER: RefCell<Option<Encoder<'static>>> = const { RefCell::new(None) };
    static ZSTD_DECODER: RefCell<Option<Decoder<'static>>> = const { RefCell::new(None) };
}

/// Borrow the thread-local I/O scratch buffer.
pub(crate) fn with_io_buf<T>(f: impl FnOnce(&mut [u8]) -> T) -> T {
    IO_BUF.with(|cell| {
        if let Ok(mut buf) = cell.try_borrow_mut() {
            f(&mut buf)
        } else {
            // Re-entrant fallback (rare): allocate a local buffer.
            let mut buf = vec![0u8; IO_BUF_SIZE];
            f(&mut buf)
        }
    })
}

/// Copy all bytes from `source` to `destination` using the thread-local 128 KiB
/// buffer, retrying interrupted reads.
pub(crate) fn copy_buffered(
    source: &mut impl Read,
    destination: &mut impl Write,
) -> io::Result<u64> {
    with_io_buf(|buf| {
        let mut total = 0u64;
        loop {
            match source.read(buf) {
                Ok(0) => return Ok(total),
                Ok(count) => {
                    destination.write_all(&buf[..count])?;
                    total += count as u64;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    })
}

/// Copy from `source` to `destination` while computing the SHA-256 of the exact
/// bytes written. Returns `(bytes_copied, sha256_hex)`.
pub(crate) fn copy_and_hash(
    source: &mut impl Read,
    destination: &mut impl Write,
) -> io::Result<(u64, String)> {
    with_io_buf(|buf| {
        let mut hasher = Sha256::new();
        let mut total = 0u64;
        loop {
            match source.read(buf) {
                Ok(0) => return Ok((total, hex::encode(hasher.finalize()))),
                Ok(count) => {
                    let chunk = &buf[..count];
                    hasher.update(chunk);
                    destination.write_all(chunk)?;
                    total += count as u64;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    })
}

/// Hash all bytes from `source` using the thread-local 128 KiB buffer.
pub(crate) fn hash_reader(mut source: impl Read) -> io::Result<(u64, String)> {
    with_io_buf(|buf| {
        let mut hasher = Sha256::new();
        let mut total = 0u64;
        loop {
            match source.read(buf) {
                Ok(0) => return Ok((total, hex::encode(hasher.finalize()))),
                Ok(count) => {
                    hasher.update(&buf[..count]);
                    total += count as u64;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    })
}

/// Borrow or initialize the thread-local Zstandard streaming encoder.
fn with_encoder<T>(
    level: i32,
    window_log: Option<u32>,
    pledged_src_size: Option<u64>,
    f: impl FnOnce(&mut Encoder<'static>) -> Result<T>,
) -> Result<T> {
    let run = |encoder: &mut Encoder<'static>| -> Result<T> {
        encoder.reinit()?;
        encoder.set_parameter(CParameter::CompressionLevel(level))?;
        if let Some(wlog) = window_log {
            encoder.set_parameter(CParameter::WindowLog(wlog))?;
        } else {
            encoder.set_parameter(CParameter::WindowLog(0))?;
        }
        encoder.set_pledged_src_size(pledged_src_size)?;
        f(encoder)
    };
    ZSTD_ENCODER.with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut() {
            let encoder = match slot.as_mut() {
                Some(encoder) => encoder,
                None => slot.insert(Encoder::new(level)?),
            };
            run(encoder)
        } else {
            let mut encoder = Encoder::new(level)?;
            run(&mut encoder)
        }
    })
}

/// Borrow or initialize the thread-local Zstandard streaming decoder.
fn with_decoder<T>(
    window_log_max: Option<u32>,
    f: impl FnOnce(&mut Decoder<'static>) -> Result<T>,
) -> Result<T> {
    let run = |decoder: &mut Decoder<'static>| -> Result<T> {
        decoder.reinit()?;
        if let Some(wlog) = window_log_max {
            decoder.set_parameter(DParameter::WindowLogMax(wlog))?;
        } else {
            decoder.set_parameter(DParameter::WindowLogMax(0))?;
        }
        f(decoder)
    };
    ZSTD_DECODER.with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut() {
            let decoder = match slot.as_mut() {
                Some(decoder) => decoder,
                None => slot.insert(Decoder::new()?),
            };
            run(decoder)
        } else {
            let mut decoder = Decoder::new()?;
            run(&mut decoder)
        }
    })
}

fn with_zstd_bufs<T>(f: impl FnOnce(&mut [u8], &mut [u8]) -> T) -> T {
    ZSTD_IN_BUF.with(|in_cell| {
        ZSTD_OUT_BUF.with(|out_cell| {
            if let (Ok(mut in_buf), Ok(mut out_buf)) =
                (in_cell.try_borrow_mut(), out_cell.try_borrow_mut())
            {
                f(&mut in_buf, &mut out_buf)
            } else {
                let mut in_buf = vec![0u8; IO_BUF_SIZE];
                let mut out_buf = vec![0u8; IO_BUF_SIZE];
                f(&mut in_buf, &mut out_buf)
            }
        })
    })
}

/// Compress `source` into `destination` using the thread-local Zstandard
/// context without per-call CCtx allocation.
pub(crate) fn compress_stream(
    source: &mut impl Read,
    destination: &mut impl Write,
    level: i32,
    window_log: Option<u32>,
    pledged_src_size: Option<u64>,
) -> Result<()> {
    with_encoder(level, window_log, pledged_src_size, |encoder| {
        with_zstd_bufs(|in_buf, out_buf| {
            loop {
                let count = match source.read(in_buf) {
                    Ok(0) => break,
                    Ok(count) => count,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error.into()),
                };
                let mut input = InBuffer::around(&in_buf[..count]);
                while input.pos() < count {
                    let mut output = OutBuffer::around(out_buf);
                    encoder.run(&mut input, &mut output)?;
                    let written = output.as_slice();
                    if !written.is_empty() {
                        destination.write_all(written)?;
                    }
                }
            }
            loop {
                let mut output = OutBuffer::around(out_buf);
                let remaining = encoder.finish(&mut output, true)?;
                let written = output.as_slice();
                if !written.is_empty() {
                    destination.write_all(written)?;
                }
                if remaining == 0 {
                    break;
                }
            }
            Ok(())
        })
    })
}

/// Decompress `source` into `destination` using the thread-local Zstandard
/// context, enforcing `window_log_max` and verifying exact output length when
/// `expected_len` is given (or a maximum `limit` when `exact` is false).
pub(crate) fn decompress_stream(
    source: &mut impl Read,
    destination: &mut impl Write,
    window_log_max: Option<u32>,
    limit: u64,
    exact: bool,
) -> Result<u64> {
    with_decoder(window_log_max, |decoder| {
        with_zstd_bufs(|in_buf, out_buf| {
            let mut total = 0u64;
            let mut saw_frame = false;
            let mut finished = false;
            loop {
                let count = match source.read(in_buf) {
                    Ok(0) => break,
                    Ok(count) => count,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error.into()),
                };
                saw_frame = true;
                let mut input = InBuffer::around(&in_buf[..count]);
                while input.pos() < count {
                    let mut output = OutBuffer::around(out_buf);
                    let hint = decoder.run(&mut input, &mut output)?;
                    let written = output.as_slice();
                    if !written.is_empty() {
                        total = total
                            .checked_add(written.len() as u64)
                            .filter(|&n| n <= limit)
                            .context("decompressed data exceeds length limit")?;
                        destination.write_all(written)?;
                    }
                    finished = hint == 0;
                    if finished && input.pos() < count {
                        // A second concatenated frame or trailing data follows:
                        // reinit lets zstd decode valid concatenated frames and
                        // reject garbage.
                        decoder.reinit()?;
                        if let Some(wlog) = window_log_max {
                            decoder.set_parameter(DParameter::WindowLogMax(wlog))?;
                        }
                        finished = false;
                    }
                }
            }
            ensure!(!saw_frame || finished, "truncated zstd stream");
            ensure!(
                !exact || total == limit,
                "decompressed payload length mismatch"
            );
            Ok(total)
        })
    })
}

/// Compress an in-memory byte slice using the thread-local Zstandard context.
pub(crate) fn compress_bytes(input: &[u8], level: i32) -> Result<Vec<u8>> {
    let mut output = Vec::with_capacity((input.len() / 2).max(64));
    let mut cursor = input;
    compress_stream(
        &mut cursor,
        &mut output,
        level,
        None,
        Some(input.len() as u64),
    )?;
    Ok(output)
}

/// Decompress an in-memory Zstandard slice up to `limit` bytes using the
/// thread-local Zstandard context.
pub(crate) fn decompress_bytes(input: &[u8], limit: u64) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    let mut cursor = input;
    decompress_stream(&mut cursor, &mut output, None, limit, false)?;
    Ok(output)
}

/// Whether `header` begins with a magic signature of an already-compressed
/// format where Zstandard compression almost never reduces size.
pub(crate) fn looks_incompressible(header: &[u8]) -> bool {
    header.starts_with(b"\x28\xb5\x2f\xfd") // zstd
        || header.starts_with(b"\xfd7zXZ\x00") // xz
        || header.starts_with(b"\x1f\x8b") // gzip
        || header.starts_with(b"BZh") // bzip2
        || header.starts_with(b"\x04\x22\x4d\x18") // lz4
        || header.starts_with(b"\x89PNG\r\n\x1a\n") // png
        || header.starts_with(b"\xff\xd8\xff") // jpeg
        || header.starts_with(b"wOF2") // woff2
        || header.starts_with(b"PK\x03\x04") // zip / jar / wheel
}

/// A lightweight, thread-safe open directory handle for reading content-addressed
/// repository objects without reopening the repository root or cloning account/
/// SELinux handles per object.
pub(crate) struct RepoDir(File);

impl RepoDir {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let fd = open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .with_context(|| format!("opening repository {}", path.display()))?;
        Ok(Self(fd.into()))
    }

    pub(crate) fn from_file(file: File) -> Self {
        Self(file)
    }

    /// Open a regular file beneath this directory without following symlinks or
    /// crossing filesystems.
    pub(crate) fn file(&self, path: &str) -> Result<File> {
        crate::model::validate_path(path)?;
        let file: File = openat2(
            &self.0,
            path,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
        )
        .with_context(|| format!("opening {path}"))?
        .into();
        ensure!(file.metadata()?.is_file(), "{path} is not a regular file");
        Ok(file)
    }

    /// Open a regular file if it exists, returning `Ok(None)` when absent.
    pub(crate) fn optional_file(&self, path: &str) -> Result<Option<File>> {
        crate::model::validate_path(path)?;
        match openat2(
            &self.0,
            path,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
        ) {
            Ok(fd) => {
                let file = File::from(fd);
                ensure!(file.metadata()?.is_file(), "{path} is not a regular file");
                Ok(Some(file))
            }
            Err(rustix::io::Errno::NOENT | rustix::io::Errno::NOTDIR) => Ok(None),
            Err(error) => Err(error).with_context(|| format!("opening {path}")),
        }
    }

    pub(crate) fn exists(&self, path: &str) -> bool {
        self.optional_file(path).ok().flatten().is_some()
    }
}
