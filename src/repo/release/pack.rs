//! Compact binary mirror index (`objects.index.zst`) and content-addressed
//! Zstandard object packs (`pack-<sha256>.cpsp`).
//!
//! Instead of listing hundreds of thousands of individual targets in tens of
//! megabytes of TUF JSON, a CPS mirror signs one compact, Zstandard-compressed
//! binary index under its TUF `objects` role (or `targets` role). Small objects
//! are grouped into immutable content-addressed packs so clients fetch whole
//! packages in a handful of HTTP/2 requests with cross-file compression while
//! still authenticating every byte against both the TUF index and the
//! publisher's signed catalog.

use std::{
    collections::{HashMap, HashSet},
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use super::{Hashing, PAYLOAD_ZSTD_WINDOW_LOG};
use crate::io_util::{RepoDir, compress_bytes, decompress_bytes, with_io_buf};

pub(crate) const INDEX_TARGET: &str = "objects.index.zst";
pub(crate) const INDEX_LIMIT: u64 = 64 * 1024 * 1024;
const INDEX_DECOMPRESSED_LIMIT: u64 = 256 * 1024 * 1024;
const INDEX_MAGIC: &[u8; 8] = b"CPSMI001";
const PACK_MAGIC: &[u8; 8] = b"CPSP0001";
/// Level 1 gives ~2.5-3x faster payload pack creation with near-identical size
/// and fast decompression; metadata packs are small enough to use level 3.
pub(crate) const PACK_PAYLOAD_ZSTD_LEVEL: i32 = 1;
pub(crate) const PACK_METADATA_ZSTD_LEVEL: i32 = 3;

/// Maximum uncompressed size of a payload blob eligible for packing.
/// Covers ~96.5% of objects in a real Linux distribution while keeping
/// individual packs small and incremental upgrades tight.
pub(crate) const PACK_MAX_PAYLOAD: u64 = 512 * 1024;
/// Maximum uncompressed size of a metadata object eligible for packing.
pub(crate) const PACK_MAX_METADATA: u64 = 2 * 1024 * 1024;
/// Target uncompressed byte budget per `(package@version, facet)` payload pack.
pub(crate) const PACK_TARGET_BYTES: u64 = 2 * 1024 * 1024;
/// Target uncompressed byte budget per metadata pack.
pub(crate) const PACK_META_TARGET_BYTES: u64 = 2 * 1024 * 1024;
/// Protocol-level caps enforced when decoding any mirror object index.
pub(crate) const PACK_MAX_COMPRESSED: u64 = 32 * 1024 * 1024;
pub(crate) const PACK_MAX_UNCOMPRESSED: u64 = 64 * 1024 * 1024;
pub(crate) const PACK_MAX_ENTRIES: usize = 65_536;

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[repr(u8)]
pub(crate) enum ObjectKind {
    Blobs = 0,
    Manifests = 1,
    CatalogShards = 2,
    Attestations = 3,
    BuildInputs = 4,
    FileIndexes = 5,
    SourceArchives = 6,
    Catalogs = 7,
    Delta = 8,
}

impl ObjectKind {
    pub(crate) fn from_dir(dir: &str) -> Option<Self> {
        match dir {
            "blobs" => Some(Self::Blobs),
            "manifests" => Some(Self::Manifests),
            "catalog-shards" => Some(Self::CatalogShards),
            "attestations" => Some(Self::Attestations),
            "build-inputs" => Some(Self::BuildInputs),
            "file-indexes" => Some(Self::FileIndexes),
            "source-archives" => Some(Self::SourceArchives),
            "catalogs" => Some(Self::Catalogs),
            _ => None,
        }
    }

    pub(crate) fn from_u8(v: u8) -> Result<Self> {
        match v {
            0 => Ok(Self::Blobs),
            1 => Ok(Self::Manifests),
            2 => Ok(Self::CatalogShards),
            3 => Ok(Self::Attestations),
            4 => Ok(Self::BuildInputs),
            5 => Ok(Self::FileIndexes),
            6 => Ok(Self::SourceArchives),
            7 => Ok(Self::Catalogs),
            8 => Ok(Self::Delta),
            other => bail!("unknown mirror index object kind {other}"),
        }
    }

    pub(crate) const fn dir(self) -> &'static str {
        match self {
            Self::Blobs => "blobs",
            Self::Manifests => "manifests",
            Self::CatalogShards => "catalog-shards",
            Self::Attestations => "attestations",
            Self::BuildInputs => "build-inputs",
            Self::FileIndexes => "file-indexes",
            Self::SourceArchives => "source-archives",
            Self::Catalogs => "catalogs",
            Self::Delta => "deltas",
        }
    }

    fn max_packed_length(self) -> Result<u64> {
        match self {
            Self::Blobs => Ok(PACK_MAX_PAYLOAD),
            Self::Manifests => Ok(crate::repo::MANIFEST_LIMIT),
            Self::CatalogShards => Ok(crate::repo::SHARD_LIMIT),
            Self::Attestations => Ok(crate::attestation::ATTESTATION_LIMIT),
            Self::BuildInputs => Ok(PACK_MAX_METADATA),
            Self::FileIndexes => Ok(crate::repo::FILE_INDEX_LIMIT),
            Self::Catalogs => Ok(crate::repo::CATALOG_ROOT_LIMIT),
            Self::SourceArchives | Self::Delta => {
                bail!("{} objects cannot appear inside a pack", self.dir())
            }
        }
    }
}

