//! Pack-backed local payload cache (`repo/packs/`).
//!
//! Instead of exploding downloaded payload packs into tens of thousands of
//! loose `blobs/<sha256>` files on disk, mirror caches persist verified
//! content-addressed payload packs intact under `packs/<pack_sha256>.cpsp`
//! alongside a compact Zstandard-compressed binary index (`packs/index`).
//! Large standalone blobs (`> 512 KiB`), deltas, and publisher repos continue
//! storing loose files under `blobs/<sha256>`, and [`PayloadStore`] serves both
//! transparently.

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
    self, INDEX_LIMIT, ObjectKind, PACK_MAX_COMPRESSED, PACK_MAX_ENTRIES, PACK_MAX_PAYLOAD,
    PACK_MAX_UNCOMPRESSED, PackEntry, PackRecord, parse_hash_bytes,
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
const PACK_CACHE_DECOMPRESSED_LIMIT: u64 = 256 * 1024 * 1024;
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
        for entry in &record.entries {
            ensure!(
                entry.kind == ObjectKind::Blobs,
                "only payload-only packs can be stored in the local pack cache"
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

    pub(crate) fn retain_packs(&mut self, keep: impl Fn(&[u8; 32], &CachedPack) -> bool) {
        self.packs.retain(|sha, pack| keep(sha, pack));
        self.rebuild_lookup();
    }

    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        let est = 12
            + self
                .packs
                .values()
                .map(|p| 52 + p.entries.len() * 40)
                .sum::<usize>();
        let mut buf = Vec::with_capacity(est);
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
            compressed.len() as u64 <= INDEX_LIMIT,
            "local pack cache index exceeds {INDEX_LIMIT} bytes"
        );
        Ok(compressed)
    }

    pub(crate) fn decode(compressed: &[u8]) -> Result<Self> {
        ensure!(
            compressed.len() as u64 <= INDEX_LIMIT,
            "local pack cache index exceeds {INDEX_LIMIT} bytes"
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
            let mut expected_uncompressed = 8u64;
            for _ in 0..entry_count {
                let blob_sha = cursor.hash()?;
                let blob_len = cursor.u64()?;
                ensure!(
                    blob_len <= PACK_MAX_PAYLOAD,
                    "invalid pack cache blob length {blob_len}"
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

    /// Load `repo/packs/index` safely via `RepoDir` (`O_NOFOLLOW`), returning an
    /// empty index if the directory or index file does not exist or is damaged.
    pub(crate) fn load_from(repo_dir: &RepoDir) -> Result<Self> {
        let Some(file) = repo_dir.optional_file(&format!("{PACKS_DIR}/{PACK_CACHE_INDEX}"))? else {
            return Ok(Self::default());
        };
        if file.metadata()?.len() > INDEX_LIMIT {
            return Ok(Self::default());
        }
        let bytes = read_limited(file, INDEX_LIMIT)?;
        Ok(Self::decode(&bytes).unwrap_or_default())
    }

    /// Atomically write `repo/packs/index` (`0o600`) through a pinned `Root`
    /// descriptor so symlinks cannot redirect the write.
    pub(crate) fn save_to(&self, repo: &Path, sync_dir: bool) -> Result<()> {
        let packs_root = ensure_packs_dir(repo)?;
        let dir_path = Root::fd_path(packs_root.as_file());
        let encoded = self.encode()?;
        let mut temp = NamedTempFile::new_in(&dir_path)?;
        temp.write_all(&encoded)?;
        if sync_dir {
            temp.as_file().sync_all()?;
        }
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

/// Merge newly persisted payload packs into `repo/packs/index` atomically.
pub(crate) fn record_packs(repo: &Path, new_packs: &[PackRecord]) -> Result<()> {
    if new_packs.is_empty() {
        return Ok(());
    }
    let repo_dir = RepoDir::open(repo)?;
    let mut index = PackCacheIndex::load_from(&repo_dir)?;
    for record in new_packs {
        index.insert(CachedPack::from_record(record)?);
    }
    index.save_to(repo, false)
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
        let index = PackCacheIndex::load_from(&repo_dir)?;
        Ok(Self {
            repo_dir,
            index,
            verified_packs: Mutex::new(HashMap::new()),
        })
    }

    pub(crate) fn repo_dir(&self) -> &RepoDir {
        &self.repo_dir
    }

    /// Check whether a single blob is present and verified (either inside an
    /// intact cached pack in `packs/` or loose in `blobs/<hash>`).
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
    /// referenced pack file at most once.
    pub(crate) fn check_blobs(&self, blobs: &[(&str, u64)]) -> Result<Vec<bool>> {
        if blobs.is_empty() {
            return Ok(Vec::new());
        }
        // Pre-verify all distinct candidate packs in parallel once so the
        // per-blob pass is pure O(1) lookup for packed blobs.
        let mut packs_to_verify: HashSet<[u8; 32]> = HashSet::new();
        for &(hash, length) in blobs {
            validate_digest(hash)?;
            let hash_bytes = parse_hash_bytes(hash)?;
            if let Some(candidates) = self.index.by_blob.get(&hash_bytes) {
                for &(pack_sha, entry_len) in candidates {
                    if entry_len == length {
                        packs_to_verify.insert(pack_sha);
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
    /// for packed blobs (opening each needed `.cpsp` pack at most once).
    pub(crate) fn stage_blobs<T: Send>(
        &self,
        blobs: &[(&str, &Node)],
        stage_dir: &Path,
        persist: impl Fn(NamedTempFile, &str) -> Result<T> + Sync,
    ) -> Result<Vec<T>> {
        type PackBlobMap<'a> = HashMap<[u8; 32], (&'a str, u64)>;
        let mut loose: Vec<(&str, &Node)> = Vec::new();
        let mut by_pack: BTreeMap<[u8; 32], PackBlobMap<'_>> = BTreeMap::new();
        // Check only pack presence + expected file length here; stream_pack_blobs
        // verifies the outer SHA-256 and every entry digest in one parallel pass.
        let mut present_cache: HashMap<[u8; 32], bool> = HashMap::new();

        for &(hash, node) in blobs {
            let Node::File { size, .. } = node else {
                bail!("expected a file payload");
            };
            validate_digest(hash)?;
            if !self.index.by_blob.is_empty() {
                let hash_bytes = parse_hash_bytes(hash)?;
                if let Some(pack_sha) =
                    self.find_present_pack(&hash_bytes, *size, &mut present_cache)?
                {
                    by_pack
                        .entry(pack_sha)
                        .or_default()
                        .insert(hash_bytes, (hash, *size));
                    continue;
                }
            }
            loose.push((hash, node));
        }

        // Largest loose files first to keep parallel workers balanced.
        loose.sort_by_key(|(_, node)| {
            std::cmp::Reverse(match node {
                Node::File { size, .. } => *size,
                _ => 0,
            })
        });
        let mut results = parallel::map_on(6, &loose, |(hash, node)| {
            let mut file = NamedTempFile::new_in(stage_dir)?;
            crate::repo::stage_blob_from(&self.repo_dir, node, file.as_file_mut())?;
            persist(file, hash)
        })?;

        if !by_pack.is_empty() {
            let mut pack_jobs: Vec<([u8; 32], PackBlobMap<'_>)> = by_pack.into_iter().collect();
            pack_jobs.sort_by_key(|(sha, _)| {
                std::cmp::Reverse(self.index.packs.get(sha).map_or(0, |p| p.length))
            });
            let pack_results = parallel::map_on(6, &pack_jobs, |(pack_sha, wanted_map)| {
                let cached_pack = self
                    .index
                    .packs
                    .get(pack_sha)
                    .context("missing pack record in local pack cache index")?;
                let record = cached_pack.to_record();
                let file = self
                    .repo_dir
                    .file(&format!("{PACKS_DIR}/{}", cached_pack.file_name()))
                    .with_context(|| {
                        format!("opening cached payload pack {}", cached_pack.file_name())
                    })?;
                let wanted_set: HashSet<[u8; 32]> = wanted_map.keys().copied().collect();
                let mut staged = Vec::with_capacity(wanted_map.len());
                pack::stream_pack_blobs(file, &record, &wanted_set, |blob_sha, bytes| {
                    let &(hash_str, expected_size) = wanted_map
                        .get(&blob_sha)
                        .context("unexpected blob callback from pack stream")?;
                    ensure!(
                        bytes.len() as u64 == expected_size,
                        "payload length mismatch for {hash_str}"
                    );
                    let mut temp = NamedTempFile::new_in(stage_dir)?;
                    temp.write_all(bytes)?;
                    staged.push(persist(temp, hash_str)?);
                    Ok(())
                })?;
                Ok(staged)
            })?;
            for group in pack_results {
                results.extend(group);
            }
        }
        Ok(results)
    }

    /// Copy one verified blob into `destination`, checking loose `blobs/<hash>`
    /// first and falling back to `packs/`.
    pub(crate) fn stage_one(&self, node: &Node, destination: &mut File) -> Result<()> {
        let Node::File { sha256, size, .. } = node else {
            bail!("expected a file payload");
        };
        validate_digest(sha256)?;
        if self.repo_dir.exists(&format!("blobs/{sha256}")) {
            return crate::repo::stage_blob_from(&self.repo_dir, node, destination);
        }
        let hash_bytes = parse_hash_bytes(sha256)?;
        let Some(pack_sha) = self.find_live_pack(&hash_bytes, *size)? else {
            return crate::repo::stage_blob_from(&self.repo_dir, node, destination);
        };
        let cached_pack = self
            .index
            .packs
            .get(&pack_sha)
            .context("missing pack record in local pack cache index")?;
        let record = cached_pack.to_record();
        let file = self
            .repo_dir
            .file(&format!("{PACKS_DIR}/{}", cached_pack.file_name()))
            .with_context(|| format!("opening cached payload pack {}", cached_pack.file_name()))?;
        let mut wanted = HashSet::with_capacity(1);
        wanted.insert(hash_bytes);
        let mut wrote = false;
        pack::stream_pack_blobs(file, &record, &wanted, |_, bytes| {
            ensure!(
                bytes.len() as u64 == *size,
                "payload length mismatch for {sha256}"
            );
            destination.write_all(bytes)?;
            wrote = true;
            Ok(())
        })?;
        ensure!(wrote, "opening repository payload {sha256}");
        Ok(())
    }

    /// Open a readable `File` for one payload blob (direct fd for loose blobs,
    /// or an anonymous verified tempfile extracted from its cached pack).
    pub(crate) fn open_blob_file(&self, hash: &str, size: u64) -> Result<File> {
        validate_digest(hash)?;
        if let Some(file) = self.repo_dir.optional_file(&format!("blobs/{hash}"))? {
            ensure!(
                file.metadata()?.len() == size,
                "payload length mismatch for {hash}"
            );
            return Ok(file);
        }
        let hash_bytes = parse_hash_bytes(hash)?;
        let pack_sha = self
            .find_live_pack(&hash_bytes, size)?
            .with_context(|| format!("opening repository payload {hash}"))?;
        let cached_pack = self
            .index
            .packs
            .get(&pack_sha)
            .context("missing pack record in local pack cache index")?;
        let record = cached_pack.to_record();
        let file = self
            .repo_dir
            .file(&format!("{PACKS_DIR}/{}", cached_pack.file_name()))
            .with_context(|| format!("opening cached payload pack {}", cached_pack.file_name()))?;
        let mut wanted = HashSet::with_capacity(1);
        wanted.insert(hash_bytes);
        let mut temp = tempfile::tempfile()?;
        let mut wrote = false;
        pack::stream_pack_blobs(file, &record, &wanted, |_, bytes| {
            ensure!(
                bytes.len() as u64 == size,
                "payload length mismatch for {hash}"
            );
            temp.write_all(bytes)?;
            wrote = true;
            Ok(())
        })?;
        ensure!(wrote, "opening repository payload {hash}");
        temp.rewind()?;
        Ok(temp)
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

    fn find_present_pack(
        &self,
        blob_sha: &[u8; 32],
        length: u64,
        present_cache: &mut HashMap<[u8; 32], bool>,
    ) -> Result<Option<[u8; 32]>> {
        let Some(candidates) = self.index.by_blob.get(blob_sha) else {
            return Ok(None);
        };
        for &(pack_sha, entry_len) in candidates {
            if entry_len != length {
                continue;
            }
            let present = match present_cache.get(&pack_sha) {
                Some(&ok) => ok,
                None => {
                    let ok = match self.index.packs.get(&pack_sha) {
                        Some(pack) => match self
                            .repo_dir
                            .optional_file(&format!("{PACKS_DIR}/{}", pack.file_name()))?
                        {
                            Some(file) => file.metadata()?.len() == pack.length,
                            None => false,
                        },
                        None => false,
                    };
                    present_cache.insert(pack_sha, ok);
                    ok
                }
            };
            if present {
                return Ok(Some(pack_sha));
            }
        }
        Ok(None)
    }

    fn find_live_pack(&self, blob_sha: &[u8; 32], length: u64) -> Result<Option<[u8; 32]>> {
        let Some(candidates) = self.index.by_blob.get(blob_sha) else {
            return Ok(None);
        };
        for &(pack_sha, entry_len) in candidates {
            if entry_len == length && self.verify_pack(&pack_sha)? {
                return Ok(Some(pack_sha));
            }
        }
        Ok(None)
    }

    fn verify_pack(&self, pack_sha: &[u8; 32]) -> Result<bool> {
        if let Ok(cache) = self.verified_packs.lock()
            && let Some(&ok) = cache.get(pack_sha)
        {
            return Ok(ok);
        }
        let ok = match self.index.packs.get(pack_sha) {
            Some(pack) => {
                match self
                    .repo_dir
                    .optional_file(&format!("{PACKS_DIR}/{}", pack.file_name()))?
                {
                    Some(file) => {
                        file.metadata()?.len() == pack.length
                            && digest_reader(file.take(pack.length.saturating_add(1)))?
                                == hex::encode(pack.sha256)
                    }
                    None => false,
                }
            }
            None => false,
        };
        if let Ok(mut cache) = self.verified_packs.lock() {
            cache.insert(*pack_sha, ok);
        }
        Ok(ok)
    }
}

pub(crate) struct ScannedPacks {
    pub cached_blobs: BTreeMap<String, u64>,
    pub index: PackCacheIndex,
    /// Valid indexed pack filenames present on disk with their expected length.
    pub indexed_on_disk: HashSet<String>,
    pub orphans: Vec<(String, u64)>,
}

/// Inspect cached payload packs for cache pruning without following symlinks.
pub(crate) fn scan_cached_packs(repo: &Path) -> Result<ScannedPacks> {
    let repo_dir = RepoDir::open(repo)?;
    let index = PackCacheIndex::load_from(&repo_dir)?;
    let Ok(root) = Root::open(repo) else {
        return Ok(ScannedPacks {
            cached_blobs: BTreeMap::new(),
            index,
            indexed_on_disk: HashSet::new(),
            orphans: Vec::new(),
        });
    };
    let Ok(packs_root) = root.subdir(PACKS_DIR) else {
        return Ok(ScannedPacks {
            cached_blobs: BTreeMap::new(),
            index: PackCacheIndex::default(),
            indexed_on_disk: HashSet::new(),
            orphans: Vec::new(),
        });
    };
    let mut on_disk: BTreeMap<String, u64> = BTreeMap::new();
    for entry in fs::read_dir(Root::fd_path(packs_root.as_file()))? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if let Some(hex_sha) = name.strip_suffix(".cpsp")
            && validate_digest(hex_sha).is_ok()
            && entry.file_type()?.is_file()
        {
            on_disk.insert(name, entry.metadata()?.len());
        }
    }
    let mut cached_blobs = BTreeMap::new();
    let mut indexed_on_disk = HashSet::new();
    for pack in index.packs.values() {
        let name = pack.file_name();
        if on_disk.get(&name) == Some(&pack.length) {
            indexed_on_disk.insert(name);
            for &(blob_sha, blob_len) in &pack.entries {
                cached_blobs.insert(hex::encode(blob_sha), blob_len);
            }
        }
    }
    let orphans = on_disk
        .into_iter()
        .filter(|(name, _)| !indexed_on_disk.contains(name))
        .collect();
    Ok(ScannedPacks {
        cached_blobs,
        index,
        indexed_on_disk,
        orphans,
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
) -> Result<()> {
    if dead_pack_shas.is_empty() && dead_file_names.is_empty() {
        return Ok(());
    }
    let packs_root = Root::open(repo)?.subdir(PACKS_DIR)?;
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

    #[test]
    fn pack_cache_round_trip_stage_and_prune() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pub_repo = dir.path().join("pub");
        fs::create_dir_all(pub_repo.join("blobs"))?;
        let data_a = b"alpha payload content\n".repeat(32);
        let data_b = b"beta payload content\n".repeat(48);
        let hash_a = crate::model::digest(&data_a);
        let hash_b = crate::model::digest(&data_b);
        fs::write(pub_repo.join("blobs").join(&hash_a), &data_a)?;
        fs::write(pub_repo.join("blobs").join(&hash_b), &data_b)?;

        let pub_dir = RepoDir::open(&pub_repo)?;
        let stage = dir.path().join("pack-stage");
        fs::create_dir(&stage)?;
        let entries = vec![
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
        ];
        let (record, pack_path) =
            pack::write_pack(&pub_dir, entries, &stage, pack::PACK_PAYLOAD_ZSTD_LEVEL)?;

        // Populate client cache with the intact pack (zero loose blobs).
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

        // Stage both blobs from the pack in one streaming pass.
        let out_stage = dir.path().join("out-stage");
        fs::create_dir(&out_stage)?;
        let node_a = Node::File {
            sha256: hash_a.clone(),
            size: data_a.len() as u64,
            mode: 0o644,
            owner: "root".into(),
            group: "root".into(),
            capabilities: None,
        };
        let node_b = Node::File {
            sha256: hash_b.clone(),
            size: data_b.len() as u64,
            mode: 0o644,
            owner: "root".into(),
            group: "root".into(),
            capabilities: None,
        };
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

        // Single-blob open_blob_file works too.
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
        let mut dead_shas = HashSet::new();
        dead_shas.insert(record.sha256);
        prune_pack_files(
            &cache,
            scanned.index,
            &dead_shas,
            &[pack_file_name(&record.sha256)],
        )?;
        assert!(!dest.exists());
        let remaining = scan_cached_packs(&cache)?;
        assert!(remaining.cached_blobs.is_empty());
        assert!(remaining.index.packs.is_empty());
        Ok(())
    }
}
