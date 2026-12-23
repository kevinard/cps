//! A static debuginfod tree for a publisher repository.
//!
//! `cps repo debuginfod` reads the repository's current signed catalog and
//! writes the read side of the debuginfod HTTP protocol, so any static HTTPS
//! server can answer debuggers and profilers:
//!
//! - `buildid/HEX/debuginfo`: each ELF file a package ships under
//!   `usr/lib/debug/`, such as the split `.build-id/xx/yyyy.debug` files and
//!   the kernel's `vmlinux` and `*.ko.debug`.
//! - `buildid/HEX/executable`: each other ELF file a package ships.
//!
//! `HEX` is the GNU build ID from the file's own note, never from its path.
//! Files without a build ID, and files that are not ELF, such as compressed
//! kernel modules, are left out. There is no `source/` endpoint.
//!
//! The tree only grows. The first payload written at an endpoint keeps it,
//! across exports too, so older boot environments keep finding their symbols.
//! `cps-debuginfod.json` records the build ID of each payload already read
//! and the payload behind each endpoint, so a later export reads only new
//! payloads.

use std::{
    collections::BTreeMap,
    fs::{self, File, Permissions},
    io::{self, Read, Seek, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
};

use anyhow::{Context, Result, ensure};
use object::{Object, ReadCache, ReadRef};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::{
    image::root::Root,
    model::{Action, digest_reader},
    repo::{load_catalog_packages, read_trust_root, read_verified_catalog},
};

/// The export's record of what it has read and written, in the output directory.
const INDEX: &str = "cps-debuginfod.json";
const DEBUG_DIR: &str = "usr/lib/debug/";
/// Longer build IDs are not real ones; they would only make long file names.
const MAX_BUILD_ID: usize = 64;

/// The record behind incremental exports.
#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Index {
    /// The hex GNU build ID of each payload read so far, by payload SHA-256,
    /// or none for a payload that is not an ELF file with a build ID.
    payloads: BTreeMap<String, Option<String>>,
    /// The payload SHA-256 served at each endpoint, such as `HEX/debuginfo`.
    endpoints: BTreeMap<String, String>,
}

/// What one export did.
#[derive(Debug)]
pub(crate) struct DebuginfodExport {
    /// The catalog SHA-256 that was exported.
    pub(crate) catalog: String,
    /// Endpoint files written by this export.
    pub(crate) written: usize,
    /// Endpoints the tree serves, from this and earlier exports.
    pub(crate) endpoints: usize,
    /// Files whose build ID another payload already serves.
    pub(crate) conflicts: Vec<Conflict>,
}

/// A shipped file whose endpoint already serves different bytes.
#[derive(Debug)]
pub(crate) struct Conflict {
    /// The endpoint, such as `HEX/debuginfo`.
    pub(crate) endpoint: String,
    /// The payload SHA-256 the endpoint keeps serving.
    pub(crate) kept: String,
    /// The full package ID and path of the file that was left out.
    pub(crate) package: String,
    pub(crate) path: String,
}

/// Write the debuginfod tree of the current catalog of `repo` into `output`,
/// verifying the catalog against the pinned `trust_root` of `publisher`.
pub(crate) fn export_debuginfod(
    repo: &Path,
    publisher: &str,
    trust_root: &Path,
    output: &Path,
) -> Result<DebuginfodExport> {
    let key = read_trust_root(trust_root)?;
    let (mut catalog, hash) = read_verified_catalog(repo, publisher, &key, None)?;
    let packages = load_catalog_packages(repo, &mut catalog)?;
    let blobs = Root::open(repo)?;
    fs::create_dir_all(output.join("buildid"))
        .with_context(|| format!("creating {}", output.display()))?;
    let index_path = output.join(INDEX);
    let mut index = match fs::read(&index_path) {
        Ok(bytes) => serde_json::from_slice(&bytes).with_context(|| {
            format!(
                "reading {}; remove it to export every payload again",
                index_path.display()
            )
        })?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Index::default(),
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", index_path.display()));
        }
    };
    let mut export = DebuginfodExport {
        catalog: hash,
        written: 0,
        endpoints: 0,
        conflicts: Vec::new(),
    };
    let walked = packages.iter().try_for_each(|package| {
        for action in &package.manifest.action {
            let Action::File {
                path,
                sha256: Some(sha256),
                size: Some(size),
                ..
            } = action
            else {
                continue;
            };
            if !index.payloads.contains_key(sha256) {
                let file = open_payload(&blobs, sha256, *size)?;
                index.payloads.insert(sha256.clone(), build_id(&file));
            }
            let Some(build_id) = &index.payloads[sha256] else {
                continue;
            };
            let kind = if path.starts_with(DEBUG_DIR) {
                "debuginfo"
            } else {
                "executable"
            };
            let endpoint = format!("{build_id}/{kind}");
            let destination = output.join("buildid").join(&endpoint);
            if let Some(kept) = index.endpoints.get(&endpoint)
                && destination.try_exists()?
            {
                if kept != sha256 {
                    export.conflicts.push(Conflict {
                        endpoint,
                        kept: kept.clone(),
                        package: package.manifest.id(),
                        path: path.clone(),
                    });
                }
                continue;
            }
            write_endpoint(&blobs, sha256, *size, &destination)
                .with_context(|| format!("exporting {path} of {}", package.manifest.id()))?;
            index.endpoints.insert(endpoint, sha256.clone());
            export.written += 1;
        }
        anyhow::Ok(())
    });
    // Keep what was read even when a later payload failed, so the next
    // export does not read it again.
    write_index(&index_path, &index)?;
    walked?;
    export.endpoints = index.endpoints.len();
    Ok(export)
}