pub(crate) fn parse_hash_bytes(hex_str: &str) -> Result<[u8; 32]> {
    let mut out = [0u8; 32];
    hex::decode_to_slice(hex_str, &mut out)
        .with_context(|| format!("invalid SHA-256 hex {hex_str:?}"))?;
    Ok(out)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PackEntry {
    pub kind: ObjectKind,
    pub sha256: [u8; 32],
    pub length: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PackRecord {
    pub sha256: [u8; 32],
    pub length: u64,
    pub uncompressed_length: u64,
    pub entries: Vec<PackEntry>,
}

impl PackRecord {
    pub(crate) fn target_name(&self) -> String {
        format!("pack-{}.cpsp", hex::encode(self.sha256))
    }

    pub(crate) fn served_name(&self) -> String {
        let hash = hex::encode(self.sha256);
        format!("{hash}.pack-{hash}.cpsp")
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StandaloneRecord {
    pub kind: ObjectKind,
    /// Non-empty only for delta targets (`payload-delta-v1-...`).
    pub delta_name: Option<String>,
    pub obj_sha256: [u8; 32],
    pub obj_length: u64,
    pub stored_sha256: [u8; 32],
    pub stored_length: u64,
    pub compressed: bool,
}

impl StandaloneRecord {
    pub(crate) fn target_name(&self) -> String {
        if let Some(name) = &self.delta_name {
            return name.clone();
        }
        let hash = hex::encode(self.obj_sha256);
        if self.kind == ObjectKind::Blobs && self.compressed {
            format!("blobs-{hash}.zst")
        } else {
            format!("{}-{hash}", self.kind.dir())
        }
    }

    pub(crate) fn served_name(&self) -> String {
        format!("{}.{}", hex::encode(self.stored_sha256), self.target_name())
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct MirrorIndex {
    pub packs: Vec<PackRecord>,
    pub standalone: Vec<StandaloneRecord>,
}

impl MirrorIndex {
    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        let est = 16
            + self
                .packs
                .iter()
                .map(|p| 52 + p.entries.len() * 41)
                .sum::<usize>()
            + self.standalone.len() * 84;
        let mut buf = Vec::with_capacity(est);
        buf.extend_from_slice(INDEX_MAGIC);
        buf.extend_from_slice(&u32::try_from(self.packs.len())?.to_le_bytes());
        for pack in &self.packs {
            buf.extend_from_slice(&pack.sha256);
            buf.extend_from_slice(&pack.length.to_le_bytes());
            buf.extend_from_slice(&pack.uncompressed_length.to_le_bytes());
            buf.extend_from_slice(&u32::try_from(pack.entries.len())?.to_le_bytes());
            for entry in &pack.entries {
                buf.push(entry.kind as u8);
                buf.extend_from_slice(&entry.sha256);
                buf.extend_from_slice(&entry.length.to_le_bytes());
            }
        }
        buf.extend_from_slice(&u32::try_from(self.standalone.len())?.to_le_bytes());
        for item in &self.standalone {
            buf.push(item.kind as u8);
            let name = item.delta_name.as_deref().unwrap_or("");
            buf.extend_from_slice(&u16::try_from(name.len())?.to_le_bytes());
            buf.extend_from_slice(name.as_bytes());
            buf.extend_from_slice(&item.obj_sha256);
            buf.extend_from_slice(&item.obj_length.to_le_bytes());
            buf.extend_from_slice(&item.stored_sha256);
            buf.extend_from_slice(&item.stored_length.to_le_bytes());
            buf.push(u8::from(item.compressed));
        }
        let compressed = compress_bytes(&buf, PACK_METADATA_ZSTD_LEVEL)?;
        ensure!(
            compressed.len() as u64 <= INDEX_LIMIT,
            "mirror object index exceeds {INDEX_LIMIT} bytes"
        );
        Ok(compressed)
    }

    pub(crate) fn decode(compressed: &[u8]) -> Result<Self> {
        ensure!(
            compressed.len() as u64 <= INDEX_LIMIT,
            "mirror object index exceeds {INDEX_LIMIT} bytes"
        );
        let raw = decompress_bytes(compressed, INDEX_DECOMPRESSED_LIMIT)
            .context("decompressing mirror object index")?;
        let mut cursor = SliceReader(&raw);
        let magic = cursor.bytes(8)?;
        ensure!(
            magic == INDEX_MAGIC,
            "unsupported mirror object index magic"
        );
        let pack_count = cursor.u32()? as usize;
        let mut packs = Vec::with_capacity(pack_count.min(65536));
        for _ in 0..pack_count {
            let sha256 = cursor.hash()?;
            let length = cursor.u64()?;
            let uncompressed_length = cursor.u64()?;
            let entry_count = cursor.u32()? as usize;
            let mut entries = Vec::with_capacity(entry_count.min(65536));
            for _ in 0..entry_count {
                let kind = ObjectKind::from_u8(cursor.u8()?)?;
                ensure!(
                    kind != ObjectKind::Delta,
                    "delta cannot appear inside a pack"
                );
                let obj_sha256 = cursor.hash()?;
                let obj_length = cursor.u64()?;
                entries.push(PackEntry {
                    kind,
                    sha256: obj_sha256,
                    length: obj_length,
                });
            }
            packs.push(PackRecord {
                sha256,
                length,
                uncompressed_length,
                entries,
            });
        }
        let standalone_count = cursor.u32()? as usize;
        let mut standalone = Vec::with_capacity(standalone_count.min(65536));
        for _ in 0..standalone_count {
            let kind = ObjectKind::from_u8(cursor.u8()?)?;
            let name_len = cursor.u16()? as usize;
            let delta_name = if name_len > 0 {
                let bytes = cursor.bytes(name_len)?;
                let name =
                    std::str::from_utf8(bytes).context("non-UTF-8 delta name in mirror index")?;
                ensure!(
                    name.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b)),
                    "invalid delta target name {name:?}"
                );
                Some(name.to_owned())
            } else {
                None
            };
            let obj_sha256 = cursor.hash()?;
            let obj_length = cursor.u64()?;
            let stored_sha256 = cursor.hash()?;
            let stored_length = cursor.u64()?;
            let flags = cursor.u8()?;
            ensure!(flags <= 1, "unsupported standalone flags {flags}");
            standalone.push(StandaloneRecord {
                kind,
                delta_name,
                obj_sha256,
                obj_length,
                stored_sha256,
                stored_length,
                compressed: flags == 1,
            });
        }
        ensure!(cursor.0.is_empty(), "trailing bytes in mirror object index");
        let index = Self { packs, standalone };
        index.validate()?;
        Ok(index)
    }

    /// Enforce protocol bounds and internal consistency on a decoded index.
    pub(crate) fn validate(&self) -> Result<()> {
        let mut seen_objects: HashSet<(ObjectKind, [u8; 32])> = HashSet::new();
        let mut seen_packs: HashSet<[u8; 32]> = HashSet::new();
        let mut seen_deltas: HashSet<&str> = HashSet::new();
        for pack in &self.packs {
            ensure!(
                seen_packs.insert(pack.sha256),
                "duplicate pack {} in mirror object index",
                hex::encode(pack.sha256)
            );
            ensure!(
                !pack.entries.is_empty(),
                "empty pack {} in mirror object index",
                hex::encode(pack.sha256)
            );
            ensure!(
                pack.entries.len() <= PACK_MAX_ENTRIES,
                "pack {} exceeds {PACK_MAX_ENTRIES} entries",
                hex::encode(pack.sha256)
            );
            ensure!(
                pack.length > 0 && pack.length <= PACK_MAX_COMPRESSED,
                "pack {} compressed length {} outside 1..={PACK_MAX_COMPRESSED}",
                hex::encode(pack.sha256),
                pack.length
            );
            ensure!(
                pack.uncompressed_length <= PACK_MAX_UNCOMPRESSED,
                "pack {} uncompressed length {} exceeds {PACK_MAX_UNCOMPRESSED}",
                hex::encode(pack.sha256),
                pack.uncompressed_length
            );
            let mut expected_uncompressed = PACK_MAGIC.len() as u64;
            for entry in &pack.entries {
                let max_len = entry.kind.max_packed_length()?;
                ensure!(
                    entry.length <= max_len,
                    "pack {} entry {}/{} length {} exceeds {max_len}",
                    hex::encode(pack.sha256),
                    entry.kind.dir(),
                    hex::encode(entry.sha256),
                    entry.length
                );
                expected_uncompressed = expected_uncompressed
                    .checked_add(41)
                    .and_then(|n| n.checked_add(entry.length))
                    .context("pack uncompressed length overflow")?;
                ensure!(
                    seen_objects.insert((entry.kind, entry.sha256)),
                    "duplicate object {}/{} in mirror object index",
                    entry.kind.dir(),
                    hex::encode(entry.sha256)
                );
            }
            ensure!(
                expected_uncompressed == pack.uncompressed_length,
                "pack {} uncompressed length {} does not match entries total {}",
                hex::encode(pack.sha256),
                pack.uncompressed_length,
                expected_uncompressed
            );
        }
        for item in &self.standalone {
            if item.kind == ObjectKind::Delta {
                let name = item
                    .delta_name
                    .as_deref()
                    .filter(|n| !n.is_empty())
                    .context("delta entry missing name in mirror object index")?;
                ensure!(
                    seen_deltas.insert(name),
                    "duplicate delta {name} in mirror object index"
                );
                ensure!(
                    !item.compressed,
                    "delta {name} cannot set compressed flag in mirror object index"
                );
                ensure!(
                    item.stored_sha256 == item.obj_sha256 && item.stored_length == item.obj_length,
                    "delta {name} stored and object metadata disagree"
                );
            } else {
                ensure!(
                    item.delta_name.is_none(),
                    "non-delta object {}/{} has delta name in mirror object index",
                    item.kind.dir(),
                    hex::encode(item.obj_sha256)
                );
                ensure!(
                    seen_objects.insert((item.kind, item.obj_sha256)),
                    "duplicate object {}/{} in mirror object index",
                    item.kind.dir(),
                    hex::encode(item.obj_sha256)
                );
                if item.compressed {
                    ensure!(
                        item.kind == ObjectKind::Blobs,
                        "only blobs can be stored compressed in mirror object index"
                    );
                    ensure!(
                        item.stored_length > 0 && item.stored_length < item.obj_length,
                        "invalid compressed length for blobs/{}",
                        hex::encode(item.obj_sha256)
                    );
                } else {
                    ensure!(
                        item.stored_sha256 == item.obj_sha256
                            && item.stored_length == item.obj_length,
                        "uncompressed object {}/{} stored and object metadata disagree",
                        item.kind.dir(),
                        hex::encode(item.obj_sha256)
                    );
                }
            }
        }
        Ok(())
    }

    pub(crate) fn lookup(self) -> Result<MirrorIndexLookup> {
        let mut objects = HashMap::with_capacity(
            self.standalone.len() + self.packs.iter().map(|p| p.entries.len()).sum::<usize>(),
        );
        let mut deltas = HashMap::new();
        for (pack_idx, pack) in self.packs.iter().enumerate() {
            for entry in &pack.entries {
                objects.insert(
                    (entry.kind, entry.sha256),
                    ObjectLocation::Packed {
                        pack_index: pack_idx,
                        length: entry.length,
                    },
                );
            }
        }
        for (idx, item) in self.standalone.iter().enumerate() {
            if let Some(name) = &item.delta_name {
                deltas.insert(name.clone(), idx);
            } else {
                objects.insert(
                    (item.kind, item.obj_sha256),
                    ObjectLocation::Standalone(idx),
                );
            }
        }
        Ok(MirrorIndexLookup {
            index: self,
            objects,
            deltas,
        })
    }

    /// Every served file listed by the index: `(served_name, length, sha256_hex)`.
    pub(crate) fn served_files(&self) -> Vec<(String, u64, String)> {
        let mut files = Vec::with_capacity(self.packs.len() + self.standalone.len());
        for pack in &self.packs {
            files.push((pack.served_name(), pack.length, hex::encode(pack.sha256)));
        }
        for item in &self.standalone {
            files.push((
                item.served_name(),
                item.stored_length,
                hex::encode(item.stored_sha256),
            ));
        }
        files
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum ObjectLocation {
    Packed { pack_index: usize, length: u64 },
    Standalone(usize),
}

pub(crate) struct MirrorIndexLookup {
    pub index: MirrorIndex,
    objects: HashMap<(ObjectKind, [u8; 32]), ObjectLocation>,
    deltas: HashMap<String, usize>,
}

impl MirrorIndexLookup {
    pub(crate) fn find(&self, kind: ObjectKind, hash_hex: &str) -> Result<Option<ObjectLocation>> {
        let hash = parse_hash_bytes(hash_hex)?;
        Ok(self.objects.get(&(kind, hash)).copied())
    }

    pub(crate) fn find_delta(&self, name: &str) -> Option<&StandaloneRecord> {
        self.deltas
            .get(name)
            .map(|&idx| &self.index.standalone[idx])
    }
}

struct SliceReader<'a>(&'a [u8]);

impl<'a> SliceReader<'a> {
    fn bytes(&mut self, len: usize) -> Result<&'a [u8]> {
        ensure!(self.0.len() >= len, "truncated mirror object index");
        let (head, tail) = self.0.split_at(len);
        self.0 = tail;
        Ok(head)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.bytes(1)?[0])
    }

    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.bytes(2)?.try_into().unwrap()))
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.bytes(4)?.try_into().unwrap()))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.bytes(8)?.try_into().unwrap()))
    }

    fn hash(&mut self) -> Result<[u8; 32]> {
        Ok(self.bytes(32)?.try_into().unwrap())
    }
}

