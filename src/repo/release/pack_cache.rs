//! Pack-backed local payload cache (`repo/packs/`).
//!
//! Instead of exploding downloaded payload packs into tens of thousands of
//! loose `blobs/<sha256>` files on disk, mirror caches persist verified
//! content-addressed payload packs intact under `packs/<pack_sha256>.cpsp`
//! alongside a compact Zstandard-compressed binary index (`packs/index`).
//! Large standalone blobs (`> 512 KiB`), deltas, and publisher repos continue
//! storing loose files under `blobs/<sha256>`, and [`PayloadStore`] serves both
//! transparently with verified fallback across all copies.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File},
    io::{Read, Seek, Write},
    path::Path,
    sync::Mutex,
};

use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{AtFlags, Mode, mkdirat, unlinkat};
use tempfile::NamedTempFile;

use super::pack::{
    self, ObjectKind, PACK_MAX_COMPRESSED, PACK_MAX_ENTRIES, PACK_MAX_PAYLOAD,
    PACK_MAX_UNCOMPRESSED, PackEntry, PackRecord, PackStreamError, parse_hash_bytes,
};
use crate::{
    image::root::Root,
    io_util::{RepoDir, compress_bytes, decompress_bytes},
    model::{Node, digest_reader, validate_digest},
    parallel,
    repo::read_limited,
};

pub(crate) const PACKS_DIR: &str = "packs";
const PACK_CACHE_INDEX: &str = "index";
const PACK_CACHE_MAGIC: &[u8; 8] = b"CPSPC001";
// Cumulative multi-release local index caps, independent of a single mirror
// release's network `INDEX_LIMIT`.
const PACK_CACHE_COMPRESSED_LIMIT: u64 = 256 * 1024 * 1024;
const PACK_CACHE_DECOMPRESSED_LIMIT: u64 = 1024 * 1024 * 1024;
const PACK_CACHE_ZSTD_LEVEL: i32 = 1;

/// Metadata for one verified payload pack stored under `repo/packs/<sha256>.cpsp`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CachedPack {
    pub sha256: [u8; 32],
    pub length: u64,
    pub uncompressed_length: u64,
    /// `(blob_sha256, blob_length)` in exact pack stream order.
    pub entries: Vec<([u8; 32], u64)>,
}

impl CachedPack {
    pub(crate) fn from_record(record: &PackRecord) -> Result<Self> {
        let mut entries = Vec::with_capacity(record.entries.len());
        let mut seen = HashSet::with_capacity(record.entries.len());
        for entry in &record.entries {
            ensure!(
                entry.kind == ObjectKind::Blobs,
                "only payload-only packs can be stored in the local pack cache"
            );
            ensure!(
                seen.insert(entry.sha256),
                "duplicate payload entry in cached pack record"
            );
            entries.push((entry.sha256, entry.length));
        }
        Ok(Self {
            sha256: record.sha256,
            length: record.length,
            uncompressed_length: record.uncompressed_length,
            entries,
        })
    }

    pub(crate) fn to_record(&self) -> PackRecord {
        PackRecord {
            sha256: self.sha256,
            length: self.length,
            uncompressed_length: self.uncompressed_length,
            entries: self
                .entries
                .iter()
                .map(|&(sha256, length)| PackEntry {
                    kind: ObjectKind::Blobs,
                    sha256,
                    length,
                })
                .collect(),
        }
    }

    pub(crate) fn file_name(&self) -> String {
        pack_file_name(&self.sha256)
    }
}

pub(crate) fn pack_file_name(sha256: &[u8; 32]) -> String {
    format!("{}.cpsp", hex::encode(sha256))
}

/// Persistent local index of payload packs stored in `repo/packs/`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct PackCacheIndex {
    pub packs: BTreeMap<[u8; 32], CachedPack>,
    /// `blob_sha256 -> [(pack_sha256, blob_length)]`.
    by_blob: HashMap<[u8; 32], Vec<([u8; 32], u64)>>,
}

struct LoadedIndex {
    index: PackCacheIndex,
    missing: bool,
    damaged: bool,
}

