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
    io::{self, Seek, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use object::{Object, ReadCache, ReadRef};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::{
    model::Action,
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
    let blobs = crate::repo::release::pack_cache::PayloadStore::open(repo)?;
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
    let mut unindexed: BTreeMap<&str, u64> = BTreeMap::new();
    for package in &packages {
        for action in &package.manifest.action {
            if let Action::File {
                sha256: Some(sha256),
                size: Some(size),
                ..
            } = action
                && !index.payloads.contains_key(sha256)
            {
                unindexed.entry(sha256.as_str()).or_insert(*size);
            }
        }
    }
    let scan_result = if unindexed.is_empty() {
        Ok(())
    } else {
        let items: Vec<(&str, u64)> = unindexed.into_iter().collect();
        // Record each build ID as soon as it is read so a later failure still
        // persists already-scanned payloads in `cps-debuginfod.json`.
        let scanned = std::sync::Mutex::new(BTreeMap::new());
        let res = blobs.visit_blobs(&items, |hash, content| {
            let id = match content? {
                crate::repo::release::pack_cache::BlobContent::Bytes(bytes) => {
                    build_id_bytes(bytes)
                }
                crate::repo::release::pack_cache::BlobContent::File(file) => build_id(&file),
            };
            if let Ok(mut guard) = scanned.lock() {
                guard.insert(hash.to_owned(), id);
            }
            Ok(())
        });
        if let Ok(mut guard) = scanned.into_inner() {
            index.payloads.append(&mut guard);
        }
        res.map(|_| ())
    };

    let walked = scan_result.and_then(|()| {
        type EndpointTargets = (u64, Vec<(String, PathBuf)>);
        let mut to_write: BTreeMap<&str, EndpointTargets> = BTreeMap::new();
        let mut queued: BTreeMap<String, String> = BTreeMap::new();
        for package in &packages {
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
                let existing = match queued.get(&endpoint) {
                    Some(kept) => Some(kept),
                    None => match index.endpoints.get(&endpoint) {
                        Some(kept) if destination.try_exists()? => Some(kept),
                        _ => None,
                    },
                };
                if let Some(kept) = existing {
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
                queued.insert(endpoint.clone(), sha256.clone());
                to_write
                    .entry(sha256.as_str())
                    .or_insert_with(|| (*size, Vec::new()))
                    .1
                    .push((endpoint, destination));
                export.written += 1;
            }
        }
        if !to_write.is_empty() {
            let nodes: Vec<(String, crate::model::Node)> = to_write
                .iter()
                .map(|(&hash, &(size, _))| {
                    (
                        hash.to_owned(),
                        crate::model::Node::File {
                            sha256: hash.to_owned(),
                            size,
                            mode: 0o644,
                            owner: "root".into(),
                            group: "root".into(),
                            capabilities: None,
                        },
                    )
                })
                .collect();
            let items: Vec<(&str, &crate::model::Node)> = nodes
                .iter()
                .map(|(hash, node)| (hash.as_str(), node))
                .collect();
            let stage_root = output.join("buildid");
            let persisted = std::sync::Mutex::new(Vec::<(String, String)>::new());
            let stage_res = blobs.stage_blobs(&items, &stage_root, |mut temp, hash| {
                let destinations = &to_write[hash].1;
                let (last, rest) = destinations
                    .split_last()
                    .context("debuginfod payload has no destination")?;
                for (endpoint, dest) in rest {
                    let dir = dest.parent().context("endpoint has no directory")?;
                    fs::create_dir_all(dir)?;
                    temp.rewind()?;
                    let mut copy = NamedTempFile::new_in(dir)?;
                    io::copy(temp.as_file_mut(), &mut copy)?;
                    copy.as_file()
                        .set_permissions(Permissions::from_mode(0o644))?;
                    copy.as_file().sync_all()?;
                    copy.persist(dest)?;
                    if let Ok(mut guard) = persisted.lock() {
                        guard.push((endpoint.clone(), hash.to_owned()));
                    }
                }
                let dir = last.1.parent().context("endpoint has no directory")?;
                fs::create_dir_all(dir)?;
                temp.as_file()
                    .set_permissions(Permissions::from_mode(0o644))?;
                temp.as_file().sync_all()?;
                temp.persist(&last.1)?;
                if let Ok(mut guard) = persisted.lock() {
                    guard.push((last.0.clone(), hash.to_owned()));
                }
                Ok(())
            });
            if let Ok(done) = persisted.into_inner() {
                for (endpoint, hash) in done {
                    index.endpoints.insert(endpoint, hash);
                }
            }
            stage_res?;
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

/// The hex GNU build ID of an in-memory ELF payload.
fn build_id_bytes(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 4 || &bytes[..4] != b"\x7fELF" {
        return None;
    }
    let id = object::File::parse(bytes).ok()?.build_id().ok()??;
    (1..=MAX_BUILD_ID)
        .contains(&id.len())
        .then(|| hex::encode(id))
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

    #[test]
    fn same_export_conflicts_keep_first_payload_and_report_conflict() -> Result<()> {
        let f = Fixture::new()?;
        let first = elf(Some(&ID), b"first build in same export");
        let second = elf(Some(&ID), b"conflicting build in same export");
        publish(&f, "apps/tool", "1.0.0-1", &[("usr/bin/tool", &first)])?;
        publish(&f, "apps/tool", "1.0.0-2", &[("usr/bin/tool", &second)])?;
        let output = f.dir.path().join("debuginfod");
        let report = export(&f, &output)?;
        assert_eq!((report.written, report.endpoints), (1, 1));
        let [conflict] = &report.conflicts[..] else {
            panic!("expected one conflict, got {:?}", report.conflicts);
        };
        assert_eq!(conflict.kept, crate::model::digest(&first));
        assert_eq!(conflict.package, "cps://canopa/apps/tool@1.0.0-2");
        assert_eq!(
            tree(&output)?,
            BTreeMap::from([(format!("{}/executable", hex::encode(ID)), first)])
        );
        Ok(())
    }
}