/// A streaming reader that concatenates the uncompressed pack header and all
/// entry records from `repo_dir`, verifying each entry's exact length and
/// SHA-256 as its bytes flow into the Zstandard encoder.
struct PackStreamReader<'a> {
    repo_dir: &'a RepoDir,
    entries: &'a [PackEntry],
    header: [u8; 41],
    header_pos: usize,
    header_len: usize,
    entry_idx: usize,
    current_file: Option<(File, Sha256, u64, u64, [u8; 32])>,
    uncompressed_total: u64,
}

impl<'a> PackStreamReader<'a> {
    fn new(repo_dir: &'a RepoDir, entries: &'a [PackEntry]) -> Self {
        let mut header = [0u8; 41];
        header[..8].copy_from_slice(PACK_MAGIC);
        Self {
            repo_dir,
            entries,
            header,
            header_pos: 0,
            header_len: 8,
            entry_idx: 0,
            current_file: None,
            uncompressed_total: 0,
        }
    }

    fn open_next(&mut self) -> io::Result<bool> {
        if self.entry_idx >= self.entries.len() {
            return Ok(false);
        }
        let entry = &self.entries[self.entry_idx];
        self.entry_idx += 1;
        let path = format!("{}/{}", entry.kind.dir(), hex::encode(entry.sha256));
        let file = self
            .repo_dir
            .file(&path)
            .map_err(|e| io::Error::other(format!("{e:#}")))?;
        let meta_len = file.metadata()?.len();
        if meta_len != entry.length {
            return Err(io::Error::other(format!(
                "corrupt object {path}: expected {} bytes, got {meta_len}",
                entry.length
            )));
        }
        self.header[0] = entry.kind as u8;
        self.header[1..33].copy_from_slice(&entry.sha256);
        self.header[33..41].copy_from_slice(&entry.length.to_le_bytes());
        self.header_pos = 0;
        self.header_len = 41;
        self.current_file = Some((file, Sha256::new(), 0, entry.length, entry.sha256));
        Ok(true)
    }
}