impl PackCacheIndex {
    fn rebuild_lookup(&mut self) {
        self.by_blob.clear();
        for (&pack_sha, pack) in &self.packs {
            for &(blob_sha, blob_len) in &pack.entries {
                self.by_blob
                    .entry(blob_sha)
                    .or_default()
                    .push((pack_sha, blob_len));
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn insert(&mut self, pack: CachedPack) {
        let pack_sha = pack.sha256;
        if self.packs.insert(pack_sha, pack).is_some() {
            self.rebuild_lookup();
            return;
        }
        if let Some(inserted) = self.packs.get(&pack_sha) {
            for &(blob_sha, blob_len) in &inserted.entries {
                self.by_blob
                    .entry(blob_sha)
                    .or_default()
                    .push((pack_sha, blob_len));
            }
        }
    }

    /// Insert a batch of packs and rebuild the reverse lookup table once in O(N).
    pub(crate) fn insert_batch(&mut self, packs: impl IntoIterator<Item = CachedPack>) {
        for pack in packs {
            self.packs.insert(pack.sha256, pack);
        }
        self.rebuild_lookup();
    }

    pub(crate) fn retain_packs(&mut self, keep: impl Fn(&[u8; 32], &CachedPack) -> bool) {
        self.packs.retain(|sha, pack| keep(sha, pack));
        self.rebuild_lookup();
    }

    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        let mut raw_len: u64 = 12;
        for pack in self.packs.values() {
            let entry_bytes = (pack.entries.len() as u64)
                .checked_mul(40)
                .and_then(|n| n.checked_add(52))
                .context("local pack cache index size overflow")?;
            raw_len = raw_len
                .checked_add(entry_bytes)
                .context("local pack cache index size overflow")?;
        }
        ensure!(
            raw_len <= PACK_CACHE_DECOMPRESSED_LIMIT,
            "local pack cache index uncompressed size exceeds {PACK_CACHE_DECOMPRESSED_LIMIT} bytes"
        );
        let mut buf = Vec::with_capacity(usize::try_from(raw_len)?);
        buf.extend_from_slice(PACK_CACHE_MAGIC);
        buf.extend_from_slice(&u32::try_from(self.packs.len())?.to_le_bytes());
        for pack in self.packs.values() {
            buf.extend_from_slice(&pack.sha256);
            buf.extend_from_slice(&pack.length.to_le_bytes());
            buf.extend_from_slice(&pack.uncompressed_length.to_le_bytes());
            buf.extend_from_slice(&u32::try_from(pack.entries.len())?.to_le_bytes());
            for &(blob_sha, blob_len) in &pack.entries {
                buf.extend_from_slice(&blob_sha);
                buf.extend_from_slice(&blob_len.to_le_bytes());
            }
        }
        let compressed = compress_bytes(&buf, PACK_CACHE_ZSTD_LEVEL)?;
        ensure!(
            compressed.len() as u64 <= PACK_CACHE_COMPRESSED_LIMIT,
            "local pack cache index exceeds {PACK_CACHE_COMPRESSED_LIMIT} bytes"
        );
        Ok(compressed)
    }

    pub(crate) fn decode(compressed: &[u8]) -> Result<Self> {
        ensure!(
            compressed.len() as u64 <= PACK_CACHE_COMPRESSED_LIMIT,
            "local pack cache index exceeds {PACK_CACHE_COMPRESSED_LIMIT} bytes"
        );
        let raw = decompress_bytes(compressed, PACK_CACHE_DECOMPRESSED_LIMIT)
            .context("decompressing local pack cache index")?;
        let mut cursor = SliceReader(&raw);
        let magic = cursor.bytes(8)?;
        ensure!(
            magic == PACK_CACHE_MAGIC,
            "unsupported local pack cache index magic"
        );
        let pack_count = cursor.u32()? as usize;
        let mut packs = BTreeMap::new();
        for _ in 0..pack_count {
            let sha256 = cursor.hash()?;
            let length = cursor.u64()?;
            let uncompressed_length = cursor.u64()?;
            let entry_count = cursor.u32()? as usize;
            ensure!(
                entry_count > 0 && entry_count <= PACK_MAX_ENTRIES,
                "invalid pack cache entry count {entry_count}"
            );
            ensure!(
                length > 0 && length <= PACK_MAX_COMPRESSED,
                "invalid pack cache compressed length {length}"
            );
            ensure!(
                uncompressed_length <= PACK_MAX_UNCOMPRESSED,
                "invalid pack cache uncompressed length {uncompressed_length}"
            );
            let mut entries = Vec::with_capacity(entry_count.min(4096));
            let mut seen_blobs = HashSet::with_capacity(entry_count.min(4096));
            let mut expected_uncompressed = 8u64;
            for _ in 0..entry_count {
                let blob_sha = cursor.hash()?;
                let blob_len = cursor.u64()?;
                ensure!(
                    blob_len <= PACK_MAX_PAYLOAD,
                    "invalid pack cache blob length {blob_len}"
                );
                ensure!(
                    seen_blobs.insert(blob_sha),
                    "duplicate blob in local pack cache record"
                );
                expected_uncompressed = expected_uncompressed
                    .checked_add(41)
                    .and_then(|n| n.checked_add(blob_len))
                    .context("pack cache uncompressed length overflow")?;
                entries.push((blob_sha, blob_len));
            }
            ensure!(
                expected_uncompressed == uncompressed_length,
                "pack cache uncompressed length mismatch"
            );
            ensure!(
                packs
                    .insert(
                        sha256,
                        CachedPack {
                            sha256,
                            length,
                            uncompressed_length,
                            entries,
                        },
                    )
                    .is_none(),
                "duplicate pack in local pack cache index"
            );
        }
        ensure!(
            cursor.0.is_empty(),
            "trailing bytes in local pack cache index"
        );
        let mut index = Self {
            packs,
            by_blob: HashMap::new(),
        };
        index.rebuild_lookup();
        Ok(index)
    }

    /// Load `repo/packs/index` safely via `RepoDir` (`O_NOFOLLOW`), distinguishing
    /// an absent index from a truncated, oversized, or undecodable one.
    fn load_from_checked(repo_dir: &RepoDir) -> Result<LoadedIndex> {
        let Some(file) = repo_dir.optional_file(&format!("{PACKS_DIR}/{PACK_CACHE_INDEX}"))? else {
            return Ok(LoadedIndex {
                index: Self::default(),
                missing: true,
                damaged: false,
            });
        };
        if file.metadata()?.len() > PACK_CACHE_COMPRESSED_LIMIT {
            return Ok(LoadedIndex {
                index: Self::default(),
                missing: false,
                damaged: true,
            });
        }
        let bytes = read_limited(file, PACK_CACHE_COMPRESSED_LIMIT)?;
        match Self::decode(&bytes) {
            Ok(index) => Ok(LoadedIndex {
                index,
                missing: false,
                damaged: false,
            }),
            Err(_) => Ok(LoadedIndex {
                index: Self::default(),
                missing: false,
                damaged: true,
            }),
        }
    }

    /// Atomically write `repo/packs/index` (`0o600`) through a pinned `Root`
    /// descriptor so symlinks cannot redirect the write. Always fsyncs the
    /// temporary file before renaming so a crash never leaves a zero-length or
    /// truncated index in place.
    pub(crate) fn save_to(&self, repo: &Path, sync_dir: bool) -> Result<()> {
        let packs_root = ensure_packs_dir(repo)?;
        let dir_path = Root::fd_path(packs_root.as_file());
        let encoded = self.encode()?;
        let mut temp = NamedTempFile::new_in(&dir_path)?;
        temp.write_all(&encoded)?;
        temp.as_file().sync_all()?;
        temp.persist(dir_path.join(PACK_CACHE_INDEX))?;
        if sync_dir {
            packs_root.as_file().sync_all()?;
        }
        Ok(())
    }
}

/// Ensure `repo/packs` exists as a private (`0o700`) directory beneath `repo`
/// without following symlinks, and return a pinned [`Root`] handle to it.
pub(crate) fn ensure_packs_dir(repo: &Path) -> Result<Root> {
    let root = Root::open(repo)?;
    match mkdirat(root.as_file(), PACKS_DIR, Mode::from_raw_mode(0o700)) {
        Ok(()) | Err(rustix::io::Errno::EXIST) => {}
        Err(err) => return Err(err.into()),
    }
    root.subdir(PACKS_DIR)
}

/// Reconcile `repo/packs/*.cpsp` files on disk against an optional existing
/// `PackCacheIndex`, self-healing any unindexed valid packs (from a damaged
/// index or interrupted fetch) by cryptographically inspecting their streams.
struct ReconciledPacks {
    index: PackCacheIndex,
    /// Pack filenames present on disk with valid records in `index`.
    indexed_on_disk: HashSet<String>,
    /// Corrupt `.cpsp` files and leftover `.tmp*` files that cannot be recovered.
    orphans: Vec<(String, u64)>,
    /// Records from `existing` whose file on disk was missing or corrupt.
    stale_pack_shas: HashSet<[u8; 32]>,
    /// True if any unindexed intact pack was recovered from disk.
    recovered_any: bool,
    /// Pack SHAs verified end-to-end during recovery.
    verified_shas: HashSet<[u8; 32]>,
}

fn is_not_found(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause.downcast_ref::<rustix::io::Errno>() == Some(&rustix::io::Errno::NOENT)
            || cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    })
}