fn open_payload(blobs: &Root, sha256: &str, size: u64) -> Result<File> {
    let file = blobs
        .file(&format!("blobs/{sha256}"))
        .with_context(|| format!("opening repository payload {sha256}"))?;
    ensure!(
        file.metadata()?.len() == size,
        "payload length mismatch for {sha256}"
    );
    Ok(file)
}

/// The hex GNU build ID of an ELF file. Only the headers and notes are read.
fn build_id(file: &File) -> Option<String> {
    let cache = ReadCache::new(file);
    if (&cache).read_bytes_at(0, 4).ok()? != b"\x7fELF" {
        return None;
    }
    let id = object::File::parse(&cache).ok()?.build_id().ok()??;
    (1..=MAX_BUILD_ID)
        .contains(&id.len())
        .then(|| hex::encode(id))
}

/// Copy a payload to `destination`, replacing it atomically, after checking
/// its length and digest.
fn write_endpoint(blobs: &Root, sha256: &str, size: u64, destination: &Path) -> Result<()> {
    let directory = destination.parent().context("endpoint has no directory")?;
    fs::create_dir_all(directory)?;
    let source = open_payload(blobs, sha256, size)?;
    let mut temp = NamedTempFile::new_in(directory)?;
    let copied = io::copy(&mut source.take(size.saturating_add(1)), &mut temp)?;
    ensure!(copied == size, "payload length mismatch for {sha256}");
    temp.rewind()?;
    ensure!(
        digest_reader(temp.as_file())? == sha256,
        "payload digest mismatch for {sha256}"
    );
    // Web servers usually run as another user.
    temp.as_file()
        .set_permissions(Permissions::from_mode(0o644))?;
    temp.as_file().sync_all()?;
    temp.persist(destination)?;
    Ok(())
}

