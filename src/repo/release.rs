//! TUF mirror clients, publisher tools, and their shared protocol limits.

mod client;
mod delta;
mod pack;
mod server;

use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    fs::File,
    io::{self, Read, Write},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use tough::Limits;

use super::{CatalogEntry, Published, map_packages, read_limited};
use crate::model::{Action, validate_digest};

pub(super) use client::fetch_source_archives;
pub(crate) use client::{
    ArchiveCache, CachePrune, CacheRetention, DeltaBase, Mirror, MirrorSources, ProfilePayloads,
    PruneReport, PublisherBootstrap, PublisherFreshness, RefreshPolicy, SyncRequest, SyncTarget,
    cached_catalog_ages, cached_object, copy_compressed_payload, fetch_payloads,
    fetch_repository_payloads, image_config_dir, list_publisher_mirrors, prune_payloads_with_locks,
    prune_system_payloads, prune_with_registered_roots, rank_publisher_mirrors,
    refresh_url_publishers, sync_profile_for_image, sync_profile_with_payloads, sync_rebuild_cache,
    sync_release, sync_url_publisher, url_publisher_freshness,
};
#[cfg(test)]
pub(crate) use client::{
    MirrorSource, MirrorStatus, check_deferral, freshness, prune_payloads, sync, sync_index,
    sync_profile,
};
#[cfg(fuzzing)]
pub(crate) use delta::fuzz as fuzz_delta;
#[cfg(test)]
pub(crate) use pack::{INDEX_TARGET, MirrorIndex, ObjectKind, ObjectLocation, parse_hash_bytes};
pub(crate) use server::{
    CheckedTargets, Lifetimes, Mount, Publication, RefreshMetadata, ReleaseKeys, SignExport,
    WebConfig, WebServer, copy_catalog_objects, deploy_mirror, export_archive, export_mirror_list,
    export_with_deltas, export_with_retained, export_with_sources, gc_repository, init_publisher,
    nginx_config, parse_lifetime, refresh_metadata, refresh_mirror, replicate, sign_export,
    verify_objects,
};
#[cfg(test)]
pub(crate) use server::{Served, Stamp, Verified, export, export_for_web_root};

/// Files a client or replica downloads at once. Most are a few kilobytes, so
/// the round trip dominates: fetching 34,000 payloads at 30 ms took 152 s with
/// 8 downloads, 45 s with 32, 24 s with 64, and 14 s with 128. HTTP/2 shares
/// one connection, on which NGINX allows 128 requests by default.
const DOWNLOADS: usize = 64;

/// Metadata size limits shared by the mirror signer and every client loader.
const TUF_LIMITS: Limits = Limits {
    max_root_size: 1024 * 1024,
    max_targets_size: 16 * 1024 * 1024,
    max_timestamp_size: 1024 * 1024,
    max_snapshot_size: 16 * 1024 * 1024,
    max_root_updates: 1024,
};
const ROOT_LIMIT: u64 = TUF_LIMITS.max_root_size;
const TIMESTAMP_LIMIT: u64 = TUF_LIMITS.max_timestamp_size;
/// Snapshot, top-level targets, and delegated targets roles.
const ROLE_LIMIT: u64 = TUF_LIMITS.max_targets_size;
const _: () = assert!(TUF_LIMITS.max_snapshot_size == ROLE_LIMIT);
const PUBLISHER_NAME_TARGET: &str = "publisher";
/// The bootstrap descriptor at the top of a deployed web root.
const DESCRIPTOR: &str = "publisher.json";
const DESCRIPTOR_LIMIT: u64 = 2 * 1024 * 1024;
/// The newest trust root of the current catalog, for publisher discovery.
const TRUST_ROOT_TARGET: &str = "trust-root.json";
const PAYLOAD_ZSTD_WINDOW_LOG: u32 = 21;
const ARCHIVE: &str = "archive";
const RETAINED: &str = "retained";
const MAX_RETAINED: usize = 32;

fn read_tuf_root(path: &Path) -> Result<Vec<u8>> {
    (|| read_limited(File::open(path)?, ROOT_LIMIT))()
        .with_context(|| format!("reading trusted TUF root {}", path.display()))
}

pub(crate) fn compressed_payload_name(hash: &str) -> String {
    format!("blobs-{hash}.zst")
}

fn retained_catalogs<'a>(
    pins: impl IntoIterator<Item = &'a str>,
    current: &str,
) -> Result<BTreeSet<&'a str>> {
    let mut retained = BTreeSet::new();
    for pin in pins {
        validate_digest(pin)?;
        ensure!(pin != current, "current catalog cannot also be retained");
        ensure!(retained.insert(pin), "duplicate retained catalog {pin}");
        ensure!(retained.len() <= MAX_RETAINED, "too many retained catalogs");
    }
    Ok(retained)
}

fn release_blobs<'a>(
    packages: impl IntoIterator<Item = &'a Published>,
) -> Result<BTreeMap<&'a str, u64>> {
    let mut blobs = BTreeMap::new();
    for package in packages {
        for action in &package.manifest.action {
            if let Action::File {
                sha256: Some(hash),
                size: Some(length),
                ..
            } = action
            {
                let saved = blobs.entry(hash.as_str()).or_insert(*length);
                ensure!(*saved == *length, "conflicting payload lengths for {hash}");
            }
        }
    }
    Ok(blobs)
}