fn reconcile_packs_on_disk(
    repo: &Path,
    existing: Option<&PackCacheIndex>,
    verify_existing: bool,
    skip_shas: &HashSet<[u8; 32]>,
    abort_on_local_io: bool,
) -> Result<ReconciledPacks> {
    let root = match Root::open(repo) {
        Ok(root) => root,
        Err(err) if !abort_on_local_io || is_not_found(&err) => {
            return Ok(ReconciledPacks {
                index: PackCacheIndex::default(),
                indexed_on_disk: HashSet::new(),
                orphans: Vec::new(),
                stale_pack_shas: HashSet::new(),
                recovered_any: false,
                verified_shas: HashSet::new(),
            });
        }
        Err(err) => return Err(err),
    };
    let packs_root = match root.subdir(PACKS_DIR) {
        Ok(packs_root) => packs_root,
        Err(err) if !abort_on_local_io || is_not_found(&err) => {
            let stale_pack_shas = existing
                .map(|idx| idx.packs.keys().copied().collect())
                .unwrap_or_default();
            return Ok(ReconciledPacks {
                index: PackCacheIndex::default(),
                indexed_on_disk: HashSet::new(),
                orphans: Vec::new(),
                stale_pack_shas,
                recovered_any: false,
                verified_shas: HashSet::new(),
            });
        }
        Err(err) => return Err(err.context("opening packs directory")),
    };

    let mut disk_packs: Vec<([u8; 32], String, u64)> = Vec::new();
    let mut temp_orphans: Vec<(String, u64)> = Vec::new();
    let entries = match fs::read_dir(Root::fd_path(packs_root.as_file())) {
        Ok(entries) => entries,
        Err(_) if !abort_on_local_io => {
            return Ok(ReconciledPacks {
                index: PackCacheIndex::default(),
                indexed_on_disk: HashSet::new(),
                orphans: Vec::new(),
                stale_pack_shas: HashSet::new(),
                recovered_any: false,
                verified_shas: HashSet::new(),
            });
        }
        Err(err) => return Err(err.into()),
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) if !abort_on_local_io => continue,
            Err(err) => return Err(err.into()),
        };
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        // Unlocked readers can race a concurrent fetch renaming `.tmp*` files.
        let file_type = match entry.file_type() {
            Ok(ft) => ft,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound || !abort_on_local_io => {
                continue;
            }
            Err(err) => return Err(err.into()),
        };
        if !file_type.is_file() {
            continue;
        }
        let disk_len = match entry.metadata() {
            Ok(meta) => meta.len(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound || !abort_on_local_io => {
                continue;
            }
            Err(err) => return Err(err.into()),
        };
        if let Some(hex_sha) = name.strip_suffix(".cpsp")
            && validate_digest(hex_sha).is_ok()
        {
            let pack_sha = parse_hash_bytes(hex_sha)?;
            if skip_shas.contains(&pack_sha) {
                continue;
            }
            disk_packs.push((pack_sha, name, disk_len));
        } else if name.starts_with(".tmp") {
            temp_orphans.push((name, disk_len));
        }
    }

    let mut kept_packs: Vec<CachedPack> = Vec::with_capacity(disk_packs.len());
    let mut indexed_on_disk = HashSet::new();
    let mut to_check: Vec<([u8; 32], String, u64, Option<CachedPack>)> = Vec::new();

    for (pack_sha, name, disk_len) in disk_packs {
        if let Some(pack) = existing.and_then(|idx| idx.packs.get(&pack_sha))
            && pack.length == disk_len
        {
            if verify_existing {
                to_check.push((pack_sha, name, disk_len, Some(pack.clone())));
            } else {
                indexed_on_disk.insert(name);
                kept_packs.push(pack.clone());
            }
        } else {
            to_check.push((pack_sha, name, disk_len, None));
        }
    }

    let mut orphans = temp_orphans;
    let mut recovered_any = false;
    let mut verified_shas = HashSet::new();

    if !to_check.is_empty() {
        enum CheckResult {
            Keep {
                pack_sha: [u8; 32],
                name: String,
                pack: CachedPack,
                recovered: bool,
            },
            Corrupt {
                name: String,
                disk_len: u64,
            },
            Vanished,
        }

        let checked = parallel::map_on(6, &to_check, |(pack_sha, name, disk_len, known)| {
            if let Some(pack) = known {
                match packs_root.file(name) {
                    Ok(file) => match pack::verify_pack_file_classified(file, &pack.to_record()) {
                        Ok(()) => {
                            return Ok(CheckResult::Keep {
                                pack_sha: *pack_sha,
                                name: name.clone(),
                                pack: pack.clone(),
                                recovered: false,
                            });
                        }
                        Err(pack::ExtractError::Local(err)) => {
                            if abort_on_local_io {
                                return Err(err.context(format!("verifying cached pack {name}")));
                            }
                            return Ok(CheckResult::Vanished);
                        }
                        Err(pack::ExtractError::Mirror(_)) => {}
                    },
                    Err(err) if is_not_found(&err) => return Ok(CheckResult::Vanished),
                    Err(err) => {
                        if abort_on_local_io {
                            return Err(err.context(format!("opening cached pack {name}")));
                        }
                        return Ok(CheckResult::Vanished);
                    }
                }
            }
            // Either unindexed (damaged index / killed fetch) or the existing
            // record did not match the file (corrupt file or tampered index).
            let file = match packs_root.file(name) {
                Ok(file) => file,
                Err(err) if is_not_found(&err) => return Ok(CheckResult::Vanished),
                Err(err) => {
                    if abort_on_local_io {
                        return Err(err.context(format!("opening cached pack {name}")));
                    }
                    return Ok(CheckResult::Vanished);
                }
            };
            match pack::inspect_pack_file(file, *pack_sha) {
                Ok(record) => match CachedPack::from_record(&record) {
                    Ok(cached) => Ok(CheckResult::Keep {
                        pack_sha: *pack_sha,
                        name: name.clone(),
                        pack: cached,
                        recovered: true,
                    }),
                    Err(_) => Ok(CheckResult::Corrupt {
                        name: name.clone(),
                        disk_len: *disk_len,
                    }),
                },
                Err(pack::ExtractError::Local(err)) => {
                    if abort_on_local_io {
                        return Err(err.context(format!("inspecting cached pack {name}")));
                    }
                    Ok(CheckResult::Vanished)
                }
                Err(pack::ExtractError::Mirror(_)) => Ok(CheckResult::Corrupt {
                    name: name.clone(),
                    disk_len: *disk_len,
                }),
            }
        })?;
        for outcome in checked {
            match outcome {
                CheckResult::Keep {
                    pack_sha,
                    name,
                    pack,
                    recovered,
                } => {
                    indexed_on_disk.insert(name);
                    kept_packs.push(pack);
                    verified_shas.insert(pack_sha);
                    recovered_any |= recovered;
                }
                CheckResult::Corrupt { name, disk_len } => {
                    orphans.push((name, disk_len));
                }
                CheckResult::Vanished => {}
            }
        }
    }

    let mut index = PackCacheIndex::default();
    index.insert_batch(kept_packs);

    let stale_pack_shas = existing
        .map(|idx| {
            idx.packs
                .keys()
                .filter(|sha| !index.packs.contains_key(*sha) && !skip_shas.contains(*sha))
                .copied()
                .collect()
        })
        .unwrap_or_default();

    Ok(ReconciledPacks {
        index,
        indexed_on_disk,
        orphans,
        stale_pack_shas,
        recovered_any,
        verified_shas,
    })
}

/// Merge newly persisted payload packs into `repo/packs/index` atomically.
/// Recovers any intact unindexed packs already on disk (from a damaged index
/// or interrupted fetch) while skipping redundant re-verification of `new_packs`.
pub(crate) fn record_packs(repo: &Path, new_packs: &[PackRecord]) -> Result<()> {
    if new_packs.is_empty() {
        return Ok(());
    }
    let repo_dir = RepoDir::open(repo)?;
    let loaded = PackCacheIndex::load_from_checked(&repo_dir).unwrap_or_else(|_| LoadedIndex {
        index: PackCacheIndex::default(),
        missing: false,
        damaged: true,
    });
    let existing = (!loaded.damaged && !loaded.missing).then_some(&loaded.index);
    let new_shas: HashSet<[u8; 32]> = new_packs.iter().map(|p| p.sha256).collect();
    let mut index = reconcile_packs_on_disk(repo, existing, false, &new_shas, false)?.index;
    let new_cached: Vec<CachedPack> = new_packs
        .iter()
        .map(CachedPack::from_record)
        .collect::<Result<_>>()?;
    index.insert_batch(new_cached);
    index.save_to(repo, false)
}

/// Verified payload content yielded by [`PayloadStore::visit_blobs`].
pub(crate) enum BlobContent<'a> {
    /// Small payload streamed and verified directly from a cached pack.
    Bytes(&'a [u8]),
    /// Loose payload file verified on disk (rewound to byte 0).
    File(File),
}

/// Read-only view over a repository's payload storage: both loose
/// `blobs/<sha256>` files and packed `packs/<pack_sha256>.cpsp` archives.
pub(crate) struct PayloadStore {
    repo_dir: RepoDir,
    index: PackCacheIndex,
    verified_packs: Mutex<HashMap<[u8; 32], bool>>,
}

impl PayloadStore {
    pub(crate) fn open(repo: &Path) -> Result<Self> {
        let repo_dir = RepoDir::open(repo)?;
        // Best-effort index loading for read-only consumers: an unreadable or
        // damaged `packs/index` falls back to reconciling intact `.cpsp` files
        // and serving loose `blobs/` rather than blocking all reads.
        let loaded = PackCacheIndex::load_from_checked(&repo_dir).unwrap_or_else(|_| LoadedIndex {
            index: PackCacheIndex::default(),
            missing: false,
            damaged: true,
        });
        let existing = (!loaded.damaged && !loaded.missing).then_some(&loaded.index);
        let empty = HashSet::new();
        let reconciled = reconcile_packs_on_disk(repo, existing, false, &empty, false)?;
        let mut verified = HashMap::with_capacity(reconciled.verified_shas.len());
        for sha in reconciled.verified_shas {
            verified.insert(sha, true);
        }
        Ok(Self {
            repo_dir,
            index: reconciled.index,
            verified_packs: Mutex::new(verified),
        })
    }

    pub(crate) fn from_verified_index(
        repo: &Path,
        index: PackCacheIndex,
        verified_shas: &HashSet<[u8; 32]>,
    ) -> Result<Self> {
        let repo_dir = RepoDir::open(repo)?;
        let mut verified = HashMap::with_capacity(verified_shas.len());
        for &sha in verified_shas {
            verified.insert(sha, true);
        }
        Ok(Self {
            repo_dir,
            index,
            verified_packs: Mutex::new(verified),
        })
    }

    pub(crate) fn repo_dir(&self) -> &RepoDir {
        &self.repo_dir
    }

    /// Check whether a single blob is present and verified (either inside a
    /// cryptographically verified cached pack in `packs/` or loose in
    /// `blobs/<hash>`).
    pub(crate) fn contains_blob(&self, hash: &str, length: u64) -> Result<bool> {
        validate_digest(hash)?;
        if !self.index.by_blob.is_empty() {
            let hash_bytes = parse_hash_bytes(hash)?;
            if let Some(candidates) = self.index.by_blob.get(&hash_bytes) {
                for &(pack_sha, entry_len) in candidates {
                    if entry_len == length && self.verify_pack(&pack_sha)? {
                        return Ok(true);
                    }
                }
            }
        }
        self.check_loose(hash, length)
    }