fn write_index(path: &Path, index: &Index) -> Result<()> {
    let mut temp = NamedTempFile::new_in(path.parent().context("index has no directory")?)?;
    temp.write_all(&serde_json::to_vec(index)?)?;
    temp.as_file().sync_all()?;
    temp.persist(path)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use object::elf;

    use super::*;
    use crate::test_support::Fixture;

    const ID: [u8; 4] = [0xab, 0xcd, 0xef, 0x01];
    const OTHER: [u8; 4] = [0x12, 0x34, 0x56, 0x78];

    /// A minimal little-endian ELF64 shared object with `data` in a section
    /// and, when given, a GNU build ID note.
    fn elf(build_id: Option<&[u8]>, data: &[u8]) -> Vec<u8> {
        let mut note = Vec::new();
        if let Some(id) = build_id {
            note.extend_from_slice(&4u32.to_le_bytes());
            note.extend_from_slice(&u32::try_from(id.len()).unwrap().to_le_bytes());
            note.extend_from_slice(&elf::NT_GNU_BUILD_ID.to_le_bytes());
            note.extend_from_slice(b"GNU\0");
            note.extend_from_slice(id);
            note.resize(note.len().next_multiple_of(4), 0);
        }
        let names = b"\0.note.gnu.build-id\0.data\0.shstrtab\0";
        let mut bytes = vec![0; 64];
        bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        bytes[16..18].copy_from_slice(&elf::ET_DYN.to_le_bytes());
        bytes[18..20].copy_from_slice(&elf::EM_X86_64.to_le_bytes());
        bytes[20..24].copy_from_slice(&1u32.to_le_bytes());
        bytes[52..54].copy_from_slice(&64u16.to_le_bytes());
        bytes[58..60].copy_from_slice(&64u16.to_le_bytes());
        bytes[60..62].copy_from_slice(&4u16.to_le_bytes());
        bytes[62..64].copy_from_slice(&3u16.to_le_bytes());
        let mut sections = vec![(0, elf::SHT_NULL, 0, 0)];
        for (name, kind, contents) in [
            (1, elf::SHT_NOTE, &note[..]),
            (20, elf::SHT_PROGBITS, data),
            (26, elf::SHT_STRTAB, &names[..]),
        ] {
            bytes.resize(bytes.len().next_multiple_of(8), 0);
            sections.push((name, kind, bytes.len() as u64, contents.len() as u64));
            bytes.extend_from_slice(contents);
        }
        bytes.resize(bytes.len().next_multiple_of(8), 0);
        let headers = bytes.len() as u64;
        bytes[40..48].copy_from_slice(&headers.to_le_bytes());
        for (name, kind, offset, size) in sections {
            let mut header = [0; 64];
            header[..4].copy_from_slice(&u32::to_le_bytes(name));
            header[4..8].copy_from_slice(&kind.to_le_bytes());
            header[24..32].copy_from_slice(&offset.to_le_bytes());
            header[32..40].copy_from_slice(&size.to_le_bytes());
            header[48..56].copy_from_slice(&4u64.to_le_bytes());
            bytes.extend_from_slice(&header);
        }
        bytes
    }

    /// Publish `name` at `version` shipping `files`, each a path and its bytes.
    fn publish(f: &Fixture, name: &str, version: &str, files: &[(&str, &[u8])]) -> Result<()> {
        let mut actions = String::new();
        for (path, bytes) in files {
            let file = f.proto.join(path);
            fs::create_dir_all(file.parent().unwrap())?;
            fs::write(file, bytes)?;
            actions.push_str(&format!("    file {path:?} mode=\"0644\"\n"));
        }
        f.package(name, version, actions)
    }

    fn export(f: &Fixture, output: &Path) -> Result<DebuginfodExport> {
        export_debuginfod(&f.repo, "canopa", &f.trust, output)
    }

    /// Every file under `buildid/`, by its path there.
    fn tree(output: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
        let mut files = BTreeMap::new();
        for id in fs::read_dir(output.join("buildid"))? {
            let id = id?;
            for file in fs::read_dir(id.path())? {
                let file = file?;
                let name = format!(
                    "{}/{}",
                    id.file_name().to_string_lossy(),
                    file.file_name().to_string_lossy()
                );
                files.insert(name, fs::read(file.path())?);
            }
        }
        Ok(files)
    }

    #[test]
    fn debug_files_and_executables_are_served_by_their_note_build_id() -> Result<()> {
        let f = Fixture::new()?;
        let executable = elf(Some(&ID), b"code");
        let debuginfo = elf(Some(&ID), b"dwarf");
        publish(
            &f,
            "apps/tool",
            "1.0.0-1",
            &[
                ("usr/bin/tool", &executable),
                // The path names another build ID: the note decides.
                ("usr/lib/debug/.build-id/00/000000.debug", &debuginfo),
                ("usr/lib/libplain.so", &elf(None, b"no build ID")),
                ("usr/share/doc/tool/README", b"\x7fELF but not really"),
            ],
        )?;
        let output = f.dir.path().join("debuginfod");
        let first = export(&f, &output)?;
        let hex = hex::encode(ID);
        assert_eq!(
            tree(&output)?,
            BTreeMap::from([
                (format!("{hex}/debuginfo"), debuginfo),
                (format!("{hex}/executable"), executable),
            ])
        );
        assert_eq!((first.written, first.endpoints), (2, 2));
        assert!(first.conflicts.is_empty());

        let again = export(&f, &output)?;
        assert_eq!((again.written, again.endpoints), (0, 2));
        Ok(())
    }

    #[test]
    fn later_exports_read_only_new_payloads_and_keep_the_first_bytes() -> Result<()> {
        let f = Fixture::new()?;
        let first = elf(Some(&ID), b"first build");
        publish(&f, "apps/tool", "1.0.0-1", &[("usr/bin/tool", &first)])?;
        let output = f.dir.path().join("debuginfod");
        export(&f, &output)?;
        // The export does not read the payload again: it may even be gone.
        fs::remove_file(f.repo.join("blobs").join(crate::model::digest(&first)))?;

        let rebuilt = elf(Some(&ID), b"different bytes");
        let next = elf(Some(&OTHER), b"next build");
        publish(&f, "apps/tool", "1.0.0-2", &[("usr/bin/tool", &rebuilt)])?;
        publish(&f, "apps/tool", "1.1.0-1", &[("usr/bin/tool", &next)])?;
        let later = export(&f, &output)?;
        assert_eq!((later.written, later.endpoints), (1, 2));
        let [conflict] = &later.conflicts[..] else {
            panic!("expected one conflict, got {:?}", later.conflicts);
        };
        assert_eq!(conflict.kept, crate::model::digest(&first));
        assert_eq!(conflict.package, "cps://canopa/apps/tool@1.0.0-2");
        assert_eq!(
            tree(&output)?,
            BTreeMap::from([
                (format!("{}/executable", hex::encode(ID)), first),
                (format!("{}/executable", hex::encode(OTHER)), next),
            ])
        );
        Ok(())
    }
}
