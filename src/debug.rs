//! Debug deltas for relocatable ELF objects and static archives.
//!
//! The delta retains the original file layout and removed debug information,
//! referring to identical sections in the stripped file instead of duplicating
//! code or LTO data. Restoring the original bytes also preserves archive indexes,
//! member order, duplicate names, ELF groups, and debug relocations.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::fs::{FileExt, PermissionsExt},
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use object::{Object, ObjectSection, ReadCache, ReadRef, read::archive::ArchiveFile};
use rustix::fs::{AtFlags, Mode, OFlags, ResolveFlags, fstatvfs, openat2, renameat, unlinkat};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

// Header: magic/version, original size (LE u64), base SHA-256, original SHA-256.
// The remaining bytes are a zstd stream of records:
//   0, length (LE u64), literal bytes
//   1, length (LE u64), offset in stripped file (LE u64)
// Records cover the original file in order, with no terminator or trailing data.
const MAGIC: &[u8; 8] = b"CPSDBG\0\x01";

/// The largest file `cps debug restore` writes unless told otherwise: the
/// default largest file a build may produce.
pub(crate) const RESTORE_LIMIT: u64 = crate::build::FILE_BYTES;

/// Bytes read at a time when comparing, copying, or hashing file ranges, so
/// no whole object is held in memory.
const CHUNK: usize = 64 * 1024;

struct Reference {
    original: u64,
    stripped: u64,
    size: u64,
}

/// An ELF object inside a file: its headers, the file, and where it starts.
struct Part<'a, R> {
    data: R,
    file: &'a File,
    offset: u64,
}

fn elf_references<'a, R: ReadRef<'a>>(
    original: Part<'_, R>,
    stripped: Part<'_, R>,
    references: &mut Vec<Reference>,
) -> Result<()> {
    let original_file = object::File::parse(original.data)?;
    let stripped_file = object::File::parse(stripped.data)?;
    let mut sections = BTreeMap::<_, Vec<_>>::new();
    for section in stripped_file.sections() {
        if let Some((offset, size)) = section.file_range() {
            sections
                .entry((section.name_bytes()?, size))
                .or_default()
                .push(stripped.offset + offset);
        }
    }
    for section in original_file.sections() {
        let Some((offset, size)) = section.file_range() else {
            continue;
        };
        if size == 0 {
            continue;
        }
        let Some(candidates) = sections.get(&(section.name_bytes()?, size)) else {
            continue;
        };
        let start = original.offset + offset;
        for &base in candidates {
            if same_range(original.file, start, stripped.file, base, size)? {
                references.push(Reference {
                    original: start,
                    stripped: base,
                    size,
                });
                break;
            }
        }
    }
    Ok(())
}

/// Whether two file ranges of `size` bytes hold the same bytes.
fn same_range(left: &File, left_at: u64, right: &File, right_at: u64, size: u64) -> Result<bool> {
    let (mut a, mut b) = (vec![0; CHUNK], vec![0; CHUNK]);
    let mut done = 0;
    while done < size {
        let length = (size - done).min(CHUNK as u64) as usize;
        left.read_exact_at(&mut a[..length], left_at + done)?;
        right.read_exact_at(&mut b[..length], right_at + done)?;
        if a[..length] != b[..length] {
            return Ok(false);
        }
        done += length as u64;
    }
    Ok(true)
}