    /// Check a batch of `(hash, length)` blobs in parallel, verifying each
    /// referenced pack stream (outer digest + every entry header and digest)
    /// at most once.
    pub(crate) fn check_blobs(&self, blobs: &[(&str, u64)]) -> Result<Vec<bool>> {
        if blobs.is_empty() {
            return Ok(Vec::new());
        }
        let mut packs_to_verify: HashSet<[u8; 32]> = HashSet::new();
        for &(hash, length) in blobs {
            validate_digest(hash)?;
            if !self.index.by_blob.is_empty() {
                let hash_bytes = parse_hash_bytes(hash)?;
                if let Some(candidates) = self.index.by_blob.get(&hash_bytes) {
                    for &(pack_sha, entry_len) in candidates {
                        if entry_len == length {
                            packs_to_verify.insert(pack_sha);
                        }
                    }
                }
            }
        }
        if !packs_to_verify.is_empty() {
            let pack_list: Vec<[u8; 32]> = packs_to_verify.into_iter().collect();
            parallel::map_on(6, &pack_list, |pack_sha| {
                self.verify_pack(pack_sha)?;
                Ok(())
            })?;
        }
        parallel::map(blobs, |&(hash, length)| self.contains_blob(hash, length))
    }

    /// Stage a batch of `(hash, Node)` payloads into `stage_dir`, using
    /// zero-copy reflinks for loose blobs and pack-grouped streaming extraction
    /// for packed blobs (opening each needed `.cpsp` pack once).
    ///
    /// If a cached pack fails integrity verification during streaming, any
    /// entries already verified and persisted from that pack are retained, and
    /// remaining entries automatically fall back to alternate cached packs or
    /// loose `blobs/<hash>` copies. Local write/filesystem errors abort
    /// immediately.
    pub(crate) fn stage_blobs<T: Send>(
        &self,
        blobs: &[(&str, &Node)],
        stage_dir: &Path,
        persist: impl Fn(NamedTempFile, &str) -> Result<T> + Sync,
    ) -> Result<Vec<T>> {
        self.stage_blobs_into(
            blobs,
            |_| Ok(NamedTempFile::new_in(stage_dir)?),
            NamedTempFile::as_file_mut,
            persist,
        )
    }