/// Deterministic packing affinity for one payload blob.
///
/// Grouping by `(is_older, facet, package_id)` keeps runtime files separated
/// from optional facets (`devel`, `doc`, `debug`, `locale`) and keeps latest
/// package versions separated from older versions in the same catalog, so
/// installing a runtime package set never downloads unrelated facets or old
/// versions.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct BlobAffinity {
    /// `false` for the highest version of `(name, arch)` in the catalog,
    /// `true` for older versions. Ordering prefers `false` when shared.
    is_older: bool,
    /// Top-level facet group (`""` for default runtime, else e.g. `"devel"`,
    /// `"doc"`, `"debug"`, `"locale"`). Ordering prefers `""` when shared.
    facet: String,
    /// Package category prefix (e.g. `"system"`, `"desktop"`).
    category: String,
    /// Exact package ID (`name@version`) so versions never mix in a pack.
    package_id: String,
}

fn facet_group(facet: Option<&str>) -> String {
    match facet {
        None | Some("") => String::new(),
        Some(f) => f.split('.').next().unwrap_or(f).to_owned(),
    }
}

/// The size and deterministic packing affinity of every payload a catalog's
/// packages contain. Manifests are dropped as they are read: together they need
/// hundreds of megabytes.
fn catalog_payloads_with_affinity(
    repo: &Path,
    publisher: &str,
    entries: &BTreeMap<String, CatalogEntry>,
) -> Result<BTreeMap<String, (u64, BlobAffinity)>> {
    // Identify the latest version for each (package name, architecture).
    let mut latest: BTreeMap<(&str, Option<&str>), crate::model::Version> = BTreeMap::new();
    for (id, entry) in entries {
        let spec = crate::model::PackageSpec::parse(id)?;
        let Some(version) = spec.version else {
            continue;
        };
        let key = (spec.name, entry.architecture());
        latest
            .entry(key)
            .and_modify(|best| {
                if version > *best {
                    *best = version.clone();
                }
            })
            .or_insert(version);
    }

    let packages = map_packages(repo, publisher, entries, |package| {
        let manifest = &package.manifest;
        let is_older = latest
            .get(&(manifest.name.as_str(), manifest.architecture.as_deref()))
            .is_some_and(|best| manifest.version < *best);
        let category = manifest.name.split('/').next().unwrap_or("").to_owned();
        let package_id = manifest.id();
        let mut per_pkg: BTreeMap<&str, (u64, String)> = BTreeMap::new();
        for action in &manifest.action {
            if let Action::File {
                sha256: Some(hash),
                size: Some(length),
                facet,
                ..
            } = action
            {
                let fg = facet_group(facet.as_deref());
                match per_pkg.entry(hash.as_str()) {
                    Entry::Vacant(e) => {
                        e.insert((*length, fg));
                    }
                    Entry::Occupied(mut e) => {
                        let (saved_len, saved_fg) = e.get_mut();
                        ensure!(
                            *saved_len == *length,
                            "conflicting payload lengths for {hash}"
                        );
                        if fg < *saved_fg {
                            *saved_fg = fg;
                        }
                    }
                }
            }
        }
        Ok(per_pkg
            .into_iter()
            .map(|(hash, (length, facet))| {
                (
                    hash.to_owned(),
                    length,
                    BlobAffinity {
                        is_older,
                        facet,
                        category: category.clone(),
                        package_id: package_id.clone(),
                    },
                )
            })
            .collect::<Vec<_>>())
    })?;

    let mut payloads: BTreeMap<String, (u64, BlobAffinity)> = BTreeMap::new();
    for (hash, length, affinity) in packages.into_iter().flatten() {
        match payloads.entry(hash) {
            Entry::Vacant(entry) => {
                entry.insert((length, affinity));
            }
            Entry::Occupied(mut entry) => {
                let (saved_len, saved_affinity) = entry.get_mut();
                ensure!(
                    *saved_len == length,
                    "conflicting payload lengths for {}",
                    entry.key()
                );
                if affinity < *saved_affinity {
                    *saved_affinity = affinity;
                }
            }
        }
    }
    Ok(payloads)
}

/// The size of every payload a catalog's packages contain.
fn catalog_payloads(
    repo: &Path,
    publisher: &str,
    entries: &BTreeMap<String, CatalogEntry>,
) -> Result<BTreeMap<String, u64>> {
    let packages = map_packages(repo, publisher, entries, |package| {
        Ok(release_blobs([&package])?
            .into_iter()
            .map(|(hash, length)| (hash.to_owned(), length))
            .collect::<Vec<_>>())
    })?;
    let mut payloads = BTreeMap::new();
    for (hash, length) in packages.into_iter().flatten() {
        match payloads.entry(hash) {
            Entry::Vacant(entry) => {
                entry.insert(length);
            }
            Entry::Occupied(entry) => ensure!(
                *entry.get() == length,
                "conflicting payload lengths for {}",
                entry.key()
            ),
        }
    }
    Ok(payloads)
}

/// Counts and hashes the bytes that pass through a reader or writer.
struct Hashing<T> {
    inner: T,
    hasher: Sha256,
    length: u64,
}

/// The length and SHA-256 of what passed through.
#[derive(Eq, PartialEq)]
struct Contents {
    length: u64,
    sha256: String,
}

impl<T> Hashing<T> {
    fn new(inner: T) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            length: 0,
        }
    }

    fn finish(self) -> Contents {
        Contents {
            length: self.length,
            sha256: hex::encode(self.hasher.finalize()),
        }
    }

    fn record(&mut self, bytes: &[u8]) {
        self.hasher.update(bytes);
        self.length += bytes.len() as u64;
    }
}

impl<R: Read> Read for Hashing<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(buffer)?;
        self.record(&buffer[..count]);
        Ok(count)
    }
}

impl<W: Write> Write for Hashing<W> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let count = self.inner.write(buffer)?;
        self.record(&buffer[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// `io::copy` with a thread-local 128 KiB buffer that avoids per-file allocation.
fn copy_buffered(source: &mut impl Read, destination: &mut impl Write) -> io::Result<()> {
    crate::io_util::copy_buffered(source, destination)?;
    Ok(())
}