impl Read for PackStreamReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.header_pos < self.header_len {
                let avail = self.header_len - self.header_pos;
                let n = avail.min(buf.len());
                buf[..n].copy_from_slice(&self.header[self.header_pos..self.header_pos + n]);
                self.header_pos += n;
                self.uncompressed_total += n as u64;
                return Ok(n);
            }
            if let Some((file, hasher, read_so_far, expected_len, expected_hash)) =
                self.current_file.as_mut()
            {
                let remaining = *expected_len - *read_so_far;
                if remaining == 0 {
                    // Confirm EOF and verify exact SHA-256 of the object.
                    let mut extra = [0u8; 1];
                    if file.read(&mut extra)? != 0 {
                        return Err(io::Error::other("object grew while packing"));
                    }
                    let actual: [u8; 32] = hasher.clone().finalize().into();
                    if actual != *expected_hash {
                        return Err(io::Error::other(format!(
                            "corrupt object {} while packing",
                            hex::encode(*expected_hash)
                        )));
                    }
                    self.current_file = None;
                    continue;
                }
                let to_read = buf.len().min(remaining as usize);
                let n = file.read(&mut buf[..to_read])?;
                if n == 0 {
                    return Err(io::Error::other("object truncated while packing"));
                }
                hasher.update(&buf[..n]);
                *read_so_far += n as u64;
                self.uncompressed_total += n as u64;
                return Ok(n);
            }
            if !self.open_next()? {
                return Ok(0);
            }
        }
    }
}

/// Build a compressed pack file inside `stage_dir`, verifying every source
/// object's length and SHA-256 in a single streaming pass. Returns the
/// [`PackRecord`] and the written file's path inside `stage_dir`.
pub(crate) fn write_pack(
    repo_dir: &RepoDir,
    entries: Vec<PackEntry>,
    stage_dir: &Path,
    zstd_level: i32,
) -> Result<(PackRecord, std::path::PathBuf)> {
    let mut temp = NamedTempFile::new_in(stage_dir)?;
    temp.as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o644))?;
    let uncompressed_expected: u64 = 8 + entries.iter().map(|e| 41 + e.length).sum::<u64>();
    let mut source = PackStreamReader::new(repo_dir, &entries);
    let mut output = Hashing::new(temp.as_file_mut());
    crate::io_util::compress_stream(
        &mut source,
        &mut output,
        zstd_level,
        Some(PAYLOAD_ZSTD_WINDOW_LOG),
        Some(uncompressed_expected),
    )?;
    ensure!(
        source.uncompressed_total == uncompressed_expected,
        "pack stream length mismatch"
    );
    let contents = output.finish();
    let sha256 = parse_hash_bytes(&contents.sha256)?;
    let record = PackRecord {
        sha256,
        length: contents.length,
        uncompressed_length: uncompressed_expected,
        entries,
    };
    let final_path = stage_dir.join(record.target_name());
    temp.persist(&final_path)?;
    Ok((record, final_path))
}

/// Distinguishes corrupt mirror pack streams (retryable against another mirror
/// and classifiable as security/mirror corruption) from local filesystem I/O
/// errors such as `ENOSPC`, `EACCES`, or `EROFS`.
pub(crate) enum ExtractError {
    Mirror(anyhow::Error),
    Local(anyhow::Error),
}

/// Streaming writer that parses the decompressed pack stream on the fly,
/// verifies every entry's header and SHA-256, and writes only wanted entries
/// atomically (`0o600` tempfile + rename) into `repo/<kind>/<hash>`.
struct PackExtractWriter<'a> {
    pack: &'a PackRecord,
    wanted: &'a HashSet<(ObjectKind, [u8; 32])>,
    repo: &'a Path,
    state: ExtractState,
    entry_idx: usize,
    entry_buf: Vec<u8>,
    local_error: Option<io::Error>,
}

enum ExtractState {
    Magic([u8; 8], usize),
    Header([u8; 41], usize),
    Body {
        kind: ObjectKind,
        expected_hash: [u8; 32],
        remaining: u64,
        hasher: Sha256,
        buffered: bool,
        temp: Option<NamedTempFile>,
    },
    Done,
}

fn persist_verified_bytes(
    repo: &Path,
    kind: ObjectKind,
    hash: [u8; 32],
    bytes: &[u8],
) -> io::Result<()> {
    let parent = repo.join(kind.dir());
    let dest = parent.join(hex::encode(hash));
    let mut temp = NamedTempFile::new_in(&parent)?;
    temp.write_all(bytes)?;
    temp.persist(dest).map_err(|e| e.error)?;
    Ok(())
}

impl<'a> PackExtractWriter<'a> {
    fn new(
        pack: &'a PackRecord,
        wanted: &'a HashSet<(ObjectKind, [u8; 32])>,
        repo: &'a Path,
    ) -> Self {
        Self {
            pack,
            wanted,
            repo,
            state: ExtractState::Magic([0; 8], 0),
            entry_idx: 0,
            entry_buf: Vec::new(),
            local_error: None,
        }
    }

    fn record_local(&mut self, err: io::Error) -> io::Error {
        self.local_error = Some(err);
        io::Error::other("local pack extraction write failed")
    }

    fn start_next_header(&mut self) {
        if self.entry_idx >= self.pack.entries.len() {
            self.state = ExtractState::Done;
        } else {
            self.state = ExtractState::Header([0; 41], 0);
        }
    }

    fn finish(self) -> Result<()> {
        ensure!(
            matches!(self.state, ExtractState::Done) && self.entry_idx == self.pack.entries.len(),
            "pack stream ended early before all entries were extracted"
        );
        Ok(())
    }
}