    /// Like [`Self::stage_blobs`], writing each payload to the file that
    /// `create` opens for its hash. `file` borrows it from what `create`
    /// returned, and `finish` receives that once the payload is verified. After
    /// an error, files that did not reach `finish` can hold partial payloads.
    pub(crate) fn stage_blobs_into<F, T: Send>(
        &self,
        blobs: &[(&str, &Node)],
        create: impl Fn(&str) -> Result<F> + Sync,
        file: impl Fn(&mut F) -> &mut File + Sync,
        finish: impl Fn(F, &str) -> Result<T> + Sync,
    ) -> Result<Vec<T>> {
        type PackBlobMap<'a> = HashMap<[u8; 32], (&'a str, &'a Node, u64)>;

        enum PackJobOutcome<T> {
            Ok(Vec<T>),
            Corrupt {
                pack_sha: [u8; 32],
                staged: Vec<T>,
                staged_hashes: HashSet<[u8; 32]>,
                err: anyhow::Error,
            },
        }

        let mut pending: Vec<([u8; 32], &str, &Node, u64)> = Vec::with_capacity(blobs.len());
        for &(hash, node) in blobs {
            let Node::File { size, .. } = node else {
                bail!("expected a file payload");
            };
            validate_digest(hash)?;
            pending.push((parse_hash_bytes(hash)?, hash, node, *size));
        }

        let mut results: Vec<T> = Vec::with_capacity(blobs.len());
        let mut bad_packs: HashSet<[u8; 32]> = HashSet::new();
        let mut present_cache: HashMap<[u8; 32], bool> = HashMap::new();
        let mut last_pack_err: Option<anyhow::Error> = None;

        while !pending.is_empty() {
            let mut loose: Vec<(&str, &Node)> = Vec::new();
            let mut by_pack: BTreeMap<[u8; 32], PackBlobMap<'_>> = BTreeMap::new();

            for (hash_bytes, hash, node, size) in std::mem::take(&mut pending) {
                if !self.index.by_blob.is_empty()
                    && let Some(pack_sha) = self.find_present_pack(
                        &hash_bytes,
                        size,
                        &bad_packs,
                        &mut present_cache,
                        &mut last_pack_err,
                    )
                {
                    by_pack
                        .entry(pack_sha)
                        .or_default()
                        .insert(hash_bytes, (hash, node, size));
                    continue;
                }
                loose.push((hash, node));
            }

            if !loose.is_empty() {
                loose.sort_by_key(|(_, node)| {
                    std::cmp::Reverse(match node {
                        Node::File { size, .. } => *size,
                        _ => 0,
                    })
                });
                let loose_results = parallel::map_on(6, &loose, |(hash, node)| {
                    let mut staged = create(hash)?;
                    crate::repo::stage_blob_from(&self.repo_dir, node, file(&mut staged))?;
                    finish(staged, hash)
                });
                match loose_results {
                    Ok(items) => results.extend(items),
                    Err(err) => {
                        return Err(match last_pack_err {
                            Some(pack_err) => pack_err.context(format!("{err:#}")),
                            None => err,
                        });
                    }
                }
            }

            if by_pack.is_empty() {
                break;
            }

            let mut pack_jobs: Vec<([u8; 32], PackBlobMap<'_>)> = by_pack.into_iter().collect();
            pack_jobs.sort_by_key(|(sha, _)| {
                std::cmp::Reverse(self.index.packs.get(sha).map_or(0, |p| p.length))
            });
            let outcomes = parallel::map_on(6, &pack_jobs, |(pack_sha, wanted_map)| {
                let cached_pack = self
                    .index
                    .packs
                    .get(pack_sha)
                    .context("missing pack record in local pack cache index")?;
                let record = cached_pack.to_record();
                let pack_file = match self.open_pack_file(cached_pack) {
                    Ok(file) => file,
                    Err(err) => {
                        return Ok(PackJobOutcome::Corrupt {
                            pack_sha: *pack_sha,
                            staged: Vec::new(),
                            staged_hashes: HashSet::new(),
                            err,
                        });
                    }
                };
                let wanted_set: HashSet<[u8; 32]> = wanted_map.keys().copied().collect();
                let mut staged = Vec::with_capacity(wanted_map.len());
                let mut staged_hashes = HashSet::with_capacity(wanted_map.len());
                match pack::stream_pack_blobs(pack_file, &record, &wanted_set, |blob_sha, bytes| {
                    let &(hash_str, _, expected_size) = wanted_map
                        .get(&blob_sha)
                        .context("unexpected blob callback from pack stream")?;
                    ensure!(
                        bytes.len() as u64 == expected_size,
                        "payload length mismatch for {hash_str}"
                    );
                    let mut target = create(hash_str)?;
                    file(&mut target).write_all(bytes)?;
                    staged.push(finish(target, hash_str)?);
                    staged_hashes.insert(blob_sha);
                    Ok(())
                }) {
                    Ok(()) => Ok(PackJobOutcome::Ok(staged)),
                    Err(PackStreamError::Callback(err)) => Err(err),
                    Err(PackStreamError::Pack(err)) => Ok(PackJobOutcome::Corrupt {
                        pack_sha: *pack_sha,
                        staged,
                        staged_hashes,
                        err,
                    }),
                }
            })?;

            for ((_, wanted_map), outcome) in pack_jobs.into_iter().zip(outcomes) {
                match outcome {
                    PackJobOutcome::Ok(group) => results.extend(group),
                    PackJobOutcome::Corrupt {
                        pack_sha,
                        staged,
                        staged_hashes,
                        err,
                    } => {
                        bad_packs.insert(pack_sha);
                        if let Ok(mut cache) = self.verified_packs.lock() {
                            cache.insert(pack_sha, false);
                        }
                        results.extend(staged);
                        last_pack_err = Some(err);
                        for (blob_sha, (hash, node, size)) in wanted_map {
                            if !staged_hashes.contains(&blob_sha) {
                                pending.push((blob_sha, hash, node, size));
                            }
                        }
                    }
                }
            }
        }
        Ok(results)
    }

    /// Visit a batch of `(hash, size)` payloads in parallel, grouping packed
    /// blobs so each `.cpsp` pack is decompressed at most once, with verified
    /// fallback across candidate packs and loose `blobs/<hash>`. `visit` gets the
    /// error when no copy of a payload is intact, so that it can say what the
    /// payload is for.
    pub(crate) fn visit_blobs<T: Send>(
        &self,
        blobs: &[(&str, u64)],
        visit: impl Fn(&str, Result<BlobContent<'_>>) -> Result<T> + Sync,
    ) -> Result<Vec<(String, T)>> {
        type PackVisitMap<'a> = HashMap<[u8; 32], (&'a str, u64)>;

        enum VisitOutcome<T> {
            Ok(Vec<(String, T)>),
            Corrupt {
                pack_sha: [u8; 32],
                done: Vec<(String, T)>,
                done_hashes: HashSet<[u8; 32]>,
                err: anyhow::Error,
            },
        }

        let mut pending: Vec<([u8; 32], &str, u64)> = Vec::with_capacity(blobs.len());
        for &(hash, size) in blobs {
            validate_digest(hash)?;
            pending.push((parse_hash_bytes(hash)?, hash, size));
        }

        let mut results: Vec<(String, T)> = Vec::with_capacity(blobs.len());
        let mut bad_packs: HashSet<[u8; 32]> = HashSet::new();
        let mut present_cache: HashMap<[u8; 32], bool> = HashMap::new();
        let mut last_pack_err: Option<anyhow::Error> = None;

        while !pending.is_empty() {
            let mut loose: Vec<(&str, u64)> = Vec::new();
            let mut by_pack: BTreeMap<[u8; 32], PackVisitMap<'_>> = BTreeMap::new();

            for (hash_bytes, hash, size) in std::mem::take(&mut pending) {
                if !self.index.by_blob.is_empty()
                    && let Some(pack_sha) = self.find_present_pack(
                        &hash_bytes,
                        size,
                        &bad_packs,
                        &mut present_cache,
                        &mut last_pack_err,
                    )
                {
                    by_pack
                        .entry(pack_sha)
                        .or_default()
                        .insert(hash_bytes, (hash, size));
                    continue;
                }
                loose.push((hash, size));
            }

            if !loose.is_empty() {
                loose.sort_by_key(|&(_, size)| std::cmp::Reverse(size));
                let loose_results = parallel::map_on(6, &loose, |&(hash, size)| {
                    let content = self.open_verified_loose(hash, size).map(BlobContent::File);
                    let value = visit(hash, content)?;
                    Ok((hash.to_owned(), value))
                });
                match loose_results {
                    Ok(items) => results.extend(items),
                    Err(err) => {
                        return Err(match last_pack_err {
                            Some(pack_err) => pack_err.context(format!("{err:#}")),
                            None => err,
                        });
                    }
                }
            }

            if by_pack.is_empty() {
                break;
            }

            let mut pack_jobs: Vec<([u8; 32], PackVisitMap<'_>)> = by_pack.into_iter().collect();
            pack_jobs.sort_by_key(|(sha, _)| {
                std::cmp::Reverse(self.index.packs.get(sha).map_or(0, |p| p.length))
            });
            let outcomes = parallel::map_on(6, &pack_jobs, |(pack_sha, wanted_map)| {
                let cached_pack = self
                    .index
                    .packs
                    .get(pack_sha)
                    .context("missing pack record in local pack cache index")?;
                let record = cached_pack.to_record();
                let file = match self.open_pack_file(cached_pack) {
                    Ok(file) => file,
                    Err(err) => {
                        return Ok(VisitOutcome::Corrupt {
                            pack_sha: *pack_sha,
                            done: Vec::new(),
                            done_hashes: HashSet::new(),
                            err,
                        });
                    }
                };
                let wanted_set: HashSet<[u8; 32]> = wanted_map.keys().copied().collect();
                let mut done = Vec::with_capacity(wanted_map.len());
                let mut done_hashes = HashSet::with_capacity(wanted_map.len());
                match pack::stream_pack_blobs(file, &record, &wanted_set, |blob_sha, bytes| {
                    let &(hash_str, expected_size) = wanted_map
                        .get(&blob_sha)
                        .context("unexpected blob callback from pack stream")?;
                    ensure!(
                        bytes.len() as u64 == expected_size,
                        "payload length mismatch for {hash_str}"
                    );
                    let value = visit(hash_str, Ok(BlobContent::Bytes(bytes)))?;
                    done.push((hash_str.to_owned(), value));
                    done_hashes.insert(blob_sha);
                    Ok(())
                }) {
                    Ok(()) => Ok(VisitOutcome::Ok(done)),
                    Err(PackStreamError::Callback(err)) => Err(err),
                    Err(PackStreamError::Pack(err)) => Ok(VisitOutcome::Corrupt {
                        pack_sha: *pack_sha,
                        done,
                        done_hashes,
                        err,
                    }),
                }
            })?;

            for ((_, wanted_map), outcome) in pack_jobs.into_iter().zip(outcomes) {
                match outcome {
                    VisitOutcome::Ok(group) => results.extend(group),
                    VisitOutcome::Corrupt {
                        pack_sha,
                        done,
                        done_hashes,
                        err,
                    } => {
                        bad_packs.insert(pack_sha);
                        if let Ok(mut cache) = self.verified_packs.lock() {
                            cache.insert(pack_sha, false);
                        }
                        results.extend(done);
                        last_pack_err = Some(err);
                        for (blob_sha, (hash, size)) in wanted_map {
                            if !done_hashes.contains(&blob_sha) {
                                pending.push((blob_sha, hash, size));
                            }
                        }
                    }
                }
            }
        }
        Ok(results)
    }

    /// Copy one verified blob into `destination`, falling back across all
    /// candidate packs and loose `blobs/<hash>` on verification failures while
    /// preserving local destination I/O errors.
    #[cfg(test)]
    pub(crate) fn stage_one(&self, node: &Node, destination: &mut File) -> Result<()> {
        let Node::File { sha256, size, .. } = node else {
            bail!("expected a file payload");
        };
        validate_digest(sha256)?;
        let hash_bytes = parse_hash_bytes(sha256)?;
        let mut last_err: Option<anyhow::Error> = None;

        if let Some(candidates) = self.index.by_blob.get(&hash_bytes) {
            for &(pack_sha, entry_len) in candidates {
                if entry_len != *size {
                    continue;
                }
                let Some(cached_pack) = self.index.packs.get(&pack_sha) else {
                    continue;
                };
                let file = match self.open_pack_file(cached_pack) {
                    Ok(file) => file,
                    Err(err) => {
                        last_err = Some(err);
                        continue;
                    }
                };
                let record = cached_pack.to_record();
                let mut wanted = HashSet::with_capacity(1);
                wanted.insert(hash_bytes);
                let mut wrote = false;
                let res = pack::stream_pack_blobs(file, &record, &wanted, |_, bytes| {
                    ensure!(
                        bytes.len() as u64 == *size,
                        "payload length mismatch for {sha256}"
                    );
                    destination.write_all(bytes)?;
                    wrote = true;
                    Ok(())
                });
                match res {
                    Ok(()) if wrote => return Ok(()),
                    Ok(()) => {
                        destination.set_len(0)?;
                        destination.rewind()?;
                        last_err = Some(anyhow::anyhow!("opening repository payload {sha256}"));
                    }
                    Err(PackStreamError::Callback(err)) => return Err(err),
                    Err(PackStreamError::Pack(err)) => {
                        destination.set_len(0)?;
                        destination.rewind()?;
                        last_err = Some(err);
                    }
                }
            }
        }

        match crate::repo::stage_blob_from(&self.repo_dir, node, destination) {
            Ok(()) => Ok(()),
            Err(err) => Err(match last_err {
                Some(pack_err) => pack_err.context(format!("{err:#}")),
                None => err,
            }),
        }
    }

    /// Open a cryptographically verified readable `File` for one payload blob
    /// (verified loose fd rewound to byte 0, or an anonymous verified tempfile
    /// extracted from a healthy cached pack).
    pub(crate) fn open_blob_file(&self, hash: &str, size: u64) -> Result<File> {
        validate_digest(hash)?;
        if let Ok(file) = self.open_verified_loose(hash, size) {
            return Ok(file);
        }
        let hash_bytes = parse_hash_bytes(hash)?;
        let mut last_err: Option<anyhow::Error> = None;
        if let Some(candidates) = self.index.by_blob.get(&hash_bytes) {
            for &(pack_sha, entry_len) in candidates {
                if entry_len != size {
                    continue;
                }
                let Some(cached_pack) = self.index.packs.get(&pack_sha) else {
                    continue;
                };
                let file = match self.open_pack_file(cached_pack) {
                    Ok(file) => file,
                    Err(err) => {
                        last_err = Some(err);
                        continue;
                    }
                };
                let record = cached_pack.to_record();
                let mut wanted = HashSet::with_capacity(1);
                wanted.insert(hash_bytes);
                let mut temp = tempfile::tempfile()?;
                let mut wrote = false;
                match pack::stream_pack_blobs(file, &record, &wanted, |_, bytes| {
                    ensure!(
                        bytes.len() as u64 == size,
                        "payload length mismatch for {hash}"
                    );
                    temp.write_all(bytes)?;
                    wrote = true;
                    Ok(())
                }) {
                    Ok(()) if wrote => {
                        temp.rewind()?;
                        return Ok(temp);
                    }
                    Ok(()) => {
                        last_err = Some(anyhow::anyhow!("opening repository payload {hash}"));
                    }
                    Err(PackStreamError::Callback(err)) => return Err(err),
                    Err(PackStreamError::Pack(err)) => {
                        last_err = Some(err);
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("opening repository payload {hash}")))
    }

    fn open_verified_loose(&self, hash: &str, size: u64) -> Result<File> {
        let mut file = self
            .repo_dir
            .file(&format!("blobs/{hash}"))
            .with_context(|| format!("opening repository payload {hash}"))?;
        ensure!(
            file.metadata()?.len() == size,
            "payload length mismatch for {hash}"
        );
        let actual = digest_reader((&file).take(size.saturating_add(1)))?;
        ensure!(actual == hash, "payload digest mismatch for {hash}");
        file.rewind()?;
        Ok(file)
    }

    fn check_loose(&self, hash: &str, length: u64) -> Result<bool> {
        let Some(file) = self.repo_dir.optional_file(&format!("blobs/{hash}"))? else {
            return Ok(false);
        };
        if file.metadata()?.len() != length {
            return Ok(false);
        }
        Ok(digest_reader(file.take(length.saturating_add(1)))? == hash)
    }

    fn open_pack_file(&self, pack: &CachedPack) -> Result<File> {
        let name = pack.file_name();
        let file = self
            .repo_dir
            .file(&format!("{PACKS_DIR}/{name}"))
            .with_context(|| format!("opening cached payload pack {name}"))?;
        let len = file
            .metadata()
            .with_context(|| format!("inspecting cached payload pack {name}"))?
            .len();
        ensure!(
            len == pack.length,
            "cached payload pack {name} length mismatch"
        );
        Ok(file)
    }

    fn find_present_pack(
        &self,
        blob_sha: &[u8; 32],
        length: u64,
        bad_packs: &HashSet<[u8; 32]>,
        present_cache: &mut HashMap<[u8; 32], bool>,
        last_pack_err: &mut Option<anyhow::Error>,
    ) -> Option<[u8; 32]> {
        let candidates = self.index.by_blob.get(blob_sha)?;
        for &(pack_sha, entry_len) in candidates {
            if entry_len != length || bad_packs.contains(&pack_sha) {
                continue;
            }
            if let Ok(cache) = self.verified_packs.lock()
                && cache.get(&pack_sha) == Some(&false)
            {
                continue;
            }
            let present = match present_cache.get(&pack_sha) {
                Some(&ok) => ok,
                None => {
                    let ok = match self.index.packs.get(&pack_sha) {
                        Some(pack) => match self.open_pack_file(pack) {
                            Ok(_) => true,
                            Err(err) => {
                                *last_pack_err = Some(err);
                                false
                            }
                        },
                        None => false,
                    };
                    present_cache.insert(pack_sha, ok);
                    ok
                }
            };
            if present {
                return Some(pack_sha);
            }
        }
        None
    }

    fn verify_pack(&self, pack_sha: &[u8; 32]) -> Result<bool> {
        if let Ok(cache) = self.verified_packs.lock()
            && let Some(&ok) = cache.get(pack_sha)
        {
            return Ok(ok);
        }
        let ok = match self.index.packs.get(pack_sha) {
            Some(pack) => match self.open_pack_file(pack) {
                Ok(file) => pack::verify_pack_file(file, &pack.to_record()).is_ok(),
                Err(_) => false,
            },
            None => false,
        };
        if let Ok(mut cache) = self.verified_packs.lock() {
            cache.insert(*pack_sha, ok);
        }
        Ok(ok)
    }
}

pub(crate) struct ScannedPacks {
    pub index: PackCacheIndex,
    /// Valid indexed pack filenames present on disk with their expected length.
    pub indexed_on_disk: HashSet<String>,
    /// Pack SHAs already verified end-to-end during this scan.
    pub verified_shas: HashSet<[u8; 32]>,
    /// Corrupt `.cpsp` files and leftover `.tmp*` files to remove during prune.
    pub orphans: Vec<(String, u64)>,
    /// True if `packs/index` was damaged, had stale entries removed, or
    /// recovered intact `.cpsp` files from disk and should be rewritten.
    pub index_needs_save: bool,
}

/// Inspect cached payload packs for cache pruning without following symlinks.
///
/// Every `.cpsp` file on disk is verified against its record (or inspected from
/// its stream if unindexed or damaged) so intact packs left behind by an
/// interrupted fetch or damaged index are recovered and protected, while
/// corrupt packs are cleaned up and removed from `packs/index`.
pub(crate) fn scan_cached_packs(repo: &Path) -> Result<ScannedPacks> {
    let repo_dir = RepoDir::open(repo)?;
    let loaded = PackCacheIndex::load_from_checked(&repo_dir)?;
    let existing = (!loaded.damaged && !loaded.missing).then_some(&loaded.index);
    let empty = HashSet::new();
    let reconciled = reconcile_packs_on_disk(repo, existing, true, &empty, true)?;
    let index_needs_save =
        loaded.damaged || reconciled.recovered_any || !reconciled.stale_pack_shas.is_empty();
    Ok(ScannedPacks {
        index: reconciled.index,
        indexed_on_disk: reconciled.indexed_on_disk,
        verified_shas: reconciled.verified_shas,
        orphans: reconciled.orphans,
        index_needs_save,
    })
}

/// Remove unreferenced pack files from `repo/packs/`, updating `packs/index`
/// durably BEFORE unlinking any pack file so a crash mid-prune never leaves the
/// index pointing at a deleted file.
pub(crate) fn prune_pack_files(
    repo: &Path,
    mut index: PackCacheIndex,
    dead_pack_shas: &HashSet<[u8; 32]>,
    dead_file_names: &[String],
    index_needs_save: bool,
) -> Result<()> {
    if dead_pack_shas.is_empty() && dead_file_names.is_empty() && !index_needs_save {
        return Ok(());
    }
    let packs_root = match Root::open(repo)?.subdir(PACKS_DIR) {
        Ok(packs_root) => packs_root,
        Err(err) if is_not_found(&err) => return Ok(()),
        Err(err) => return Err(err.context("opening packs directory for pruning")),
    };
    index.retain_packs(|sha, _| !dead_pack_shas.contains(sha));
    index.save_to(repo, true)?;
    for name in dead_file_names {
        match unlinkat(packs_root.as_file(), name.as_str(), AtFlags::empty()) {
            Ok(()) | Err(rustix::io::Errno::NOENT) => {}
            Err(err) => {
                return Err(
                    anyhow::Error::new(err).context(format!("removing cached payload pack {name}"))
                );
            }
        }
    }
    packs_root.as_file().sync_all()?;
    Ok(())
}

struct SliceReader<'a>(&'a [u8]);

impl<'a> SliceReader<'a> {
    fn bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.0.len() < n {
            bail!("truncated local pack cache index");
        }
        let (head, tail) = self.0.split_at(n);
        self.0 = tail;
        Ok(head)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn make_pack(
        dir: &Path,
        name: &str,
        items: &[(&str, &[u8])],
    ) -> Result<(PackRecord, std::path::PathBuf)> {
        let pub_repo = dir.join(format!("pub-{name}"));
        fs::create_dir_all(pub_repo.join("blobs"))?;
        let mut entries = Vec::new();
        for &(hash, data) in items {
            fs::write(pub_repo.join("blobs").join(hash), data)?;
            entries.push(PackEntry {
                kind: ObjectKind::Blobs,
                sha256: parse_hash_bytes(hash)?,
                length: data.len() as u64,
            });
        }
        let pub_dir = RepoDir::open(&pub_repo)?;
        let stage = dir.join(format!("stage-{name}"));
        fs::create_dir_all(&stage)?;
        pack::write_pack(&pub_dir, entries, &stage, pack::PACK_PAYLOAD_ZSTD_LEVEL)
    }

    fn file_node(hash: &str, data: &[u8]) -> Node {
        Node::File {
            sha256: hash.to_owned(),
            size: data.len() as u64,
            mode: 0o644,
            owner: "root".into(),
            group: "root".into(),
            capabilities: None,
        }
    }

    #[test]
    fn pack_cache_round_trip_stage_and_prune() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let data_a = b"alpha payload content\n".repeat(32);
        let data_b = b"beta payload content\n".repeat(48);
        let hash_a = crate::model::digest(&data_a);
        let hash_b = crate::model::digest(&data_b);
        let (record, pack_path) =
            make_pack(dir.path(), "one", &[(&hash_a, &data_a), (&hash_b, &data_b)])?;

        let cache = dir.path().join("cache");
        fs::create_dir_all(cache.join("blobs"))?;
        let packs_root = ensure_packs_dir(&cache)?;
        let dest = Root::fd_path(packs_root.as_file()).join(pack_file_name(&record.sha256));
        fs::copy(&pack_path, &dest)?;
        record_packs(&cache, std::slice::from_ref(&record))?;

        let store = PayloadStore::open(&cache)?;
        assert!(store.contains_blob(&hash_a, data_a.len() as u64)?);
        assert!(store.contains_blob(&hash_b, data_b.len() as u64)?);
        assert!(!store.contains_blob(&hash_a, data_a.len() as u64 + 1)?);
        assert_eq!(
            store.check_blobs(&[
                (hash_a.as_str(), data_a.len() as u64),
                (hash_b.as_str(), data_b.len() as u64),
            ])?,
            vec![true, true]
        );

        let out_stage = dir.path().join("out-stage");
        fs::create_dir(&out_stage)?;
        let node_a = file_node(&hash_a, &data_a);
        let node_b = file_node(&hash_b, &data_b);
        let staged = store.stage_blobs(
            &[(hash_a.as_str(), &node_a), (hash_b.as_str(), &node_b)],
            &out_stage,
            |temp, hash| {
                temp.persist(out_stage.join(hash))?;
                Ok(hash.to_owned())
            },
        )?;
        assert_eq!(staged.len(), 2);
        assert_eq!(fs::read(out_stage.join(&hash_a))?, data_a);
        assert_eq!(fs::read(out_stage.join(&hash_b))?, data_b);

        let mut opened = store.open_blob_file(&hash_a, data_a.len() as u64)?;
        let mut read_back = Vec::new();
        opened.read_to_end(&mut read_back)?;
        assert_eq!(read_back, data_a);

        // Corruption of the cached pack file is detected immediately.
        let mut bad = fs::read(&dest)?;
        let mid = bad.len() / 2;
        bad[mid] ^= 0xff;
        fs::write(&dest, &bad)?;
        let store_after = PayloadStore::open(&cache)?;
        assert!(!store_after.contains_blob(&hash_a, data_a.len() as u64)?);

        // Pruning removes the dead pack and updates packs/index.
        let scanned = scan_cached_packs(&cache)?;
        assert_eq!(scanned.orphans.len(), 1);
        prune_pack_files(
            &cache,
            scanned.index,
            &HashSet::new(),
            &[pack_file_name(&record.sha256)],
            scanned.index_needs_save,
        )?;
        assert!(!dest.exists());
        let remaining = scan_cached_packs(&cache)?;
        assert!(remaining.index.packs.is_empty());
        assert!(remaining.orphans.is_empty());
        Ok(())
    }

    #[test]
    fn corrupt_pack_and_corrupt_loose_fall_back_to_healthy_copies() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let data_a = b"shared alpha content\n".repeat(40);
        let data_b = b"only in pack one\n".repeat(40);
        let data_c = b"only in pack two\n".repeat(40);
        let hash_a = crate::model::digest(&data_a);
        let hash_b = crate::model::digest(&data_b);
        let hash_c = crate::model::digest(&data_c);

        let (rec1, path1) = make_pack(dir.path(), "p1", &[(&hash_a, &data_a), (&hash_b, &data_b)])?;
        let (rec2, path2) = make_pack(dir.path(), "p2", &[(&hash_a, &data_a), (&hash_c, &data_c)])?;

        let cache = dir.path().join("cache");
        fs::create_dir_all(cache.join("blobs"))?;
        let packs_root = ensure_packs_dir(&cache)?;
        let p1_dest = Root::fd_path(packs_root.as_file()).join(pack_file_name(&rec1.sha256));
        let p2_dest = Root::fd_path(packs_root.as_file()).join(pack_file_name(&rec2.sha256));
        fs::copy(&path1, &p1_dest)?;
        fs::copy(&path2, &p2_dest)?;
        record_packs(&cache, &[rec1.clone(), rec2.clone()])?;

        // Corrupt pack 1 in-place (same length), and provide a healthy loose copy of B.
        let mut bad_p1 = fs::read(&p1_dest)?;
        let mid = bad_p1.len() / 2;
        bad_p1[mid] ^= 0xff;
        fs::write(&p1_dest, &bad_p1)?;
        fs::write(cache.join("blobs").join(&hash_b), &data_b)?;

        // Also write a same-length corrupt loose copy of C (healthy only in pack 2).
        let mut bad_c = data_c.clone();
        bad_c[0] ^= 0xff;
        fs::write(cache.join("blobs").join(&hash_c), &bad_c)?;

        let store = PayloadStore::open(&cache)?;
        assert_eq!(
            store.check_blobs(&[
                (hash_a.as_str(), data_a.len() as u64),
                (hash_b.as_str(), data_b.len() as u64),
                (hash_c.as_str(), data_c.len() as u64),
            ])?,
            vec![true, true, true]
        );

        // Open a FRESH store (empty verified_packs) so stage_blobs genuinely hits
        // corrupt pack 1 mid-stream and exercises its fallback retry loop.
        let fresh_store = PayloadStore::open(&cache)?;
        let stage = dir.path().join("stage-out");
        fs::create_dir(&stage)?;
        let node_a = file_node(&hash_a, &data_a);
        let node_b = file_node(&hash_b, &data_b);
        let node_c = file_node(&hash_c, &data_c);
        let staged = fresh_store.stage_blobs(
            &[
                (hash_a.as_str(), &node_a),
                (hash_b.as_str(), &node_b),
                (hash_c.as_str(), &node_c),
            ],
            &stage,
            |temp, hash| {
                temp.persist_noclobber(stage.join(hash))?;
                Ok(hash.to_owned())
            },
        )?;
        assert_eq!(staged.len(), 3);
        assert_eq!(fs::read(stage.join(&hash_a))?, data_a);
        assert_eq!(fs::read(stage.join(&hash_b))?, data_b);
        assert_eq!(fs::read(stage.join(&hash_c))?, data_c);

        // Partial-persistence fallback: build a pack whose first entry is valid
        // and whose second entry fails its digest, so entry 1 is persisted via
        // persist_noclobber before entry 2 triggers fallback to loose B.
        let mut raw_stream = Vec::new();
        raw_stream.extend_from_slice(b"CPSP0001");
        raw_stream.push(ObjectKind::Blobs as u8);
        raw_stream.extend_from_slice(&parse_hash_bytes(&hash_a)?);
        raw_stream.extend_from_slice(&(data_a.len() as u64).to_le_bytes());
        raw_stream.extend_from_slice(&data_a);
        raw_stream.push(ObjectKind::Blobs as u8);
        raw_stream.extend_from_slice(&parse_hash_bytes(&hash_b)?);
        raw_stream.extend_from_slice(&(data_b.len() as u64).to_le_bytes());
        let mut corrupt_b = data_b.clone();
        corrupt_b[0] ^= 0xff;
        raw_stream.extend_from_slice(&corrupt_b);
        let partial_compressed = compress_bytes(&raw_stream, 1)?;
        let partial_sha = parse_hash_bytes(&crate::model::digest(&partial_compressed))?;
        let partial_rec = PackRecord {
            sha256: partial_sha,
            length: partial_compressed.len() as u64,
            uncompressed_length: raw_stream.len() as u64,
            entries: vec![
                PackEntry {
                    kind: ObjectKind::Blobs,
                    sha256: parse_hash_bytes(&hash_a)?,
                    length: data_a.len() as u64,
                },
                PackEntry {
                    kind: ObjectKind::Blobs,
                    sha256: parse_hash_bytes(&hash_b)?,
                    length: data_b.len() as u64,
                },
            ],
        };
        let partial_cache = dir.path().join("partial-cache");
        fs::create_dir_all(partial_cache.join("blobs"))?;
        let partial_root = ensure_packs_dir(&partial_cache)?;
        fs::write(
            Root::fd_path(partial_root.as_file()).join(pack_file_name(&partial_sha)),
            &partial_compressed,
        )?;
        fs::write(partial_cache.join("blobs").join(&hash_b), &data_b)?;
        record_packs(&partial_cache, &[partial_rec])?;
        let partial_stage = dir.path().join("partial-stage");
        fs::create_dir(&partial_stage)?;
        let partial_store = PayloadStore::open(&partial_cache)?;
        let partial_staged = partial_store.stage_blobs(
            &[(hash_a.as_str(), &node_a), (hash_b.as_str(), &node_b)],
            &partial_stage,
            |temp, hash| {
                temp.persist_noclobber(partial_stage.join(hash))?;
                Ok(hash.to_owned())
            },
        )?;
        assert_eq!(partial_staged.len(), 2);
        assert_eq!(fs::read(partial_stage.join(&hash_a))?, data_a);
        assert_eq!(fs::read(partial_stage.join(&hash_b))?, data_b);

        // Single-file stage_one and open_blob_file also fall back cleanly in both directions.
        for (node, hash, expected) in [
            (&node_a, &hash_a, &data_a),
            (&node_b, &hash_b, &data_b),
            (&node_c, &hash_c, &data_c),
        ] {
            let mut dst = tempfile::tempfile()?;
            fresh_store.stage_one(node, &mut dst)?;
            dst.rewind()?;
            let mut got = Vec::new();
            dst.read_to_end(&mut got)?;
            assert_eq!(&got, expected);

            let mut opened = fresh_store.open_blob_file(hash, expected.len() as u64)?;
            let mut got_open = Vec::new();
            opened.read_to_end(&mut got_open)?;
            assert_eq!(&got_open, expected);
        }
        Ok(())
    }

    #[test]
    fn interrupted_incremental_fetch_and_unreadable_pack_prune_abort() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let data_a = b"pack-one-alpha\n".repeat(30);
        let data_b = b"pack-one-beta\n".repeat(30);
        let data_c = b"pack-two-gamma\n".repeat(30);
        let data_d = b"pack-two-delta\n".repeat(30);
        let hash_a = crate::model::digest(&data_a);
        let hash_b = crate::model::digest(&data_b);
        let hash_c = crate::model::digest(&data_c);
        let hash_d = crate::model::digest(&data_d);

        let (rec1, path1) = make_pack(dir.path(), "i1", &[(&hash_a, &data_a), (&hash_b, &data_b)])?;
        let (rec2, path2) = make_pack(dir.path(), "i2", &[(&hash_c, &data_c), (&hash_d, &data_d)])?;

        let cache = dir.path().join("cache");
        fs::create_dir_all(cache.join("blobs"))?;
        let packs_root = ensure_packs_dir(&cache)?;
        let p1_dest = Root::fd_path(packs_root.as_file()).join(pack_file_name(&rec1.sha256));
        let p2_dest = Root::fd_path(packs_root.as_file()).join(pack_file_name(&rec2.sha256));
        fs::copy(&path1, &p1_dest)?;
        record_packs(&cache, &[rec1])?;

        // Simulate a killed incremental fetch: valid packs/index for pack 1, plus
        // intact pack 2 persisted on disk without being indexed.
        fs::copy(&path2, &p2_dest)?;
        let store = PayloadStore::open(&cache)?;
        assert!(store.contains_blob(&hash_a, data_a.len() as u64)?);
        assert!(store.contains_blob(&hash_c, data_c.len() as u64)?);
        assert!(store.contains_blob(&hash_d, data_d.len() as u64)?);

        // An unreadable pack (EACCES) must abort pruning rather than classifying
        // it as a corrupt orphan to delete, while reads/staging still fall back
        // to a healthy loose copy (skip when running as root).
        if rustix::process::geteuid().as_raw() != 0 {
            use std::os::unix::fs::PermissionsExt;
            fs::write(cache.join("blobs").join(&hash_a), &data_a)?;
            fs::set_permissions(&p1_dest, fs::Permissions::from_mode(0o000))?;
            let prune_res = scan_cached_packs(&cache);
            let fallback_store = PayloadStore::open(&cache)?;
            let check_ok = fallback_store.check_blobs(&[(hash_a.as_str(), data_a.len() as u64)]);
            let stage_dir = dir.path().join("eacces-stage");
            fs::create_dir(&stage_dir)?;
            let node_a = file_node(&hash_a, &data_a);
            let stage_ok = fallback_store.stage_blobs(
                &[(hash_a.as_str(), &node_a)],
                &stage_dir,
                |temp, hash| {
                    temp.persist_noclobber(stage_dir.join(hash))?;
                    Ok(hash.to_owned())
                },
            );
            fs::set_permissions(&p1_dest, fs::Permissions::from_mode(0o600))?;
            assert!(
                prune_res.is_err(),
                "prune scan must abort on unreadable pack"
            );
            assert_eq!(check_ok?, vec![true]);
            assert_eq!(stage_ok?.len(), 1);
            assert_eq!(fs::read(stage_dir.join(&hash_a))?, data_a);

            // An unreadable packs/index (EACCES) also aborts prune while read-only
            // PayloadStore::open falls back to reconciling intact packs on disk.
            let index_path = cache.join("packs/index");
            fs::set_permissions(&index_path, fs::Permissions::from_mode(0o000))?;
            let index_prune_res = scan_cached_packs(&cache);
            let index_store_res = PayloadStore::open(&cache)
                .and_then(|s| s.contains_blob(&hash_c, data_c.len() as u64));
            fs::set_permissions(&index_path, fs::Permissions::from_mode(0o600))?;
            assert!(
                index_prune_res.is_err(),
                "prune scan must abort on unreadable packs/index"
            );
            assert!(index_store_res?);
        }
        Ok(())
    }