fn references(original: &File, stripped: &File) -> Result<Vec<Reference>> {
    let original_data = ReadCache::new(original);
    let stripped_data = ReadCache::new(stripped);
    let mut references = Vec::new();
    if original_data.read_bytes_at(0, 8).ok() == Some(b"!<arch>\n".as_slice()) {
        let original_archive = ArchiveFile::parse(&original_data)?;
        let stripped_archive = ArchiveFile::parse(&stripped_data)?;
        let original_members = original_archive
            .members()
            .collect::<object::Result<Vec<_>>>()?;
        let stripped_members = stripped_archive
            .members()
            .collect::<object::Result<Vec<_>>>()?;
        ensure!(
            original_members.len() == stripped_members.len(),
            "stripping changed the archive member count"
        );
        for (original_member, stripped_member) in original_members.iter().zip(&stripped_members) {
            ensure!(
                original_member.name() == stripped_member.name(),
                "stripping changed the archive member order"
            );
            let (original_offset, original_size) = original_member.file_range();
            let (stripped_offset, stripped_size) = stripped_member.file_range();
            elf_references(
                Part {
                    data: original_data.range(original_offset, original_size),
                    file: original,
                    offset: original_offset,
                },
                Part {
                    data: stripped_data.range(stripped_offset, stripped_size),
                    file: stripped,
                    offset: stripped_offset,
                },
                &mut references,
            )?;
        }
    } else {
        let whole = |data, file| Part {
            data,
            file,
            offset: 0,
        };
        elf_references(
            whole(&original_data, original),
            whole(&stripped_data, stripped),
            &mut references,
        )?;
    }
    references.sort_unstable_by_key(|reference| reference.original);
    Ok(references)
}

fn sha256(file: &File) -> Result<[u8; 32]> {
    let mut reader = file;
    reader.rewind()?;
    let mut hasher = Sha256::new();
    io::copy(&mut reader, &mut hasher)?;
    Ok(hasher.finalize().into())
}

fn copy_range(file: &File, offset: u64, size: u64, writer: &mut impl Write) -> Result<()> {
    let mut buffer = vec![0; CHUNK];
    let mut done = 0;
    while done < size {
        let length = (size - done).min(CHUNK as u64) as usize;
        file.read_exact_at(&mut buffer[..length], offset + done)?;
        writer.write_all(&buffer[..length])?;
        done += length as u64;
    }
    Ok(())
}

fn write_delta(original: &File, stripped: &File, mut writer: impl Write) -> Result<()> {
    let references = references(original, stripped)?;
    let size = original.metadata()?.len();
    writer.write_all(MAGIC)?;
    writer.write_all(&size.to_le_bytes())?;
    writer.write_all(&sha256(stripped)?)?;
    writer.write_all(&sha256(original)?)?;
    let mut encoder = zstd::stream::write::Encoder::new(writer, 9)?;
    let mut cursor = 0;
    for reference in references {
        // Overlapping ELF sections are unusual but need not prevent an exact
        // restoration: retain overlapping bytes in the surrounding literals.
        if reference.original < cursor {
            continue;
        }
        if reference.original > cursor {
            let length = reference.original - cursor;
            encoder.write_all(&[0])?;
            encoder.write_all(&length.to_le_bytes())?;
            copy_range(original, cursor, length, &mut encoder)?;
        }
        encoder.write_all(&[1])?;
        encoder.write_all(&reference.size.to_le_bytes())?;
        encoder.write_all(&reference.stripped.to_le_bytes())?;
        cursor = reference.original + reference.size;
    }
    if cursor < size {
        encoder.write_all(&[0])?;
        encoder.write_all(&(size - cursor).to_le_bytes())?;
        copy_range(original, cursor, size - cursor, &mut encoder)?;
    }
    encoder.finish()?;
    Ok(())
}

/// Replace `original`, the deterministic objcopy unstripped copy named
/// `name` in `directory`, with its debug delta against `stripped`. Both
/// files stream from disk. Returns the delta, now named `name`.
pub(crate) fn create_delta(
    stripped: &File,
    original: &File,
    directory: &File,
    name: &str,
) -> Result<File> {
    let temporary = format!(".{name}.cps-delta");
    let delta = File::from(openat2(
        directory,
        &temporary,
        OFlags::CREATE | OFlags::EXCL | OFlags::RDWR | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
    )?);
    if let Err(error) = write_delta(original, stripped, &delta) {
        unlinkat(directory, &temporary, AtFlags::empty())?;
        return Err(error);
    }
    renameat(directory, &temporary, directory, name)?;
    Ok(delta)
}