impl Write for PackExtractWriter<'_> {
    fn write(&mut self, mut buf: &[u8]) -> io::Result<usize> {
        let initial = buf.len();
        while !buf.is_empty() {
            match &mut self.state {
                ExtractState::Magic(magic, pos) => {
                    let take = (8 - *pos).min(buf.len());
                    magic[*pos..*pos + take].copy_from_slice(&buf[..take]);
                    *pos += take;
                    buf = &buf[take..];
                    if *pos == 8 {
                        if magic != PACK_MAGIC {
                            return Err(io::Error::other("invalid pack magic header"));
                        }
                        self.start_next_header();
                    }
                }
                ExtractState::Header(hdr, pos) => {
                    let take = (41 - *pos).min(buf.len());
                    hdr[*pos..*pos + take].copy_from_slice(&buf[..take]);
                    *pos += take;
                    buf = &buf[take..];
                    if *pos == 41 {
                        let kind = ObjectKind::from_u8(hdr[0])
                            .map_err(|e| io::Error::other(e.to_string()))?;
                        let hash: [u8; 32] = hdr[1..33].try_into().unwrap();
                        let len = u64::from_le_bytes(hdr[33..41].try_into().unwrap());
                        let expected = &self.pack.entries[self.entry_idx];
                        if kind != expected.kind
                            || hash != expected.sha256
                            || len != expected.length
                        {
                            return Err(io::Error::other(
                                "pack entry header does not match signed mirror index",
                            ));
                        }
                        self.entry_idx += 1;
                        let is_wanted = self.wanted.contains(&(kind, hash));
                        if len == 0 {
                            let actual: [u8; 32] = Sha256::new().finalize().into();
                            if actual != hash {
                                return Err(io::Error::other("empty pack entry digest mismatch"));
                            }
                            if is_wanted
                                && let Err(err) = persist_verified_bytes(self.repo, kind, hash, &[])
                            {
                                return Err(self.record_local(err));
                            }
                            self.start_next_header();
                        } else {
                            let buffered = is_wanted && len <= PACK_MAX_METADATA;
                            let temp = if is_wanted && !buffered {
                                let parent = self.repo.join(kind.dir());
                                match NamedTempFile::new_in(&parent) {
                                    Ok(temp) => Some(temp),
                                    Err(err) => return Err(self.record_local(err)),
                                }
                            } else {
                                None
                            };
                            if buffered {
                                self.entry_buf.clear();
                                self.entry_buf.reserve(len as usize);
                            }
                            self.state = ExtractState::Body {
                                kind,
                                expected_hash: hash,
                                remaining: len,
                                hasher: Sha256::new(),
                                buffered,
                                temp,
                            };
                        }
                    }
                }
                ExtractState::Body {
                    kind,
                    expected_hash,
                    remaining,
                    hasher,
                    buffered,
                    temp,
                } => {
                    let take = (*remaining as usize).min(buf.len());
                    let chunk = &buf[..take];
                    hasher.update(chunk);
                    if *buffered {
                        self.entry_buf.extend_from_slice(chunk);
                    } else if let Some(file) = temp.as_mut()
                        && let Err(err) = file.write_all(chunk)
                    {
                        return Err(self.record_local(err));
                    }
                    *remaining -= take as u64;
                    buf = &buf[take..];
                    if *remaining == 0 {
                        let actual: [u8; 32] = hasher.clone().finalize().into();
                        if actual != *expected_hash {
                            return Err(io::Error::other(format!(
                                "pack entry digest mismatch for {}",
                                hex::encode(*expected_hash)
                            )));
                        }
                        let kind = *kind;
                        let hash = *expected_hash;
                        if *buffered {
                            if let Err(err) =
                                persist_verified_bytes(self.repo, kind, hash, &self.entry_buf)
                            {
                                return Err(self.record_local(err));
                            }
                        } else if let Some(temp) = temp.take() {
                            let dest = self.repo.join(kind.dir()).join(hex::encode(hash));
                            if let Err(err) = temp.persist(dest) {
                                return Err(self.record_local(err.error));
                            }
                        }
                        self.start_next_header();
                    }
                }
                ExtractState::Done => {
                    return Err(io::Error::other("unexpected trailing data in pack stream"));
                }
            }
        }
        Ok(initial)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Like [`extract_pack`], for callers that already verified the compressed
/// pack's exact length and SHA-256 while receiving it. Distinguishes mirror
/// corruption from local filesystem errors.
pub(crate) fn extract_verified_pack(
    compressed: impl Read,
    pack: &PackRecord,
    wanted: &HashSet<(ObjectKind, [u8; 32])>,
    repo: &Path,
) -> std::result::Result<(), ExtractError> {
    extract_pack_inner(compressed, pack, wanted, repo, false)
}

/// Verify a compressed pack stream against `pack`'s outer SHA-256 and length,
/// decompress it in a single streaming pass with the thread-local Zstandard
/// decoder, verify every entry's header and SHA-256, and write only entries
/// present in `wanted` into `repo/<kind>/<hash>`.
pub(crate) fn extract_pack(
    compressed: impl Read,
    pack: &PackRecord,
    wanted: &HashSet<(ObjectKind, [u8; 32])>,
    repo: &Path,
) -> Result<()> {
    extract_pack_inner(compressed, pack, wanted, repo, true).map_err(|err| match err {
        ExtractError::Mirror(e) | ExtractError::Local(e) => e,
    })
}

struct TrackedSource<R> {
    inner: R,
    local_error: Option<io::Error>,
}

impl<R: Read> Read for TrackedSource<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.inner.read(buf) {
            Ok(n) => Ok(n),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => Err(err),
            Err(err) => {
                self.local_error = Some(err);
                Err(io::Error::other("local pack source read failed"))
            }
        }
    }
}

fn extract_pack_inner(
    compressed: impl Read,
    pack: &PackRecord,
    wanted: &HashSet<(ObjectKind, [u8; 32])>,
    repo: &Path,
    verify_outer: bool,
) -> std::result::Result<(), ExtractError> {
    let mut source = TrackedSource {
        inner: compressed,
        local_error: None,
    };
    let mut writer = PackExtractWriter::new(pack, wanted, repo);
    let decompress_res = if verify_outer {
        let mut hashing = Hashing::new((&mut source).take(pack.length.saturating_add(1)));
        let res = crate::io_util::decompress_stream(
            &mut hashing,
            &mut writer,
            Some(PAYLOAD_ZSTD_WINDOW_LOG),
            pack.uncompressed_length,
            true,
        )
        .with_context(|| format!("decompressing pack {}", pack.target_name()));
        if res.is_ok() {
            // Drain any trailing byte to catch oversized compressed input.
            if let Err(err) = with_io_buf(|buf| -> io::Result<()> {
                while hashing.read(buf)? != 0 {}
                Ok(())
            }) {
                let err = source.local_error.take().unwrap_or(err);
                return Err(ExtractError::Local(
                    anyhow::Error::new(err).context(format!("reading pack {}", pack.target_name())),
                ));
            }
            let outer = hashing.finish();
            if outer.length != pack.length || outer.sha256 != hex::encode(pack.sha256) {
                return Err(ExtractError::Mirror(anyhow::anyhow!(
                    "pack {} length or digest mismatch",
                    pack.target_name()
                )));
            }
        }
        res
    } else {
        let mut bounded = (&mut source).take(pack.length);
        crate::io_util::decompress_stream(
            &mut bounded,
            &mut writer,
            Some(PAYLOAD_ZSTD_WINDOW_LOG),
            pack.uncompressed_length,
            true,
        )
        .with_context(|| format!("decompressing pack {}", pack.target_name()))
    };
    if let Err(err) = decompress_res {
        if let Some(local) = source.local_error.take() {
            return Err(ExtractError::Local(
                anyhow::Error::new(local).context(format!("reading pack {}", pack.target_name())),
            ));
        }
        if let Some(local) = writer.local_error.take() {
            return Err(ExtractError::Local(anyhow::Error::new(local).context(
                format!("writing extracted entries from {}", pack.target_name()),
            )));
        }
        return Err(ExtractError::Mirror(err));
    }
    writer.finish().map_err(ExtractError::Mirror)
}

/// Verify every entry header and SHA-256 inside a pack whose outer length and
/// SHA-256 were already verified, without writing any extracted files to disk.
pub(crate) fn verify_verified_pack(
    compressed: impl Read,
    pack: &PackRecord,
) -> std::result::Result<(), ExtractError> {
    let empty = HashSet::new();
    extract_pack_inner(compressed, pack, &empty, Path::new("/nonexistent"), false)
}

/// Verify an existing served pack file's outer digest and every entry inside it.
pub(crate) fn verify_pack_file(file: File, pack: &PackRecord) -> Result<()> {
    let empty = HashSet::new();
    extract_pack(file, pack, &empty, Path::new("/nonexistent"))
}