    #[test]
    fn damaged_index_and_tampered_entries_recover_and_reject() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let data_a = b"equal-length-payload-aaaa\n".repeat(20);
        let data_b = b"equal-length-payload-bbbb\n".repeat(20);
        assert_eq!(data_a.len(), data_b.len());
        let hash_a = crate::model::digest(&data_a);
        let hash_b = crate::model::digest(&data_b);
        let (rec, pack_path) = make_pack(
            dir.path(),
            "swap",
            &[(&hash_a, &data_a), (&hash_b, &data_b)],
        )?;

        let cache = dir.path().join("cache");
        fs::create_dir_all(cache.join("blobs"))?;
        let packs_root = ensure_packs_dir(&cache)?;
        let dest = Root::fd_path(packs_root.as_file()).join(pack_file_name(&rec.sha256));
        fs::copy(&pack_path, &dest)?;

        // Tamper with packs/index by swapping the two equal-length entry hashes.
        let mut tampered = PackCacheIndex::default();
        let mut bad_pack = CachedPack::from_record(&rec)?;
        bad_pack.entries.swap(0, 1);
        tampered.insert(bad_pack);
        tampered.save_to(&cache, false)?;
        let store = PayloadStore::open(&cache)?;
        assert!(!store.contains_blob(&hash_a, data_a.len() as u64)?);

        // Overwrite packs/index with garbage; scanner and store self-heal from the .cpsp file.
        fs::write(cache.join("packs/index"), b"not-a-valid-index")?;
        let scanned = scan_cached_packs(&cache)?;
        assert!(scanned.index_needs_save);
        assert!(scanned.orphans.is_empty());
        assert!(scanned.index.packs.contains_key(&rec.sha256));
        let healed_store = PayloadStore::open(&cache)?;
        assert!(healed_store.contains_blob(&hash_a, data_a.len() as u64)?);
        assert!(healed_store.contains_blob(&hash_b, data_b.len() as u64)?);
        Ok(())
    }
}