fn read_u64(reader: &mut impl Read) -> Result<u64> {
    let mut bytes = [0; 8];
    reader.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

/// A writer that hashes what passes through it, so the restored bytes are
/// checked without reading them back.
struct Hashed<W> {
    inner: W,
    hasher: Sha256,
}

impl<W: Write> Write for Hashed<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.hasher.update(&buf[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn restore(stripped: &mut File, symbols: impl Read, output: &mut File, limit: u64) -> Result<()> {
    let mut symbols = symbols;
    let mut magic = [0; 8];
    symbols.read_exact(&mut magic)?;
    ensure!(&magic == MAGIC, "unsupported CPS debug delta format");
    let size = read_u64(&mut symbols)?;
    let mut base_hash = [0; 32];
    let mut original_hash = [0; 32];
    symbols.read_exact(&mut base_hash)?;
    symbols.read_exact(&mut original_hash)?;
    ensure!(
        sha256(stripped)? == base_hash,
        "debug delta does not match the stripped file"
    );
    // The size is not authenticated until the hash matches at the end, so
    // refuse an implausible one before writing anything.
    ensure!(
        size <= limit,
        "the restored file would be {size} bytes, more than the limit of {limit}; \
         pass --max-size to allow it"
    );
    let free = fstatvfs(&*output)
        .map(|info| info.f_bavail.saturating_mul(info.f_frsize))
        .context("checking free space for the restored file")?;
    ensure!(
        size <= free,
        "the restored file needs {size} bytes, but only {free} are free"
    );
    let base_size = stripped.metadata()?.len();
    let mut decoder = zstd::stream::read::Decoder::new(symbols)?;
    decoder.window_log_max(27)?;
    let mut output = Hashed {
        inner: output,
        hasher: Sha256::new(),
    };
    let mut written = 0;
    while written < size {
        let mut tag = [0];
        decoder.read_exact(&mut tag)?;
        let length = read_u64(&mut decoder)?;
        ensure!(
            length > 0 && length <= size - written,
            "invalid debug delta length"
        );
        let copied = match tag[0] {
            0 => io::copy(&mut decoder.by_ref().take(length), &mut output)?,
            1 => {
                let offset = read_u64(&mut decoder)?;
                ensure!(
                    offset <= base_size && length <= base_size - offset,
                    "debug delta reference is outside the stripped file"
                );
                stripped.seek(SeekFrom::Start(offset))?;
                io::copy(&mut Read::by_ref(stripped).take(length), &mut output)?
            }
            _ => bail!("invalid debug delta record"),
        };
        ensure!(copied == length, "truncated debug delta data");
        written += length;
    }
    ensure!(decoder.read(&mut [0])? == 0, "trailing debug delta data");
    ensure!(
        output.hasher.finalize().as_slice() == original_hash,
        "restored debug file checksum mismatch"
    );
    Ok(())
}

/// Restore an unstripped object or archive from its installed file and debug
/// delta. The output must be a new path; both inputs remain untouched. Hashes
/// bind the symbols to the exact stripped file and verify the restored bytes,
/// and the output may not exceed `limit` bytes.
pub(crate) fn restore_debug(
    stripped: &Path,
    symbols: &Path,
    output: &Path,
    limit: u64,
) -> Result<()> {
    let mut stripped = File::open(stripped)
        .with_context(|| format!("opening stripped file {}", stripped.display()))?;
    let symbols = File::open(symbols)
        .with_context(|| format!("opening debug delta {}", symbols.display()))?;
    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut restored = NamedTempFile::new_in(parent)?;
    restore(&mut stripped, symbols, restored.as_file_mut(), limit)
        .with_context(|| format!("restoring debug information to {}", output.display()))?;
    restored
        .as_file()
        .set_permissions(fs::Permissions::from_mode(
            stripped.metadata()?.permissions().mode() & 0o777,
        ))?;
    restored.persist_noclobber(output).with_context(|| {
        format!(
            "creating restored file {} (output must not exist)",
            output.display()
        )
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn delta(base: &[u8], original: &[u8], records: &[u8]) -> Result<Vec<u8>> {
        let mut bytes = MAGIC.to_vec();
        bytes.extend_from_slice(&(original.len() as u64).to_le_bytes());
        bytes.extend_from_slice(&Sha256::digest(base));
        bytes.extend_from_slice(&Sha256::digest(original));
        bytes.extend_from_slice(&zstd::stream::encode_all(records, 9)?);
        Ok(bytes)
    }

    fn reference(offset: u64, length: u64) -> Vec<u8> {
        let mut bytes = vec![1];
        bytes.extend_from_slice(&length.to_le_bytes());
        bytes.extend_from_slice(&offset.to_le_bytes());
        bytes
    }

    #[test]
    fn restoration_verifies_both_hashes_and_preserves_existing_files() -> Result<()> {
        let work = tempfile::tempdir()?;
        let base = work.path().join("base.o");
        let symbols = work.path().join("base.o.cps-debug");
        let output = work.path().join("restored.o");
        fs::write(&base, b"CODE")?;
        let mut records = reference(0, 4);
        records.push(0);
        records.extend_from_slice(&5u64.to_le_bytes());
        records.extend_from_slice(b"DEBUG");
        fs::write(&symbols, delta(b"CODE", b"CODEDEBUG", &records)?)?;
        restore_debug(&base, &symbols, &output, RESTORE_LIMIT)?;
        assert_eq!(fs::read(&output)?, b"CODEDEBUG");
        assert!(restore_debug(&base, &symbols, &output, RESTORE_LIMIT).is_err());
        assert_eq!(fs::read(&output)?, b"CODEDEBUG");
        assert!(restore_debug(&base, &symbols, &base, RESTORE_LIMIT).is_err());
        assert_eq!(fs::read(&base)?, b"CODE");

        fs::remove_file(&output)?;
        fs::write(&base, b"WRONG")?;
        let error = restore_debug(&base, &symbols, &output, RESTORE_LIMIT).unwrap_err();
        assert!(format!("{error:#}").contains("does not match the stripped file"));
        assert!(!output.exists());

        fs::write(&base, b"CODE")?;
        *records.last_mut().unwrap() = b'!';
        fs::write(&symbols, delta(b"CODE", b"CODEDEBUG", &records)?)?;
        let error = restore_debug(&base, &symbols, &output, RESTORE_LIMIT).unwrap_err();
        assert!(format!("{error:#}").contains("checksum mismatch"));
        assert!(!output.exists());
        Ok(())
    }

    #[test]
    fn restoration_refuses_an_output_over_the_limit() -> Result<()> {
        let work = tempfile::tempdir()?;
        let base = work.path().join("base.o");
        let symbols = work.path().join("base.o.cps-debug");
        let output = work.path().join("restored.o");
        fs::write(&base, b"CODE")?;
        fs::write(
            &symbols,
            delta(b"CODE", b"CODECODE", &reference(0, 4).repeat(2))?,
        )?;
        let error = restore_debug(&base, &symbols, &output, 7).unwrap_err();
        assert!(format!("{error:#}").contains("--max-size"), "{error:#}");
        assert!(!output.exists());
        restore_debug(&base, &symbols, &output, 8)?;
        assert_eq!(fs::read(&output)?, b"CODECODE");
        Ok(())
    }

    #[test]
    fn invalid_records_never_publish_partial_outputs() -> Result<()> {
        let work = tempfile::tempdir()?;
        let base = work.path().join("base.o");
        let symbols = work.path().join("base.o.cps-debug");
        let output = work.path().join("restored.o");
        fs::write(&base, b"CODE")?;
        let mut trailing = reference(0, 4);
        trailing.push(0);
        for records in [
            reference(u64::MAX, 4),
            reference(1, 4),
            reference(0, u64::MAX),
            reference(0, 0),
            vec![0, 4, 0, 0, 0, 0, 0, 0, 0, b'C'],
            vec![2, 4, 0, 0, 0, 0, 0, 0, 0],
            trailing,
        ] {
            fs::write(&symbols, delta(b"CODE", b"CODE", &records)?)?;
            assert!(restore_debug(&base, &symbols, &output, RESTORE_LIMIT).is_err());
            assert!(!output.exists());
        }
        Ok(())
    }
}