/// Like [`verify_pack_file`], preserving the distinction between local I/O
/// failures (`ExtractError::Local`) and pack corruption (`ExtractError::Mirror`).
pub(crate) fn verify_pack_file_classified(
    file: File,
    pack: &PackRecord,
) -> std::result::Result<(), ExtractError> {
    let empty = HashSet::new();
    extract_pack_inner(file, pack, &empty, Path::new("/nonexistent"), true)
}

/// Error returned while streaming blobs out of a cached pack file.
pub(crate) enum PackStreamError {
    /// Error from the caller's callback (e.g. destination `ENOSPC` / `EIO`)
    /// that must abort immediately rather than falling back to another copy.
    Callback(anyhow::Error),
    /// Error reading, decompressing, or verifying the source `.cpsp` pack
    /// (including filesystem data checksum `EIO`, truncation, or digest
    /// mismatch) where an alternate cached pack or loose blob may still satisfy
    /// the request.
    Pack(anyhow::Error),
}

/// Inspect and fully verify a payload-only `.cpsp` file on disk against its
/// expected outer SHA-256, reconstructing its [`PackRecord`] directly from the
/// verified stream. Distinguishes local read/stat I/O errors
/// ([`ExtractError::Local`]) from proven corruption ([`ExtractError::Mirror`]).
pub(crate) fn inspect_pack_file(
    compressed: File,
    expected_sha256: [u8; 32],
) -> std::result::Result<PackRecord, ExtractError> {
    let file_len = compressed
        .metadata()
        .map_err(|err| ExtractError::Local(anyhow::Error::new(err)))?
        .len();
    if file_len == 0 || file_len > PACK_MAX_COMPRESSED {
        return Err(ExtractError::Mirror(anyhow::anyhow!(
            "cached pack length {file_len} outside bounds"
        )));
    }

    struct InspectWriter {
        state: InspectState,
        entries: Vec<PackEntry>,
        seen: HashSet<[u8; 32]>,
        uncompressed_length: u64,
    }

    enum InspectState {
        Magic([u8; 8], usize),
        Header([u8; 41], usize),
        Body {
            sha256: [u8; 32],
            length: u64,
            remaining: u64,
            hasher: Sha256,
        },
    }

    impl Write for InspectWriter {
        fn write(&mut self, mut buf: &[u8]) -> io::Result<usize> {
            let initial = buf.len();
            self.uncompressed_length = self
                .uncompressed_length
                .checked_add(initial as u64)
                .ok_or_else(|| io::Error::other("pack uncompressed length overflow"))?;
            while !buf.is_empty() {
                match &mut self.state {
                    InspectState::Magic(magic, pos) => {
                        let take = (8 - *pos).min(buf.len());
                        magic[*pos..*pos + take].copy_from_slice(&buf[..take]);
                        *pos += take;
                        buf = &buf[take..];
                        if *pos == 8 {
                            if magic != PACK_MAGIC {
                                return Err(io::Error::other("invalid pack magic header"));
                            }
                            self.state = InspectState::Header([0; 41], 0);
                        }
                    }
                    InspectState::Header(hdr, pos) => {
                        let take = (41 - *pos).min(buf.len());
                        hdr[*pos..*pos + take].copy_from_slice(&buf[..take]);
                        *pos += take;
                        buf = &buf[take..];
                        if *pos == 41 {
                            let kind = ObjectKind::from_u8(hdr[0])
                                .map_err(|e| io::Error::other(e.to_string()))?;
                            if kind != ObjectKind::Blobs {
                                return Err(io::Error::other(
                                    "non-payload entry in cached payload pack",
                                ));
                            }
                            let sha256: [u8; 32] = hdr[1..33].try_into().unwrap();
                            let length = u64::from_le_bytes(hdr[33..41].try_into().unwrap());
                            if length > PACK_MAX_PAYLOAD {
                                return Err(io::Error::other("pack entry exceeds payload cap"));
                            }
                            if self.entries.len() >= PACK_MAX_ENTRIES {
                                return Err(io::Error::other("pack exceeds entry count cap"));
                            }
                            if !self.seen.insert(sha256) {
                                return Err(io::Error::other("duplicate entry in payload pack"));
                            }
                            if length == 0 {
                                let actual: [u8; 32] = Sha256::new().finalize().into();
                                if actual != sha256 {
                                    return Err(io::Error::other(
                                        "empty pack entry digest mismatch",
                                    ));
                                }
                                self.entries.push(PackEntry {
                                    kind: ObjectKind::Blobs,
                                    sha256,
                                    length: 0,
                                });
                                self.state = InspectState::Header([0; 41], 0);
                            } else {
                                self.state = InspectState::Body {
                                    sha256,
                                    length,
                                    remaining: length,
                                    hasher: Sha256::new(),
                                };
                            }
                        }
                    }
                    InspectState::Body {
                        sha256,
                        length,
                        remaining,
                        hasher,
                    } => {
                        let take = (*remaining as usize).min(buf.len());
                        hasher.update(&buf[..take]);
                        *remaining -= take as u64;
                        buf = &buf[take..];
                        if *remaining == 0 {
                            let actual: [u8; 32] = hasher.clone().finalize().into();
                            if actual != *sha256 {
                                return Err(io::Error::other(format!(
                                    "pack entry digest mismatch for {}",
                                    hex::encode(*sha256)
                                )));
                            }
                            self.entries.push(PackEntry {
                                kind: ObjectKind::Blobs,
                                sha256: *sha256,
                                length: *length,
                            });
                            self.state = InspectState::Header([0; 41], 0);
                        }
                    }
                }
            }
            Ok(initial)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut source = TrackedSource {
        inner: compressed,
        local_error: None,
    };
    let mut writer = InspectWriter {
        state: InspectState::Magic([0; 8], 0),
        entries: Vec::new(),
        seen: HashSet::new(),
        uncompressed_length: 0,
    };
    let mut hashing = Hashing::new((&mut source).take(PACK_MAX_COMPRESSED.saturating_add(1)));
    let res = crate::io_util::decompress_stream(
        &mut hashing,
        &mut writer,
        Some(PAYLOAD_ZSTD_WINDOW_LOG),
        PACK_MAX_UNCOMPRESSED,
        false,
    )
    .with_context(|| format!("inspecting cached pack {}", hex::encode(expected_sha256)));
    if let Err(err) = res {
        if let Some(local) = source.local_error.take() {
            return Err(ExtractError::Local(anyhow::Error::new(local).context(
                format!("reading cached pack {}", hex::encode(expected_sha256)),
            )));
        }
        return Err(ExtractError::Mirror(err));
    }
    if let Err(err) = with_io_buf(|buf| -> io::Result<()> {
        while hashing.read(buf)? != 0 {}
        Ok(())
    }) {
        let local = source.local_error.take().unwrap_or(err);
        return Err(ExtractError::Local(anyhow::Error::new(local).context(
            format!("reading cached pack {}", hex::encode(expected_sha256)),
        )));
    }
    let outer = hashing.finish();
    if outer.length != file_len || outer.sha256 != hex::encode(expected_sha256) {
        return Err(ExtractError::Mirror(anyhow::anyhow!(
            "cached pack {} length or digest mismatch",
            hex::encode(expected_sha256)
        )));
    }
    if !matches!(writer.state, InspectState::Header(_, 0)) || writer.entries.is_empty() {
        return Err(ExtractError::Mirror(anyhow::anyhow!(
            "cached pack stream truncated or empty"
        )));
    }
    Ok(PackRecord {
        sha256: expected_sha256,
        length: outer.length,
        uncompressed_length: writer.uncompressed_length,
        entries: writer.entries,
    })
}

/// Verify a compressed pack's outer SHA-256 and length, decompress it in one
/// streaming pass, verify every entry's header and SHA-256, and invoke
/// `on_blob(sha256, bytes)` for each entry whose hash is in `wanted`.
///
/// Distinguishes caller callback errors ([`PackStreamError::Callback`]) from
/// source pack read/corruption errors ([`PackStreamError::Pack`]).
pub(crate) fn stream_pack_blobs(
    compressed: impl Read,
    pack: &PackRecord,
    wanted: &HashSet<[u8; 32]>,
    mut on_blob: impl FnMut([u8; 32], &[u8]) -> Result<()>,
) -> std::result::Result<(), PackStreamError> {
    struct CallbackWriter<'a, F> {
        pack: &'a PackRecord,
        wanted: &'a HashSet<[u8; 32]>,
        on_blob: &'a mut F,
        state: CallbackState,
        entry_idx: usize,
        entry_buf: Vec<u8>,
        delivered: usize,
        callback_err: Option<anyhow::Error>,
    }

    enum CallbackState {
        Magic([u8; 8], usize),
        Header([u8; 41], usize),
        Body {
            expected_hash: [u8; 32],
            remaining: u64,
            hasher: Sha256,
            wanted: bool,
        },
        Done,
    }

    impl<F: FnMut([u8; 32], &[u8]) -> Result<()>> CallbackWriter<'_, F> {
        fn start_next(&mut self) {
            if self.entry_idx >= self.pack.entries.len() {
                self.state = CallbackState::Done;
            } else {
                self.state = CallbackState::Header([0; 41], 0);
            }
        }
    }

    impl<F: FnMut([u8; 32], &[u8]) -> Result<()>> Write for CallbackWriter<'_, F> {
        fn write(&mut self, mut buf: &[u8]) -> io::Result<usize> {
            let initial = buf.len();
            while !buf.is_empty() {
                match &mut self.state {
                    CallbackState::Magic(magic, pos) => {
                        let take = (8 - *pos).min(buf.len());
                        magic[*pos..*pos + take].copy_from_slice(&buf[..take]);
                        *pos += take;
                        buf = &buf[take..];
                        if *pos == 8 {
                            if magic != PACK_MAGIC {
                                return Err(io::Error::other("invalid pack magic header"));
                            }
                            self.start_next();
                        }
                    }
                    CallbackState::Header(hdr, pos) => {
                        let take = (41 - *pos).min(buf.len());
                        hdr[*pos..*pos + take].copy_from_slice(&buf[..take]);
                        *pos += take;
                        buf = &buf[take..];
                        if *pos == 41 {
                            let kind = ObjectKind::from_u8(hdr[0])
                                .map_err(|e| io::Error::other(e.to_string()))?;
                            let hash: [u8; 32] = hdr[1..33].try_into().unwrap();
                            let len = u64::from_le_bytes(hdr[33..41].try_into().unwrap());
                            let expected = &self.pack.entries[self.entry_idx];
                            if kind != ObjectKind::Blobs
                                || kind != expected.kind
                                || hash != expected.sha256
                                || len != expected.length
                                || len > PACK_MAX_PAYLOAD
                            {
                                return Err(io::Error::other(
                                    "pack entry header does not match cached pack index",
                                ));
                            }
                            self.entry_idx += 1;
                            let is_wanted = self.wanted.contains(&hash);
                            if len == 0 {
                                let actual: [u8; 32] = Sha256::new().finalize().into();
                                if actual != hash {
                                    return Err(io::Error::other(
                                        "empty pack entry digest mismatch",
                                    ));
                                }
                                if is_wanted {
                                    if let Err(err) = (self.on_blob)(hash, &[]) {
                                        self.callback_err = Some(err);
                                        return Err(io::Error::other("pack blob callback failed"));
                                    }
                                    self.delivered += 1;
                                }
                                self.start_next();
                            } else {
                                if is_wanted {
                                    self.entry_buf.clear();
                                    self.entry_buf.reserve(len as usize);
                                }
                                self.state = CallbackState::Body {
                                    expected_hash: hash,
                                    remaining: len,
                                    hasher: Sha256::new(),
                                    wanted: is_wanted,
                                };
                            }
                        }
                    }
                    CallbackState::Body {
                        expected_hash,
                        remaining,
                        hasher,
                        wanted,
                    } => {
                        let take = (*remaining as usize).min(buf.len());
                        let chunk = &buf[..take];
                        hasher.update(chunk);
                        if *wanted {
                            self.entry_buf.extend_from_slice(chunk);
                        }
                        *remaining -= take as u64;
                        buf = &buf[take..];
                        if *remaining == 0 {
                            let actual: [u8; 32] = hasher.clone().finalize().into();
                            if actual != *expected_hash {
                                return Err(io::Error::other(format!(
                                    "pack entry digest mismatch for {}",
                                    hex::encode(*expected_hash)
                                )));
                            }
                            if *wanted {
                                let hash = *expected_hash;
                                if let Err(err) = (self.on_blob)(hash, &self.entry_buf) {
                                    self.callback_err = Some(err);
                                    return Err(io::Error::other("pack blob callback failed"));
                                }
                                self.delivered += 1;
                            }
                            self.start_next();
                        }
                    }
                    CallbackState::Done => {
                        return Err(io::Error::other("unexpected trailing data in pack stream"));
                    }
                }
            }
            Ok(initial)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut source = TrackedSource {
        inner: compressed,
        local_error: None,
    };
    let mut writer = CallbackWriter {
        pack,
        wanted,
        on_blob: &mut on_blob,
        state: CallbackState::Magic([0; 8], 0),
        entry_idx: 0,
        entry_buf: Vec::new(),
        delivered: 0,
        callback_err: None,
    };
    let mut hashing = Hashing::new((&mut source).take(pack.length.saturating_add(1)));
    let res = crate::io_util::decompress_stream(
        &mut hashing,
        &mut writer,
        Some(PAYLOAD_ZSTD_WINDOW_LOG),
        pack.uncompressed_length,
        true,
    )
    .with_context(|| format!("decompressing cached pack {}", pack.target_name()));
    if let Err(err) = res {
        if let Some(cb_err) = writer.callback_err.take() {
            return Err(PackStreamError::Callback(cb_err));
        }
        if let Some(local) = source.local_error.take() {
            return Err(PackStreamError::Pack(
                anyhow::Error::new(local)
                    .context(format!("reading cached pack {}", pack.target_name())),
            ));
        }
        return Err(PackStreamError::Pack(err));
    }
    if let Err(err) = with_io_buf(|buf| -> io::Result<()> {
        while hashing.read(buf)? != 0 {}
        Ok(())
    }) {
        let local = source.local_error.take().unwrap_or(err);
        return Err(PackStreamError::Pack(
            anyhow::Error::new(local)
                .context(format!("reading cached pack {}", pack.target_name())),
        ));
    }
    let outer = hashing.finish();
    if outer.length != pack.length || outer.sha256 != hex::encode(pack.sha256) {
        return Err(PackStreamError::Pack(anyhow::anyhow!(
            "cached pack {} length or digest mismatch",
            pack.target_name()
        )));
    }
    if !matches!(writer.state, CallbackState::Done) || writer.entry_idx != pack.entries.len() {
        return Err(PackStreamError::Pack(anyhow::anyhow!(
            "cached pack stream ended early"
        )));
    }
    if writer.delivered != wanted.len() {
        return Err(PackStreamError::Pack(anyhow::anyhow!(
            "cached pack {} missing requested blob(s)",
            pack.target_name()
        )));
    }
    Ok(())
}

/// Open a public file (`0o644`) for writing inside a staging directory.
pub(crate) fn create_stage_public(path: &Path) -> Result<File> {
    let file = OpenOptions::new().create_new(true).write(true).open(path)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o644))?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirror_index_and_pack_round_trip() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join("blobs"))?;
        std::fs::create_dir_all(repo.join("manifests"))?;
        let data_a = b"hello world from file a\n".repeat(40);
        let data_b = b"hello world from file b\n".repeat(60);
        let hash_a = crate::model::digest(&data_a);
        let hash_b = crate::model::digest(&data_b);
        std::fs::write(repo.join("blobs").join(&hash_a), &data_a)?;
        std::fs::write(repo.join("manifests").join(&hash_b), &data_b)?;

        let repo_dir = RepoDir::open(&repo)?;
        let stage = dir.path().join("stage");
        std::fs::create_dir(&stage)?;
        let entries = vec![
            PackEntry {
                kind: ObjectKind::Blobs,
                sha256: parse_hash_bytes(&hash_a)?,
                length: data_a.len() as u64,
            },
            PackEntry {
                kind: ObjectKind::Manifests,
                sha256: parse_hash_bytes(&hash_b)?,
                length: data_b.len() as u64,
            },
        ];
        let (pack, pack_path) = write_pack(&repo_dir, entries, &stage, PACK_PAYLOAD_ZSTD_LEVEL)?;
        verify_pack_file(File::open(&pack_path)?, &pack)?;

        let data_c = b"standalone blob payload\n".repeat(16);
        let hash_c = crate::model::digest(&data_c);
        let index = MirrorIndex {
            packs: vec![pack.clone()],
            standalone: vec![StandaloneRecord {
                kind: ObjectKind::Blobs,
                delta_name: None,
                obj_sha256: parse_hash_bytes(&hash_c)?,
                obj_length: data_c.len() as u64,
                stored_sha256: parse_hash_bytes(&hash_c)?,
                stored_length: data_c.len() as u64,
                compressed: false,
            }],
        };
        let encoded = index.encode()?;
        let decoded = MirrorIndex::decode(&encoded)?;
        assert_eq!(decoded, index);

        // Extract only one of the two entries into a fresh cache repo.
        let cache = dir.path().join("cache");
        std::fs::create_dir_all(cache.join("blobs"))?;
        std::fs::create_dir_all(cache.join("manifests"))?;
        let mut wanted = HashSet::new();
        wanted.insert((ObjectKind::Blobs, parse_hash_bytes(&hash_a)?));
        extract_pack(File::open(&pack_path)?, &pack, &wanted, &cache)?;
        assert_eq!(std::fs::read(cache.join("blobs").join(&hash_a))?, data_a);
        assert!(!cache.join("manifests").join(&hash_b).exists());

        // Truncated or bit-flipped packs must fail verification without leaving
        // partial objects at their final names.
        let raw = std::fs::read(&pack_path)?;
        let truncated = &raw[..raw.len() - 1];
        assert!(extract_pack(truncated, &pack, &wanted, &cache).is_err());
        let mut flipped = raw.clone();
        let mid = flipped.len() / 2;
        flipped[mid] ^= 1;
        assert!(extract_pack(flipped.as_slice(), &pack, &wanted, &cache).is_err());
        // A pack whose decompressed entry mismatches its signed index record is rejected as Mirror.
        let mut forged_record = pack.clone();
        forged_record.entries[0].sha256[0] ^= 1;
        assert!(matches!(
            extract_verified_pack(raw.as_slice(), &forged_record, &wanted, &cache),
            Err(ExtractError::Mirror(_))
        ));
        // A missing destination directory is reported as Local, never Mirror.
        let missing = dir.path().join("does-not-exist");
        assert!(matches!(
            extract_verified_pack(raw.as_slice(), &pack, &wanted, &missing),
            Err(ExtractError::Local(_))
        ));
        Ok(())
    }

    #[test]
    fn mirror_index_validation_rejects_malformed_records() -> Result<()> {
        let hash_a = [0x11u8; 32];
        let hash_b = [0x22u8; 32];
        let valid_pack = PackRecord {
            sha256: [0xaa; 32],
            length: 100,
            uncompressed_length: 8 + 41 + 10,
            entries: vec![PackEntry {
                kind: ObjectKind::Blobs,
                sha256: hash_a,
                length: 10,
            }],
        };

        // Duplicate object between pack and standalone.
        let dup = MirrorIndex {
            packs: vec![valid_pack.clone()],
            standalone: vec![StandaloneRecord {
                kind: ObjectKind::Blobs,
                delta_name: None,
                obj_sha256: hash_a,
                obj_length: 10,
                stored_sha256: hash_a,
                stored_length: 10,
                compressed: false,
            }],
        };
        assert!(MirrorIndex::decode(&dup.encode()?).is_err());

        // Mismatched uncompressed_length vs entries sum.
        let mut bad_sum = valid_pack.clone();
        bad_sum.uncompressed_length += 1;
        let bad_sum_idx = MirrorIndex {
            packs: vec![bad_sum],
            standalone: vec![],
        };
        assert!(MirrorIndex::decode(&bad_sum_idx.encode()?).is_err());

        // Oversized compressed pack.
        let mut oversized = valid_pack;
        oversized.length = PACK_MAX_COMPRESSED + 1;
        let oversized_idx = MirrorIndex {
            packs: vec![oversized],
            standalone: vec![],
        };
        assert!(MirrorIndex::decode(&oversized_idx.encode()?).is_err());

        // Uncompressed standalone with mismatched stored_sha256.
        let bad_raw = MirrorIndex {
            packs: vec![],
            standalone: vec![StandaloneRecord {
                kind: ObjectKind::Blobs,
                delta_name: None,
                obj_sha256: hash_a,
                obj_length: 10,
                stored_sha256: hash_b,
                stored_length: 10,
                compressed: false,
            }],
        };
        assert!(MirrorIndex::decode(&bad_raw.encode()?).is_err());

        // Compressed flag on non-Blob standalone.
        let bad_flag = MirrorIndex {
            packs: vec![],
            standalone: vec![StandaloneRecord {
                kind: ObjectKind::Manifests,
                delta_name: None,
                obj_sha256: hash_a,
                obj_length: 100,
                stored_sha256: hash_b,
                stored_length: 50,
                compressed: true,
            }],
        };
        assert!(MirrorIndex::decode(&bad_flag.encode()?).is_err());
        Ok(())
    }
}
