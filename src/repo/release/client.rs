use super::{release_blobs, retained_catalogs};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{File, Permissions},
    io::{Read, Seek, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, TryStreamExt, pin_mut, stream};
use reqwest::Client;
use rustix::fs::{RenameFlags, renameat_with};
use rustix::process::geteuid;
use tempfile::{NamedTempFile, TempDir, spooled_tempfile_in};
use tough::{
    FilesystemTransport, Repository, RepositoryLoader, TargetName, Transport, TransportError,
    TransportErrorKind, TransportStream, async_trait,
};
use url::Url;

use crate::{
    build::sources::publish_verified,
    image::{Image, Publisher, State},
    model::{FileDigest, digest, digest_reader, validate_digest, validate_publisher},
    parallel,
    transport::{self, MirrorAuth, TransferBudget, TransferLimits, https_client_with_auth},
};

use crate::repo::{
    Batch, CATALOG_ROOT_LIMIT, Catalog, CatalogEntry, CatalogPin, FILE_INDEX_LIMIT, MANIFEST_LIMIT,
    Published, Root, SHARD_LIMIT, catalog_shards, current_trust_root, lock_repo, parse_current,
    path_present, prepare_objects, read_catalog, read_current, read_fresh_catalog, read_limited,
    read_pointer, read_trust_root, rebuild, source_archive, write_atomic,
};
use sha2::Digest;

use crate::attestation::ATTESTATION_LIMIT;
use crate::repo::keys::trust::TrustRootExpired;

use super::{
    ARCHIVE, DOWNLOADS, Hashing, MAX_RETAINED, PAYLOAD_ZSTD_WINDOW_LOG, PUBLISHER_NAME_TARGET,
    RETAINED, ROLE_LIMIT, ROOT_LIMIT, TIMESTAMP_LIMIT, TRUST_ROOT_TARGET, TUF_LIMITS,
    catalog_payloads, compressed_payload_name, delta,
    pack::{
        self, INDEX_LIMIT, INDEX_TARGET, MirrorIndex, MirrorIndexLookup, ObjectKind,
        ObjectLocation, PackRecord, StandaloneRecord, parse_hash_bytes,
    },
    read_tuf_root,
};
use std::collections::{HashMap, HashSet};

mod archive;
mod bootstrap;
mod cache;
mod mirrors;
mod profile;

pub(crate) use archive::ArchiveCache;
pub(crate) use bootstrap::PublisherBootstrap;
#[cfg(test)]
pub(crate) use cache::prune_payloads;
pub(crate) use cache::{CachePrune, CacheRetention, PruneReport, prune_payloads_with_locks};
pub(crate) use cache::{prune_system_payloads, prune_with_registered_roots};
use mirrors::{Endpoint, MAX_ATTEMPTS};
pub(crate) use mirrors::{Mirror, MirrorSources, list_publisher_mirrors, rank_publisher_mirrors};
#[cfg(test)]
pub(crate) use mirrors::{MirrorSource, MirrorStatus};
pub(super) use mirrors::{SIGNED_MIRRORS_LIMIT, check_signed_list, mirror_base};
pub(crate) use mirrors::{SIGNED_MIRRORS_TARGET, image_config_dir};
#[cfg(test)]
pub(crate) use profile::sync_profile;
pub(crate) use profile::{ProfilePayloads, sync_profile_for_image, sync_profile_with_payloads};

/// Compressed payloads up to this size are decoded from memory.
const COMPRESSED_IN_MEMORY: usize = 256 << 10;
/// Compressed packs up to this size are buffered in memory before extraction.
const PACK_IN_MEMORY: usize = 2 << 20;
/// Maximum concurrent pack downloads (bounds peak memory while saturating HTTP/2).
const PACK_DOWNLOADS: usize = 6;
/// Maximum concurrent large standalone downloads alongside pack streams.
const STANDALONE_DOWNLOADS: usize = 32;
const CACHE_FORMAT: &str = "cps mirror cache v2\n";
const SYNC_DIRTY: &str = ".sync-dirty";

fn mark_sync_dirty(repo: &Path) -> Result<()> {
    let path = repo.join(SYNC_DIRTY);
    if !path_present(&path)? {
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
    }
    Ok(())
}

fn sync_if_needed(repo: &Path, batch: &Batch, force: bool, wrote_any: bool) -> Result<()> {
    let marker = repo.join(SYNC_DIRTY);
    if force || wrote_any || path_present(&marker)? {
        batch.sync()?;
        match std::fs::remove_file(&marker) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}
const PUBLISHER_CHECKPOINT: &str = ".tuf/catalog";
const PROFILE_BINDING: &str = "profile";
const REFRESH_ROOT: &str = "refresh-root.json";
const REFRESHED: &str = "refreshed";
const RETAINED_LIMIT: u64 = (65 * MAX_RETAINED) as u64;

const CHECKPOINT_FILES: [(&str, u64); 4] = [
    ("root.json", ROOT_LIMIT),
    ("timestamp.json", TIMESTAMP_LIMIT),
    ("snapshot.json", ROLE_LIMIT),
    ("latest_known_time.json", 128),
];

/// Fetches mirror files within one operation's deadline and throughput floor.
#[derive(Clone, Debug)]
struct MirrorTransport {
    client: Option<Client>,
    budget: TransferBudget,
    roles: Option<Arc<RoleCache>>,
}

/// The targets metadata of the release loaded last, tens of megabytes for a
/// large repository, so that the next load downloads only what changed. The
/// signed snapshot pins the digest of every role, and the TUF library checks
/// it whether a role was saved or downloaded.
#[derive(Debug)]
struct RoleCache {
    saved: PathBuf,
    /// The roles of the load in progress.
    next: PathBuf,
    /// Whether to download every role, whatever is saved.
    fresh: AtomicBool,
    reused: Mutex<BTreeSet<String>>,
    downloaded: AtomicBool,
    /// Whether a downloaded role could not be saved.
    incomplete: AtomicBool,
}

impl RoleCache {
    fn new(state: &Path, scratch: &Path) -> Result<Self> {
        let next = scratch.join("roles");
        std::fs::create_dir(&next)?;
        Ok(Self {
            saved: state.join("roles"),
            next,
            fresh: AtomicBool::new(false),
            reused: Mutex::default(),
            downloaded: AtomicBool::new(false),
            incomplete: AtomicBool::new(false),
        })
    }

    /// The file name of a versioned targets role, such as `7.objects.json`.
    fn role_name(url: &Url) -> Option<&str> {
        let name = url.path_segments()?.next_back()?;
        let (version, role) = name.strip_suffix(".json")?.split_once('.')?;
        (!version.is_empty()
            && version.bytes().all(|byte| byte.is_ascii_digit())
            && (role == "targets" || role == "objects" || role.starts_with("objects-"))
            && role
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'))
        .then_some(name)
    }

    fn reuse(&self, name: &str) -> Option<Vec<u8>> {
        if self.fresh.load(Ordering::Relaxed) {
            return None;
        }
        let saved = self.saved.join(name);
        let bytes = read_limited(File::open(&saved).ok()?, ROLE_LIMIT).ok()?;
        std::fs::hard_link(saved, self.next.join(name)).ok()?;
        self.reused.lock().unwrap().insert(name.to_owned());
        Some(bytes)
    }

    /// Create the file for a downloaded role. Saving only makes the next load
    /// faster, so a full disk must not look like a failed mirror.
    fn save(&self, name: &str) -> Option<File> {
        self.downloaded.store(true, Ordering::Relaxed);
        let file = File::create_new(self.next.join(name)).ok();
        if file.is_none() {
            self.give_up();
        }
        file
    }

    /// Leave the saved roles as they are, because a new one was not saved.
    fn give_up(&self) {
        self.incomplete.store(true, Ordering::Relaxed);
    }

    /// Replace the saved roles once the library has verified the new ones.
    fn keep(&self) -> Result<()> {
        if self.downloaded.load(Ordering::Relaxed) && !self.incomplete.load(Ordering::Relaxed) {
            if path_present(&self.saved)? {
                std::fs::remove_dir_all(&self.saved)?;
            }
            std::fs::rename(&self.next, &self.saved)?;
        }
        Ok(())
    }

    /// Whether loading failed on a saved role, rather than on what the mirror
    /// served. The TUF library reports a digest mismatch as a failed transfer.
    fn caused(&self, error: &tough::error::Error) -> bool {
        let tough::error::Error::Transport { url, .. } = error else {
            return false;
        };
        Self::role_name(url).is_some_and(|name| self.reused.lock().unwrap().contains(name))
    }

    /// Start over and download every role. The saved ones stay until new ones
    /// are verified.
    fn start_over(&self) -> Result<()> {
        self.fresh.store(true, Ordering::Relaxed);
        self.incomplete.store(false, Ordering::Relaxed);
        std::fs::remove_dir_all(&self.next)?;
        std::fs::create_dir(&self.next)?;
        Ok(())
    }
}

impl MirrorTransport {
    fn new(client: Option<Client>) -> Result<Self> {
        Ok(Self {
            client,
            budget: TransferLimits::from_env()?.start(),
            roles: None,
        })
    }

    /// Use a shorter operation deadline than the configured one.
    fn with_deadline(client: Option<Client>, deadline: std::time::Duration) -> Result<Self> {
        let mut limits = TransferLimits::from_env()?;
        limits.deadline = limits.deadline.min(deadline);
        Ok(Self {
            client,
            budget: limits.start(),
            roles: None,
        })
    }

    async fn open(&self, url: Url) -> std::result::Result<TransportStream, TransportError> {
        if url.scheme() == "file" {
            self.budget.remaining().map_err(|err| {
                TransportError::new_with_cause(TransportErrorKind::Other, url.as_str(), err)
            })?;
            return FilesystemTransport.fetch(url).await;
        }
        let error = |kind| TransportError::new(kind, url.as_str());
        let client = self
            .client
            .as_ref()
            .filter(|_| url.scheme() == "https")
            .ok_or_else(|| error(TransportErrorKind::UnsupportedUrlScheme))?;
        let response = transport::get_optional(client, url.clone(), Some(&self.budget))
            .await
            .map_err(|err| {
                TransportError::new_with_cause(TransportErrorKind::Other, url.as_str(), err)
            })?
            .ok_or_else(|| error(TransportErrorKind::FileNotFound))?;
        let budget = self.budget.clone();
        Ok(Box::pin(response.bytes_stream().map_err(move |err| {
            TransportError::new_with_cause(
                TransportErrorKind::Other,
                url.as_str(),
                transport::classify_timeout(err, Some(&budget)),
            )
        })))
    }
}

#[async_trait]
impl Transport for MirrorTransport {
    async fn fetch(&self, url: Url) -> std::result::Result<TransportStream, TransportError> {
        let role = self.roles.as_ref().zip(RoleCache::role_name(&url));
        if let Some(bytes) = role.and_then(|(roles, name)| roles.reuse(name)) {
            return Ok(Box::pin(stream::iter([Ok(bytes.into())])));
        }
        let mut save = role.and_then(|(roles, name)| Some((Arc::clone(roles), roles.save(name)?)));
        let metadata = url.path().ends_with(".json");
        let mut count = 0u64;
        let mut meter = self.budget.meter();
        // tough distinguishes a missing root from a failed root transfer by the stream error.
        let body = self
            .open(url.clone())
            .await
            .unwrap_or_else(|err| Box::pin(stream::iter([Err(err)])));
        Ok(Box::pin(body.map(move |chunk| {
            let chunk = chunk?;
            meter.record(chunk.len()).map_err(|err| {
                TransportError::new_with_cause(TransportErrorKind::Other, url.as_str(), err)
            })?;
            count = count.saturating_add(chunk.len() as u64);
            if metadata && count > ROLE_LIMIT {
                return Err(TransportError::new_with_cause(
                    TransportErrorKind::Other,
                    url.as_str(),
                    MetadataTooLarge,
                ));
            }
            if let Some((roles, file)) = &mut save
                && file.write_all(&chunk).is_err()
            {
                roles.give_up();
                save = None;
            }
            Ok(chunk)
        })))
    }
}

/// A mirror served TUF metadata larger than any role may be. Like a size
/// mismatch, this is a verification failure, not an outage.
#[derive(Debug)]
struct MetadataTooLarge;

impl std::fmt::Display for MetadataTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "TUF metadata exceeds the {ROLE_LIMIT}-byte download limit"
        )
    }
}

impl std::error::Error for MetadataTooLarge {}

fn open_state(repo: &Path) -> Result<Root> {
    let root = Root::open(repo)?.subdir(".tuf")?;
    let permissions = root.as_file().metadata()?;
    ensure!(
        permissions.uid() == geteuid().as_raw() && permissions.mode() & 0o077 == 0,
        "TUF state directory must be private to the sync account"
    );
    let mut version = [0; CACHE_FORMAT.len()];
    root.file("origin")
        .context("TUF cache is missing its trust configuration")?
        .read_exact(&mut version)
        .context("reading TUF cache format")?;
    ensure!(
        version == CACHE_FORMAT.as_bytes(),
        "unsupported TUF cache format (pre-release v1 mirror caches must be removed and re-synced against v2 mirrors)"
    );
    Ok(root)
}

fn copy_checkpoint(from: &Path, to: &Path) -> Result<()> {
    let root = Root::open(from)?;
    for (name, limit) in CHECKPOINT_FILES {
        if path_present(&from.join(name))? {
            let bytes = read_limited(root.file(name)?, limit)?;
            // A failed library write must never replace a durable checkpoint with partial JSON.
            serde_json::from_slice::<serde_json::Value>(&bytes)
                .with_context(|| format!("invalid TUF checkpoint file {name}"))?;
            let mut file = File::create(to.join(name))?;
            file.write_all(&bytes)?;
            file.sync_all()?;
        }
    }
    File::open(to)?.sync_all()?;
    Ok(())
}

fn checkpoint(state: &Path, scratch: &Path, trusted_exists: bool) -> Result<()> {
    let next = TempDir::new_in(state)?;
    copy_checkpoint(scratch, next.path())?;
    let parent = File::open(state)?;
    let name = next.path().file_name().context("missing checkpoint name")?;
    renameat_with(
        &parent,
        name,
        &parent,
        "trusted",
        if trusted_exists {
            RenameFlags::EXCHANGE
        } else {
            RenameFlags::NOREPLACE
        },
    )?;
    parent.sync_all()?;
    Ok(())
}

/// Verify TUF metadata and materialize the reachable CPS release in a local cache.
#[cfg(test)]
pub(crate) fn sync(
    repo: &Path,
    trusted_root: &Path,
    metadata_url: &str,
    targets_url: &str,
    publisher: &str,
    trust_key: &Path,
) -> Result<String> {
    sync_release(SyncRequest {
        repo,
        trusted_root,
        sources: MirrorSources::explicit(Mirror::new(metadata_url, targets_url)?),
        publisher,
        trust_key,
        index_only: false,
        target: SyncTarget::Current {
            image: None,
            required: &[],
        },
    })
}

/// Verify and cache release metadata, leaving payloads for plan-specific fetches.
#[cfg(test)]
pub(crate) fn sync_index(
    repo: &Path,
    trusted_root: &Path,
    metadata_url: &str,
    targets_url: &str,
    publisher: &str,
    trust_key: &Path,
) -> Result<String> {
    sync_release(SyncRequest {
        repo,
        trusted_root,
        sources: MirrorSources::explicit(Mirror::new(metadata_url, targets_url)?),
        publisher,
        trust_key,
        index_only: true,
        target: SyncTarget::Current {
            image: None,
            required: &[],
        },
    })
}

pub(crate) struct SyncRequest<'a> {
    pub repo: &'a Path,
    pub trusted_root: &'a Path,
    pub sources: MirrorSources,
    pub publisher: &'a str,
    pub trust_key: &'a Path,
    pub index_only: bool,
    pub target: SyncTarget<'a>,
}

pub(crate) enum SyncTarget<'a> {
    Current {
        image: Option<&'a Path>,
        required: &'a [String],
    },
    Archive(&'a str),
}

/// Verify and cache a release from the first mirror that can serve it.
pub(crate) fn sync_release(request: SyncRequest<'_>) -> Result<String> {
    sync_release_inner(request, false)
}

/// Like [`sync_release`], for verifying a staged mirror into an ephemeral
/// scratch directory that is deleted immediately afterwards (skips `syncfs`).
pub(super) fn verify_release(request: SyncRequest<'_>) -> Result<String> {
    sync_release_inner(request, true)
}

/// Verify a refreshed mirror's TUF root history, timestamp, snapshot, targets,
/// `objects` index, `current` catalog pointer, publisher catalog signature and
/// trust-root freshness, and served target presence/lengths without unpacking
/// every already-deployed manifest pack (used by `cps repo refresh`, which
/// only re-signs timestamp/snapshot over already-deployed targets).
#[allow(clippy::too_many_arguments)]
pub(super) fn verify_refresh_metadata(
    trusted_root: &Path,
    metadata_url: &str,
    targets_url: &str,
    targets_dir: &Path,
    expected_catalog: &str,
    publisher: &str,
    trust_key: &[u8],
) -> Result<u64> {
    let anchor = read_tuf_root(trusted_root)?;
    let endpoint = Endpoint::new(metadata_url, targets_url)?;
    let scratch = tempfile::tempdir()?;
    let runtime = crate::transport::runtime()?;
    runtime.block_on(async {
        let transport = MirrorTransport::new(None)?;
        let verified =
            RepositoryLoader::new(&anchor, endpoint.metadata.clone(), endpoint.targets.clone())
                .transport(transport)
                .limits(TUF_LIMITS)
                .datastore(scratch.path())
                .load()
                .await
                .context("verifying refreshed TUF metadata")?;
        let (current_name, current_target) = checked_target(&verified, "current", 65, None, None)?;
        let mut current_bytes = Vec::with_capacity(current_target.length as usize);
        download_target(
            &verified,
            "current",
            &current_name,
            current_target,
            &mut current_bytes,
        )
        .await?;
        let hash = parse_current(&String::from_utf8(current_bytes)?)?;
        ensure!(
            hash == expected_catalog,
            "refreshed mirror advertises catalog {hash}, not {expected_catalog}"
        );
        // Require objects.index.zst to be signed, within size limits, and valid.
        let index_name = TargetName::new(INDEX_TARGET)?;
        let index_target = verified
            .targets()
            .signed
            .find_target(&index_name, false)
            .context("refreshed mirror is missing signed objects.index.zst")?;
        ensure!(
            index_target.length <= INDEX_LIMIT,
            "signed mirror object index exceeds {INDEX_LIMIT} bytes"
        );
        let mut idx_bytes = Vec::with_capacity(index_target.length as usize);
        download_target(
            &verified,
            INDEX_TARGET,
            &index_name,
            index_target,
            &mut idx_bytes,
        )
        .await?;
        let index =
            MirrorIndex::decode(&idx_bytes).context("decoding refreshed mirror object index")?;
        // Verify every top-level signed target (current, publisher,
        // trust-root.json, retained, mirrors, etc.) exists in the served
        // targets directory with its exact signed length.
        for (name, target) in &verified.targets().signed.targets {
            let served_name = format!(
                "{}.{}",
                hex::encode(target.hashes.sha256.as_ref()),
                name.raw()
            );
            let meta = std::fs::symlink_metadata(targets_dir.join(&served_name))
                .with_context(|| format!("missing served mirror target {served_name}"))?;
            ensure!(
                meta.is_file() && meta.len() == target.length,
                "served mirror target {served_name} has unexpected type or length"
            );
        }
        // Verify every served pack/standalone file listed by the index exists
        // in the served targets directory with its exact signed length.
        for (served_name, expected_len, _) in index.served_files() {
            let meta = std::fs::symlink_metadata(targets_dir.join(&served_name))
                .with_context(|| format!("missing served mirror target {served_name}"))?;
            ensure!(
                meta.is_file() && meta.len() == expected_len,
                "served mirror target {served_name} has unexpected type or length"
            );
        }
        // Fetch and verify the deployed catalog root under Freshness::Current
        // so refresh catches expired publisher trust roots or corrupt catalogs.
        let lookup = index.lookup()?;
        let catalog_loc = lookup
            .find(ObjectKind::Catalogs, &hash)?
            .with_context(|| format!("refreshed mirror index is missing catalog {hash}"))?;
        let catalog_scratch = tempfile::tempdir()?;
        prepare_objects(catalog_scratch.path())?;
        match catalog_loc {
            ObjectLocation::Packed { pack_index, .. } => {
                let pack = &lookup.index.packs[pack_index];
                let pack_file = File::open(targets_dir.join(pack.served_name()))?;
                let mut wanted = HashSet::new();
                wanted.insert((ObjectKind::Catalogs, parse_hash_bytes(&hash)?));
                pack::extract_pack(pack_file, pack, &wanted, catalog_scratch.path())
                    .context("extracting deployed catalog root for refresh verification")?;
            }
            ObjectLocation::Standalone(idx) => {
                let rec = &lookup.index.standalone[idx];
                ensure!(
                    rec.obj_length <= CATALOG_ROOT_LIMIT,
                    "refreshed catalog root exceeds {CATALOG_ROOT_LIMIT} bytes"
                );
                let bytes = read_limited(
                    File::open(targets_dir.join(rec.served_name()))?,
                    CATALOG_ROOT_LIMIT,
                )?;
                ensure!(
                    bytes.len() as u64 == rec.obj_length && crate::model::digest(&bytes) == hash,
                    "refreshed catalog root digest or length mismatch"
                );
                std::fs::write(catalog_scratch.path().join("catalogs").join(&hash), &bytes)?;
            }
        }
        crate::repo::catalog::read_root(
            catalog_scratch.path(),
            &hash,
            publisher,
            trust_key,
            crate::repo::keys::trust::Freshness::Current,
        )
        .context("verifying deployed catalog trust root freshness during refresh")?;
        Ok(verified.root().signed.version.get())
    })
}

fn sync_release_inner(request: SyncRequest<'_>, ephemeral: bool) -> Result<String> {
    let SyncRequest {
        repo,
        trusted_root,
        sources,
        publisher,
        trust_key,
        index_only,
        target,
    } = request;
    let (image, required) = match target {
        SyncTarget::Current { image, required } => (image, required),
        SyncTarget::Archive(catalog) => {
            validate_digest(catalog)?;
            let source = SyncSource::new(trusted_root, sources, publisher, trust_key)?;
            let _lock = lock_repo(repo)?;
            stage_release_inner(
                repo,
                &source,
                !index_only,
                SyncSelection::Archive(catalog),
                ephemeral,
            )?;
            source.sources.record(repo, &open_state(repo)?)?;
            return Ok(catalog.to_owned());
        }
    };
    ensure!(
        required.len() <= MAX_RETAINED + 1,
        "too many required catalogs"
    );
    let required = required
        .iter()
        .map(|hash| -> Result<_> {
            validate_digest(hash)?;
            Ok(CatalogPin::primary(publisher.to_owned(), hash.clone()))
        })
        .collect::<Result<Vec<_>>>()?;
    let pins = required.iter().collect::<Vec<_>>();
    let source = SyncSource::new(trusted_root, sources, publisher, trust_key)?;
    let guard = image.map(ImageGuard::open).transpose()?;
    if let Some(guard) = &guard {
        ensure!(
            guard.state.publishers.release_profile().is_none()
                || guard.state.publishers.is_local(publisher),
            "use repo sync-profile --root for an image that follows a signed profile"
        );
        guard.check_source(&source)?;
    }
    let _lock = lock_repo(repo)?;
    let (release, _) = stage_release_inner(
        repo,
        &source,
        !index_only,
        SyncSelection::Current {
            binding: None,
            required: &pins,
            guard: guard.as_ref(),
            defer_checkpoint: false,
        },
        ephemeral,
    )?;
    source.promote(repo, &release, None)?;
    Ok(release.current)
}

/// Sync the catalogs a rebuild needs into a cache of its own at `repo`, from
/// the mirrors and with the trust of an image's publisher. With `pin`, the
/// mirror must still serve that catalog. Returns the current catalog.
pub(crate) fn sync_rebuild_cache(
    repo: &Path,
    root: &Path,
    publisher: &Publisher,
    pin: Option<&str>,
) -> Result<String> {
    let configured = open_state(&publisher.repo)?;
    let _lock = lock_repo(repo)?;
    // A cache keeps the TUF root it started from, which rotations replace in
    // the publisher's own cache.
    let started = repo.join(".tuf").join(REFRESH_ROOT);
    let anchor = if path_present(&started)? {
        open_state(repo)?.file(REFRESH_ROOT)?
    } else {
        configured.file("trusted/root.json")?
    };
    let source = SyncSource {
        publisher: &publisher.name,
        key: publisher.key.clone(),
        anchor: read_limited(anchor, ROOT_LIMIT)?,
        sources: MirrorSources::publisher(
            Mirror::read_configured(&configured)?,
            &image_config_dir(root),
            &publisher.name,
        ),
    };
    let pin = pin.map(|hash| CatalogPin::primary(publisher.name.clone(), hash.to_owned()));
    let current = sync_current_locked(repo, &source, false, pin.as_ref().as_slice(), None)?;
    write_atomic(&started, &source.anchor, true)?;
    Ok(current)
}

fn sync_current_locked(
    repo: &Path,
    source: &SyncSource<'_>,
    full: bool,
    required: &[&CatalogPin],
    guard: Option<&ImageGuard>,
) -> Result<String> {
    let (release, _) = stage_release(
        repo,
        source,
        full,
        SyncSelection::Current {
            binding: None,
            required,
            guard,
            defer_checkpoint: false,
        },
    )?;
    source.promote(repo, &release, None)?;
    Ok(release.current)
}

/// Prepare an independent mirror cache and record its original root for refreshes.
///
/// `config_dir` holds the image's local mirror lists, `mirrors/NAME.kdl`.
pub(crate) fn sync_url_publisher(
    repo: &Path,
    base: &str,
    config_dir: &Path,
    trusted_root: &Path,
    publisher: &str,
    trust_key: &Path,
    auth: Option<&MirrorAuth>,
) -> Result<()> {
    let source = SyncSource::new(
        trusted_root,
        MirrorSources::publisher(Mirror::from_base(base)?, config_dir, publisher)
            .with_auth(auth.cloned()),
        publisher,
        trust_key,
    )?;
    let _lock = lock_repo(repo)?;
    if path_present(&repo.join("current"))? {
        let directory =
            open_state(repo).context("use a new directory or a synchronized TUF cache")?;
        // Only the configured source identifies the cache. Mirror lists may change.
        ensure!(
            Mirror::read_configured(&directory)?.document()
                == source.sources.configured().document(),
            "the cache is configured for a different mirror URL"
        );
    }
    let refresh_root = repo.join(".tuf").join(REFRESH_ROOT);
    if path_present(&refresh_root)? {
        let directory = open_state(repo)?;
        ensure!(
            read_limited(directory.file(REFRESH_ROOT)?, ROOT_LIMIT)? == source.anchor,
            "the cache is configured for a different TUF root"
        );
    }
    sync_current_locked(repo, &source, false, &[], None)?;
    write_atomic(&refresh_root, &source.anchor, true)?;
    record_refresh(repo)
}

/// A mirror could not serve what the operation needs, such as a target that
/// is missing or shorter than its signed length. Another mirror may serve it.
#[derive(Debug)]
struct MirrorContent(String);

impl std::fmt::Display for MirrorContent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MirrorContent {}

/// One of several mirrors served metadata older than the cache already
/// trusts. Replicas lag behind their origin between syncs, so when another
/// mirror failed for a different reason this counts as unavailability.
#[derive(Debug)]
struct MirrorBehind;

impl std::fmt::Display for MirrorBehind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the mirror is behind the trusted metadata")
    }
}

fn rolled_back(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<tough::error::Error>(),
            Some(tough::error::Error::OlderMetadata { .. })
        )
    })
}

/// Error precedence when draining concurrent downloads:
/// 0 = local/system failure (must never be masked by a mirror failure),
/// 1 = mirror verification/security failure,
/// 2 = transient transport/network failure.
fn download_error_priority(error: &anyhow::Error) -> u8 {
    if !mirror_failure(error) {
        0
    } else if error.chain().any(|cause| cause.is::<TransportError>()) {
        2
    } else {
        1
    }
}

/// Whether an error came from what a mirror served, rather than from local state.
///
/// A catalog whose trust root has expired is one: TUF proves that the
/// publisher signed it, but a mirror that lags behind its origin may still
/// serve it after the publisher signed a new trust root.
fn mirror_failure(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.is::<tough::error::Error>()
            || cause.is::<TransportError>()
            || cause.is::<MetadataTooLarge>()
            || cause.is::<MirrorContent>()
            || cause.is::<TrustRootExpired>()
    })
}

/// Run one operation against each mirror, best first, until one completes.
///
/// Any failure caused by what a mirror served, including a signature,
/// expiry, rollback, or digest failure, moves on to the next mirror: every
/// mirror is verified the same way, so trying another is always safe. Local
/// failures stop at once. When every mirror fails, the most serious failure
/// is reported: verification, then expiry, then unavailability. A mirror
/// that is merely behind counts as unavailable when another mirror failed
/// otherwise; when every mirror serves older metadata, it is a rollback.
fn try_mirrors<T>(
    publisher: &str,
    mirror: &Mirror,
    mut attempt: impl FnMut(&Endpoint) -> Result<T>,
) -> Result<T> {
    let candidates = &mirror.endpoints[..mirror.endpoints.len().min(MAX_ATTEMPTS)];
    let mut failures = Vec::new();
    for (index, endpoint) in candidates.iter().enumerate() {
        match attempt(endpoint) {
            Ok(value) => return Ok(value),
            Err(error) if mirror_failure(&error) => {
                let error = error.context(format!("using mirror {endpoint}"));
                if index + 1 < candidates.len() {
                    eprintln!("Warning: {error:#}. Trying the next mirror.");
                }
                failures.push(error);
            }
            // A local or catalog failure is the same whichever mirror served it.
            Err(error) => return Err(error),
        }
    }
    let count = failures.len();
    // When every mirror serves older metadata, that is a rollback, not lag.
    if failures.iter().any(|error| !rolled_back(error)) {
        failures = failures
            .into_iter()
            .map(|error| {
                if rolled_back(&error) {
                    error.context(MirrorBehind)
                } else {
                    error
                }
            })
            .collect();
    }
    let severity = |error: &anyhow::Error| match classify_refresh_failure(error) {
        RefreshFailure::Security => 2,
        RefreshFailure::Expired => 1,
        RefreshFailure::Unavailable => 0,
    };
    let worst = (0..count)
        .max_by_key(|&index| (severity(&failures[index]), std::cmp::Reverse(index)))
        .expect("tried at least one mirror");
    let error = failures.swap_remove(worst);
    if count == 1 {
        return Err(error);
    }
    Err(error.context(format!("all {count} mirrors tried for {publisher} failed")))
}

/// How a client treats a URL-added publisher whose mirror cannot be refreshed.
///
/// The default fails the update. `defer_unavailable_hours` allows an update
/// to continue without that publisher after an outage or expired metadata,
/// but only while its last successful refresh is younger than the limit.
/// Signature, rollback, and digest failures always fail.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize)]
pub(crate) struct RefreshPolicy {
    pub defer_unavailable_hours: Option<u64>,
}

impl RefreshPolicy {
    pub(crate) const MAX_STALENESS_HOURS: u64 = 366 * 24;

    fn describe(&self) -> String {
        match self.defer_unavailable_hours {
            None => "fail when unavailable".to_owned(),
            Some(hours) => format!("defer when unavailable for up to {hours} hours"),
        }
    }
}

/// The freshness of one URL-added publisher's verified metadata.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub(crate) struct PublisherFreshness {
    pub publisher: String,
    pub policy: RefreshPolicy,
    /// Unix time of the last successful refresh.
    pub last_refreshed: Option<u64>,
    pub age_seconds: Option<u64>,
    /// Expiry of the trusted TUF timestamp.
    pub metadata_expires: Option<String>,
    /// Expiry of the trust root version the cached current catalog is signed under.
    pub trust_root_expires: Option<String>,
    /// The cache is older than the policy allows for deferral, its trust root
    /// has expired, or its age or trust root is unknown.
    pub beyond_policy: bool,
}

impl std::fmt::Display for PublisherFreshness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Publisher {}: ", self.publisher)?;
        match self.age_seconds {
            Some(age) => write!(f, "refreshed {} hours ago", age / 3600)?,
            None => write!(f, "no recorded refresh")?,
        }
        if let Some(expires) = &self.metadata_expires {
            write!(f, ", metadata expires {expires}")?;
        }
        if let Some(expires) = &self.trust_root_expires {
            write!(f, ", trust root expires {expires}")?;
        }
        write!(f, ", {}", self.policy.describe())?;
        if self.beyond_policy && self.policy.defer_unavailable_hours.is_some() {
            write!(f, " (stale beyond policy)")?;
        }
        Ok(())
    }
}

enum RefreshFailure {
    /// The mirror could not be reached or delivered too slowly.
    Unavailable,
    /// The verified metadata has expired, as in an outage or a freeze attack.
    Expired,
    /// Signature, rollback, digest, size, local state, or CPS catalog failures.
    Security,
}

fn classify_refresh_failure(error: &anyhow::Error) -> RefreshFailure {
    if error.downcast_ref::<MirrorBehind>().is_some() {
        return RefreshFailure::Unavailable;
    }
    let mut transport = false;
    let mut expired = false;
    for cause in error.chain() {
        if let Some(error) = cause.downcast_ref::<tough::error::Error>() {
            match error {
                tough::error::Error::Transport { .. } => transport = true,
                tough::error::Error::ExpiredMetadata { .. } => expired = true,
                // Hash and size failures reach CPS wrapped in transport errors.
                _ => return RefreshFailure::Security,
            }
        } else if cause.is::<MetadataTooLarge>() {
            return RefreshFailure::Security;
        } else if cause.is::<TrustRootExpired>() {
            expired = true;
        } else if cause.is::<TransportError>() {
            transport = true;
        }
    }
    if expired {
        RefreshFailure::Expired
    } else if transport {
        RefreshFailure::Unavailable
    } else {
        RefreshFailure::Security
    }
}

fn unix_now() -> u64 {
    crate::clock::unix_seconds()
}

fn record_refresh(repo: &Path) -> Result<()> {
    write_atomic(
        &repo.join(".tuf").join(REFRESHED),
        format!("{}\n", unix_now()).as_bytes(),
        false,
    )
}

fn last_refresh(directory: &Root) -> Option<u64> {
    let bytes = read_limited(directory.file(REFRESHED).ok()?, 32).ok()?;
    std::str::from_utf8(&bytes).ok()?.trim_end().parse().ok()
}

/// Seconds since the refresh at `last`, or `None` when the clock reads
/// earlier than that refresh. A clock moved backwards then makes the cache
/// count as stale rather than fresh.
fn refresh_age(now: u64, last: u64) -> Option<u64> {
    now.checked_sub(last)
}

/// The latest time known to have passed: the clock, or a later recorded
/// refresh. Expiry checks use it, so moving the clock back cannot make an
/// expired trust root valid again.
fn known_time(now: u64, last: Option<u64>) -> Result<jiff::Timestamp> {
    let latest = last.map_or(now, |last| last.max(now));
    Ok(jiff::Timestamp::from_second(i64::try_from(latest)?)?)
}

pub(crate) fn freshness(
    publisher: &Publisher,
    policy: RefreshPolicy,
) -> Result<PublisherFreshness> {
    // Reporting reads the cache without requiring the sync account.
    let directory = Root::open(&publisher.repo)?.subdir(".tuf")?;
    let now = unix_now();
    let last_refreshed = last_refresh(&directory);
    let age_seconds = last_refreshed.and_then(|time| refresh_age(now, time));
    let known = known_time(now, last_refreshed)?;
    let metadata_expires = directory
        .file("trusted/timestamp.json")
        .ok()
        .and_then(|file| read_limited(file, TIMESTAMP_LIMIT).ok())
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|value| value["signed"]["expires"].as_str().map(str::to_owned));
    let trust_root = current_trust_root(&publisher.repo, &publisher.name, &publisher.key).ok();
    let trust_unexpired = trust_root
        .as_ref()
        .is_some_and(|root| root.check_unexpired_at(known).is_ok());
    let beyond_policy = match (policy.defer_unavailable_hours, age_seconds) {
        (Some(hours), Some(age)) => age > hours.saturating_mul(3600) || !trust_unexpired,
        _ => true,
    };
    Ok(PublisherFreshness {
        publisher: publisher.name.clone(),
        policy,
        last_refreshed,
        age_seconds,
        metadata_expires,
        trust_root_expires: trust_root.map(|root| root.expires),
        beyond_policy,
    })
}

/// Decide whether updates may continue without a publisher that is `kind`.
/// Deferral lasts until the earlier of the policy's staleness limit and the
/// expiry of the trust root the cached current catalog is signed under.
pub(crate) fn check_deferral(
    publisher: &Publisher,
    policy: RefreshPolicy,
    kind: &str,
) -> Result<PublisherFreshness> {
    let name = &publisher.name;
    ensure!(
        policy.defer_unavailable_hours.is_some(),
        "publisher {name} is {kind} and its refresh policy does not allow deferral"
    );
    let known = known_time(
        unix_now(),
        Root::open(&publisher.repo)
            .and_then(|repo| repo.subdir(".tuf"))
            .ok()
            .and_then(|directory| last_refresh(&directory)),
    )?;
    current_trust_root(&publisher.repo, name, &publisher.key)
        .and_then(|root| root.check_unexpired_at(known))
        .with_context(|| {
            format!("publisher {name} is {kind} and its cached catalog cannot be used past its trust root")
        })?;
    let state = freshness(publisher, policy)?;
    ensure!(
        !state.beyond_policy,
        "publisher {name} is {kind} and its cache is older than the refresh policy allows"
    );
    Ok(state)
}

fn url_publishers(
    publishers: &crate::image::Publishers,
) -> impl Iterator<Item = (usize, &Publisher)> {
    publishers
        .as_slice()
        .iter()
        .enumerate()
        .skip(publishers.signed_publishers().len())
}

/// The age of each TUF-cached catalog an image plans from, without contacting
/// mirrors: seconds since its last verified refresh, or `None` when none is
/// recorded or the clock reads earlier than it. Local repositories, which
/// are always current, are left out.
pub(crate) fn cached_catalog_ages(root: &Path) -> Result<Vec<(String, Option<u64>)>> {
    let image = Image::open_query(root)?;
    let now = unix_now();
    let mut ages = Vec::new();
    for publisher in image.publishers()?.as_slice() {
        let Ok(directory) = Root::open(&publisher.repo).and_then(|repo| repo.subdir(".tuf")) else {
            continue;
        };
        let age = last_refresh(&directory).and_then(|time| refresh_age(now, time));
        ages.push((publisher.name.clone(), age));
    }
    Ok(ages)
}

/// Report the freshness of each URL-added publisher without contacting mirrors.
pub(crate) fn url_publisher_freshness(
    root: &Path,
    policies: &BTreeMap<String, RefreshPolicy>,
) -> Result<Vec<PublisherFreshness>> {
    let image = Image::open_query(root)?;
    let publishers = image.publishers()?;
    let mut report = Vec::new();
    for (_, publisher) in url_publishers(&publishers) {
        if path_present(&publisher.repo.join(".tuf").join(REFRESH_ROOT))? {
            let policy = policies.get(&publisher.name).copied().unwrap_or_default();
            report.push(freshness(publisher, policy)?);
        }
    }
    Ok(report)
}

pub(crate) fn refresh_url_publishers(
    root: &Path,
    required: &BTreeSet<&str>,
    base_only: bool,
    refresh: bool,
    policies: &BTreeMap<String, RefreshPolicy>,
) -> Result<BTreeSet<String>> {
    let guard = ImageGuard::open(root)?;
    let publishers = &guard.state.publishers;
    let mut deferred = BTreeSet::new();
    // Profile sync alone controls the primary and companion catalogs.
    for (index, publisher) in url_publishers(publishers) {
        let required = index == 0 || required.contains(publisher.name.as_str());
        if base_only && !required {
            deferred.insert(publisher.name.clone());
            continue;
        }
        if !refresh {
            continue;
        }
        let repo = &publisher.repo;
        let sync = || -> Result<()> {
            if !path_present(&repo.join(".tuf").join(REFRESH_ROOT))? {
                ensure!(
                    path_present(&repo.join("current"))?,
                    "publisher has no cached catalog"
                );
                return Ok(());
            }
            eprintln!("Refreshing publisher {}…", publisher.name);
            let _lock = lock_repo(repo)?;
            let directory = open_state(repo)?;
            let source = SyncSource {
                publisher: &publisher.name,
                key: publisher.key.clone(),
                anchor: read_limited(directory.file(REFRESH_ROOT)?, ROOT_LIMIT)?,
                sources: MirrorSources::publisher(
                    Mirror::read_configured(&directory)?,
                    &image_config_dir(root),
                    &publisher.name,
                ),
            };
            sync_current_locked(repo, &source, false, &[], Some(&guard))?;
            record_refresh(repo)
        };
        if let Err(error) =
            sync().with_context(|| format!("refreshing publisher {}", publisher.name))
        {
            if required {
                return Err(error);
            }
            let policy = policies.get(&publisher.name).copied().unwrap_or_default();
            let kind = match classify_refresh_failure(&error) {
                RefreshFailure::Security => {
                    return Err(error.context(format!(
                        "refusing to defer {}: verification or local state failed, not availability",
                        publisher.name
                    )));
                }
                RefreshFailure::Unavailable => "unavailable",
                RefreshFailure::Expired => "expired",
            };
            let state = match check_deferral(publisher, policy, kind) {
                Ok(state) => state,
                Err(reason) => return Err(error.context(format!("{reason:#}"))),
            };
            eprintln!(
                "Warning: {error:#}. Deferring updates from {} ({state}).",
                publisher.name
            );
            deferred.insert(publisher.name.clone());
        }
    }
    Ok(deferred)
}

struct ImageGuard {
    image: Image,
    state: State,
}

impl ImageGuard {
    fn open(root: &Path) -> Result<Self> {
        let image =
            Image::open_query(root).context("opening the image used to guard mirror sync")?;
        image.require_clean()?;
        let state = image.state()?;
        Ok(Self { image, state })
    }

    fn check_source(&self, source: &SyncSource<'_>) -> Result<&Publisher> {
        let publisher = self
            .state
            .publishers
            .get(source.publisher)
            .with_context(|| format!("image has no publisher {}", source.publisher))?;
        ensure!(
            crate::repo::same_trust_root(&publisher.key, &source.key)?,
            "mirror trust root names a different publisher than the image trust root for {}",
            source.publisher
        );
        Ok(publisher)
    }

    fn check(
        &self,
        repo: &Path,
        source: &SyncSource<'_>,
        hash: &str,
        catalog: &Catalog,
    ) -> Result<()> {
        let mut publisher = self.check_source(source)?.clone();
        publisher.repo = repo.to_owned();
        self.image
            .check_repository_candidate(
                &self.state,
                &publisher,
                catalog,
                &catalog.checkpoint(hash.to_owned()),
            )
            .with_context(|| {
                format!(
                    "checking mirror catalog against the installed image for {}",
                    source.publisher
                )
            })
    }
}

struct StagedRelease {
    current: String,
    retained: Vec<String>,
    signed_mirrors: SignedMirrors,
}

/// What a sync found of the publisher's signed mirror list. It is kept only
/// once the release it came with is promoted.
enum SignedMirrors {
    /// An archive sync does not read the list.
    Unchanged,
    Listed(Vec<u8>),
    Absent,
}

struct LoadedMirror {
    verified: Repository,
    targets_base: Url,
    transport: MirrorTransport,
    index: Option<Arc<MirrorIndexLookup>>,
    wrote_any: AtomicBool,
    _scratch: TempDir,
}

struct WantedObject {
    kind: ObjectKind,
    hash: String,
    limit: u64,
    exact_len: Option<u64>,
}

impl LoadedMirror {
    fn mark_dirty(&self, repo: &Path) -> Result<()> {
        if !self.wrote_any.swap(true, Ordering::Relaxed) {
            mark_sync_dirty(repo)?;
        }
        Ok(())
    }

    async fn download_served_file(
        &self,
        served_name: &str,
        expected_len: u64,
        expected_sha256: Option<&[u8; 32]>,
        output: &mut impl Write,
    ) -> Result<()> {
        let url = self.targets_base.join(served_name)?;
        let url_str = url.as_str().to_owned();
        let stream = self
            .transport
            .open(url)
            .await
            .with_context(|| format!("reading target {served_name}"))?;
        pin_mut!(stream);
        let mut meter = self.transport.budget.meter();
        let mut hashing = expected_sha256.map(|_| sha2::Sha256::new());
        let mut written = 0u64;
        while let Some(bytes) = stream
            .try_next()
            .await
            .with_context(|| format!("reading target {served_name}"))?
        {
            meter.record(bytes.len()).map_err(|err| {
                TransportError::new_with_cause(TransportErrorKind::Other, url_str.as_str(), err)
            })?;
            written = written
                .checked_add(bytes.len() as u64)
                .filter(|length| *length <= expected_len)
                .ok_or_else(|| {
                    MirrorContent(format!("download exceeds signed length for {served_name}"))
                })?;
            if let Some(hasher) = &mut hashing {
                sha2::Digest::update(hasher, &bytes);
            }
            output.write_all(&bytes)?;
        }
        ensure!(
            written == expected_len,
            MirrorContent(format!("short download for {served_name}"))
        );
        if let (Some(expected), Some(hasher)) = (expected_sha256, hashing) {
            let actual: [u8; 32] = sha2::Digest::finalize(hasher).into();
            ensure!(
                actual == *expected,
                MirrorContent(format!("Hash mismatch for {served_name}"))
            );
        }
        Ok(())
    }

    async fn fetch_pack(
        &self,
        pack: &PackRecord,
        wanted: HashSet<(ObjectKind, [u8; 32])>,
        repo: &Path,
    ) -> Result<Option<PackRecord>> {
        let served = pack.served_name();
        let store_intact =
            !pack.entries.is_empty() && pack.entries.iter().all(|e| e.kind == ObjectKind::Blobs);
        if store_intact {
            let packs_root = super::pack_cache::ensure_packs_dir(repo)?;
            let pack_name = super::pack_cache::pack_file_name(&pack.sha256);
            // Reuse an intact unindexed pack already on disk (e.g. from an
            // earlier interrupted fetch) without downloading it again.
            if let Ok(existing) = packs_root.file(&pack_name)
                && existing.metadata().is_ok_and(|m| m.len() == pack.length)
            {
                let pack_owned = pack.clone();
                let valid =
                    blocking(move || Ok(pack::verify_pack_file(existing, &pack_owned).is_ok()))
                        .await?;
                if valid {
                    self.mark_dirty(repo)?;
                    return Ok(Some(pack.clone()));
                }
            }
            let packs_dir = Root::fd_path(packs_root.as_file());
            let mut temp = NamedTempFile::new_in(&packs_dir)?;
            self.download_served_file(&served, pack.length, Some(&pack.sha256), &mut temp)
                .await?;
            let pack_owned = pack.clone();
            let temp = blocking(move || {
                temp.rewind()?;
                match pack::verify_verified_pack(temp.as_file_mut(), &pack_owned) {
                    Ok(()) => Ok(temp),
                    Err(pack::ExtractError::Mirror(err)) => {
                        let msg = format!("{err:#}");
                        let label = if msg.contains("digest mismatch")
                            || msg.contains("length or digest")
                        {
                            format!("Hash mismatch extracting pack {served}: {msg}")
                        } else {
                            format!("extracting pack {served}: {msg}")
                        };
                        Err(anyhow::Error::new(MirrorContent(label)))
                    }
                    Err(pack::ExtractError::Local(err)) => Err(err),
                }
            })
            .await?;
            self.mark_dirty(repo)?;
            temp.persist(packs_dir.join(&pack_name))?;
            return Ok(Some(pack.clone()));
        }

        let mut spooled = spooled_tempfile_in(PACK_IN_MEMORY, repo);
        self.download_served_file(&served, pack.length, Some(&pack.sha256), &mut spooled)
            .await?;
        let pack_owned = pack.clone();
        let repo_owned = repo.to_owned();
        if !wanted.is_empty() {
            self.mark_dirty(repo)?;
        }
        blocking(move || {
            spooled.rewind()?;
            match pack::extract_verified_pack(spooled, &pack_owned, &wanted, &repo_owned) {
                Ok(()) => Ok(None),
                Err(pack::ExtractError::Mirror(err)) => {
                    let msg = format!("{err:#}");
                    let label =
                        if msg.contains("digest mismatch") || msg.contains("length or digest") {
                            format!("Hash mismatch extracting pack {served}: {msg}")
                        } else {
                            format!("extracting pack {served}: {msg}")
                        };
                    Err(anyhow::Error::new(MirrorContent(label)))
                }
                Err(pack::ExtractError::Local(err)) => Err(err),
            }
        })
        .await
    }

    async fn fetch_standalone(
        &self,
        record: &StandaloneRecord,
        repo: &Path,
        hash: &str,
    ) -> Result<()> {
        let served = record.served_name();
        let parent = repo.join(record.kind.dir());
        let destination = parent.join(hash);
        if record.kind == ObjectKind::Blobs && record.compressed {
            ensure!(
                record.stored_length > 0 && record.stored_length < record.obj_length,
                MirrorContent(format!(
                    "invalid signed length for {}",
                    record.target_name()
                ))
            );
            let mut compressed = spooled_tempfile_in(COMPRESSED_IN_MEMORY, &parent);
            self.download_served_file(
                &served,
                record.stored_length,
                Some(&record.stored_sha256),
                &mut compressed,
            )
            .await?;
            let mut result = NamedTempFile::new_in(&parent)?;
            let digest_hex = hash.to_owned();
            let obj_length = record.obj_length;
            let name = record.target_name();
            result = blocking(move || {
                compressed.rewind()?;
                copy_compressed_payload(compressed, result.as_file_mut(), &digest_hex, obj_length)
                    .with_context(|| format!("decoding {name}"))?;
                Ok(result)
            })
            .await?;
            self.mark_dirty(repo)?;
            result.persist(destination)?;
            return Ok(());
        }
        ensure!(
            record.stored_length == record.obj_length && record.stored_sha256 == record.obj_sha256,
            MirrorContent(format!(
                "signed digest or length mismatch for {}/{}",
                record.kind.dir(),
                hash
            ))
        );
        let mut temp = NamedTempFile::new_in(&parent)?;
        self.download_served_file(
            &served,
            record.stored_length,
            Some(&record.stored_sha256),
            &mut temp,
        )
        .await?;
        self.mark_dirty(repo)?;
        temp.persist(destination)?;
        Ok(())
    }

    async fn fetch_objects_batch(
        &self,
        repo: &Path,
        wanted: Vec<WantedObject>,
        expand_catalog_pack: bool,
    ) -> Result<()> {
        if wanted.is_empty() {
            return Ok(());
        }
        let Some(index) = self.index.as_ref() else {
            return self.fetch_objects_legacy(repo, wanted).await;
        };
        let mut resolved = Vec::with_capacity(wanted.len());
        let mut seen = HashSet::with_capacity(wanted.len());
        for item in wanted {
            validate_digest(&item.hash)?;
            let hash_bytes = parse_hash_bytes(&item.hash)?;
            if !seen.insert((item.kind, hash_bytes)) {
                continue;
            }
            let location = index.find(item.kind, &item.hash)?.ok_or_else(|| {
                MirrorContent(format!(
                    "missing object {}/{} in signed mirror index",
                    item.kind.dir(),
                    item.hash
                ))
            })?;
            let signed_len = match location {
                ObjectLocation::Packed { length, .. } => length,
                ObjectLocation::Standalone(idx) => index.index.standalone[idx].obj_length,
            };
            ensure!(
                signed_len <= item.limit && item.exact_len.is_none_or(|len| signed_len == len),
                MirrorContent(format!(
                    "invalid signed length for {}/{}",
                    item.kind.dir(),
                    item.hash
                ))
            );
            resolved.push((item.kind, item.hash, hash_bytes, signed_len, location));
        }

        // Check locally cached objects in parallel. Open PayloadStore only when
        // the batch actually includes payload blobs so metadata-only syncs never
        // decode the local pack index or scan `packs/`.
        let check_items: Vec<(ObjectKind, String, u64)> = resolved
            .iter()
            .map(|(kind, hash, _, len, _)| (*kind, hash.clone(), *len))
            .collect();
        let repo_owned = repo.to_owned();
        let cached_flags = blocking(move || {
            let has_blobs = check_items
                .iter()
                .any(|(kind, _, _)| *kind == ObjectKind::Blobs);
            let mut out = vec![false; check_items.len()];
            let mut non_blobs = Vec::new();
            let store = if has_blobs {
                let store = super::pack_cache::PayloadStore::open(&repo_owned)?;
                let blob_items: Vec<(&str, u64)> = check_items
                    .iter()
                    .filter(|(kind, _, _)| *kind == ObjectKind::Blobs)
                    .map(|(_, hash, len)| (hash.as_str(), *len))
                    .collect();
                let blob_results = store.check_blobs(&blob_items)?;
                let mut blob_iter = blob_results.into_iter();
                for (idx, (kind, hash, len)) in check_items.iter().enumerate() {
                    if *kind == ObjectKind::Blobs {
                        out[idx] = blob_iter.next().unwrap_or(false);
                    } else {
                        non_blobs.push((
                            idx,
                            format!("{}/{hash}", kind.dir()),
                            hash.as_str(),
                            *len,
                        ));
                    }
                }
                Some(store)
            } else {
                for (idx, (kind, hash, len)) in check_items.iter().enumerate() {
                    non_blobs.push((idx, format!("{}/{hash}", kind.dir()), hash.as_str(), *len));
                }
                None
            };
            if !non_blobs.is_empty() {
                let owned_dir;
                let repo_dir = match &store {
                    Some(store) => store.repo_dir(),
                    None => {
                        owned_dir = crate::io_util::RepoDir::open(&repo_owned)?;
                        &owned_dir
                    }
                };
                let meta_flags = parallel::map(&non_blobs, |&(idx, ref name, hash, len)| {
                    Ok((idx, cached_object_in(repo_dir, name, hash, len)?))
                })?;
                for (idx, present) in meta_flags {
                    out[idx] = present;
                }
            }
            Ok(out)
        })
        .await?;

        let mut packs_needed: HashMap<usize, HashSet<(ObjectKind, [u8; 32])>> = HashMap::new();
        let mut standalone_needed: Vec<(&StandaloneRecord, String)> = Vec::new();
        for ((kind, hash, hash_bytes, _, location), is_cached) in
            resolved.into_iter().zip(cached_flags)
        {
            if is_cached {
                continue;
            }
            match location {
                ObjectLocation::Packed { pack_index, .. } => {
                    packs_needed
                        .entry(pack_index)
                        .or_default()
                        .insert((kind, hash_bytes));
                }
                ObjectLocation::Standalone(idx) => {
                    standalone_needed.push((&index.index.standalone[idx], hash));
                }
            }
        }

        if expand_catalog_pack && !packs_needed.is_empty() {
            let repo_dir = crate::io_util::RepoDir::open(repo)?;
            for (&pack_index, set) in &mut packs_needed {
                for entry in &index.index.packs[pack_index].entries {
                    let limit = match entry.kind {
                        ObjectKind::Catalogs => CATALOG_ROOT_LIMIT,
                        ObjectKind::CatalogShards => SHARD_LIMIT,
                        ObjectKind::FileIndexes => FILE_INDEX_LIMIT,
                        _ => continue,
                    };
                    if entry.length <= limit {
                        let name = format!("{}/{}", entry.kind.dir(), hex::encode(entry.sha256));
                        if !repo_dir.exists(&name) {
                            set.insert((entry.kind, entry.sha256));
                        }
                    }
                }
            }
        }

        // Drain all already-started downloads and blocking extractions before
        // returning an error so no background task can outlive a failed mirror
        // attempt and write concurrently with the next mirror. Prioritize local
        // errors > verification/security errors > transport outages so a pack
        // transport failure can never mask a concurrent local disk error or
        // digest mismatch.
        let cancelled = AtomicBool::new(false);
        let packs_fut = async {
            let mut errs = Vec::new();
            let mut cached_packs = Vec::new();
            if !packs_needed.is_empty() {
                let mut pack_list: Vec<_> = packs_needed.into_iter().collect();
                pack_list.sort_by_key(|&(idx, _)| std::cmp::Reverse(index.index.packs[idx].length));
                let results: Vec<Result<Option<PackRecord>>> = stream::iter(pack_list)
                    .map(|(pack_idx, wanted_set)| {
                        let pack = &index.index.packs[pack_idx];
                        let cancelled = &cancelled;
                        async move {
                            if cancelled.load(Ordering::Relaxed) {
                                return Ok(None);
                            }
                            let res = self.fetch_pack(pack, wanted_set, repo).await;
                            if res.is_err() {
                                cancelled.store(true, Ordering::Relaxed);
                            }
                            res
                        }
                    })
                    .buffer_unordered(PACK_DOWNLOADS)
                    .collect()
                    .await;
                for result in results {
                    match result {
                        Ok(Some(record)) => cached_packs.push(record),
                        Ok(None) => {}
                        Err(err) => errs.push(err),
                    }
                }
            }
            (errs, cached_packs)
        };

        let standalone_fut = async {
            let mut errs = Vec::new();
            if !standalone_needed.is_empty() {
                standalone_needed.sort_by_key(|(rec, _)| std::cmp::Reverse(rec.stored_length));
                let results: Vec<Result<()>> = stream::iter(standalone_needed)
                    .map(|(record, hash)| {
                        let cancelled = &cancelled;
                        async move {
                            if cancelled.load(Ordering::Relaxed) {
                                return Ok(());
                            }
                            let res = self.fetch_standalone(record, repo, &hash).await;
                            if res.is_err() {
                                cancelled.store(true, Ordering::Relaxed);
                            }
                            res
                        }
                    })
                    .buffer_unordered(STANDALONE_DOWNLOADS)
                    .collect()
                    .await;
                errs.extend(results.into_iter().filter_map(Result::err));
            }
            errs
        };

        let ((pack_errs, cached_packs), standalone_errs) =
            futures_util::future::join(packs_fut, standalone_fut).await;
        if !cached_packs.is_empty() {
            // Record all packs that were already verified and persisted on disk
            // before returning any error so failover mirrors reuse them.
            let record_res = super::pack_cache::record_packs(repo, &cached_packs);
            if let Err(err) = record_res {
                return Err(pack_errs
                    .into_iter()
                    .chain(standalone_errs)
                    .chain(std::iter::once(err))
                    .min_by_key(download_error_priority)
                    .unwrap());
            }
        }
        if let Some(err) = pack_errs
            .into_iter()
            .chain(standalone_errs)
            .min_by_key(download_error_priority)
        {
            return Err(err);
        }
        Ok(())
    }

    async fn fetch_objects_legacy(&self, repo: &Path, wanted: Vec<WantedObject>) -> Result<()> {
        let mut blobs = Vec::new();
        let mut others = Vec::new();
        for item in wanted {
            if item.kind == ObjectKind::Blobs {
                let len = item
                    .exact_len
                    .context("payload fetch requires exact signed length")?;
                blobs.push((item.hash, len));
            } else {
                others.push(item);
            }
        }
        if !others.is_empty() {
            self.mark_dirty(repo)?;
            stream::iter(others)
                .map(|item| async move {
                    fetch_object(
                        &self.verified,
                        repo,
                        item.kind.dir(),
                        &item.hash,
                        item.limit,
                        item.exact_len,
                    )
                    .await
                })
                .buffer_unordered(DOWNLOADS)
                .try_for_each(|()| async { Ok(()) })
                .await?;
        }
        if !blobs.is_empty() {
            // Validate every selected payload against the mirror's signed TUF
            // targets BEFORE filtering locally cached blobs so a legacy mirror
            // cannot omit or mis-size a cached payload during full sync.
            for (hash, len) in &blobs {
                checked_payload_target(&self.verified, hash, *len)?;
            }
            let repo_owned = repo.to_owned();
            let missing_blobs = blocking(move || {
                let store = super::pack_cache::PayloadStore::open(&repo_owned)?;
                let refs: Vec<(&str, u64)> = blobs
                    .iter()
                    .map(|(hash, len)| (hash.as_str(), *len))
                    .collect();
                let cached = store.check_blobs(&refs)?;
                Ok(blobs
                    .into_iter()
                    .zip(cached)
                    .filter_map(|(item, ok)| (!ok).then_some(item))
                    .collect::<Vec<_>>())
            })
            .await?;
            if !missing_blobs.is_empty() {
                self.mark_dirty(repo)?;
                stream::iter(missing_blobs)
                    .map(|(hash, len)| async move {
                        fetch_verified_payload(&self.verified, repo, &hash, len).await
                    })
                    .buffer_unordered(DOWNLOADS)
                    .try_for_each(|()| async { Ok(()) })
                    .await?;
            }
        }
        Ok(())
    }

    async fn fetch_payloads<'a>(
        &self,
        repo: &Path,
        blobs: impl IntoIterator<Item = (&'a str, u64)>,
    ) -> Result<()> {
        let wanted = blobs
            .into_iter()
            .map(|(hash, len)| WantedObject {
                kind: ObjectKind::Blobs,
                hash: hash.to_owned(),
                limit: len,
                exact_len: Some(len),
            })
            .collect();
        self.fetch_objects_batch(repo, wanted, false).await
    }

    fn verify_payload_listed(&self, hash: &str, length: u64) -> Result<()> {
        validate_digest(hash)?;
        if let Some(index) = &self.index {
            let loc = index.find(ObjectKind::Blobs, hash)?.ok_or_else(|| {
                MirrorContent(format!(
                    "checking TUF payload blobs/{hash}: missing in mirror index"
                ))
            })?;
            match loc {
                ObjectLocation::Packed { length: len, .. } => {
                    ensure!(
                        len == length,
                        MirrorContent(format!("invalid signed length for blobs/{hash}"))
                    );
                }
                ObjectLocation::Standalone(idx) => {
                    let rec = &index.index.standalone[idx];
                    ensure!(
                        rec.obj_length == length,
                        MirrorContent(format!("invalid signed length for blobs/{hash}"))
                    );
                    if rec.compressed {
                        ensure!(
                            rec.stored_length > 0 && rec.stored_length < length,
                            MirrorContent(format!(
                                "invalid signed length for {}",
                                rec.target_name()
                            ))
                        );
                    }
                }
            }
            return Ok(());
        }
        checked_payload_target(&self.verified, hash, length).map(drop)
    }

    fn verify_source_archive_listed(&self, sha256: &str, size: u64) -> Result<()> {
        validate_digest(sha256)?;
        if let Some(index) = &self.index {
            let loc = index
                .find(ObjectKind::SourceArchives, sha256)?
                .ok_or_else(|| {
                    MirrorContent(format!(
                        "checking archived source {sha256} on the mirror: missing in mirror index"
                    ))
                })?;
            let ObjectLocation::Standalone(idx) = loc else {
                return Err(
                    MirrorContent(format!("unexpected packed source archive {sha256}")).into(),
                );
            };
            let rec = &index.index.standalone[idx];
            ensure!(
                rec.stored_sha256 == rec.obj_sha256,
                MirrorContent(format!(
                    "signed digest mismatch for source-archives/{sha256}"
                ))
            );
            ensure!(
                rec.obj_length == size && rec.stored_length == size,
                MirrorContent(format!(
                    "invalid signed length for source-archives/{sha256}"
                ))
            );
            return Ok(());
        }
        let name = format!("{}/{}", source_archive::OBJECTS, sha256);
        checked_target(&self.verified, &name, size, Some(sha256), Some(size))
            .with_context(|| format!("checking archived source {sha256} on the mirror"))
            .map(drop)
    }
}

struct StagedMirror {
    mirror: LoadedMirror,
    runtime: tokio::runtime::Runtime,
}

impl StagedMirror {
    fn fetch_payloads(&self, repo: &Path, blobs: &BTreeMap<String, u64>) -> Result<()> {
        let batch = Batch::new(repo)?;
        self.mirror.wrote_any.store(false, Ordering::Relaxed);
        self.runtime.block_on(self.mirror.fetch_payloads(
            repo,
            blobs.iter().map(|(hash, length)| (hash.as_str(), *length)),
        ))?;
        sync_if_needed(
            repo,
            &batch,
            false,
            self.mirror.wrote_any.load(Ordering::Relaxed),
        )?;
        Ok(())
    }
}

struct SyncSource<'a> {
    publisher: &'a str,
    key: Vec<u8>,
    anchor: Vec<u8>,
    sources: MirrorSources,
}

impl<'a> SyncSource<'a> {
    fn new(
        trusted_root: &Path,
        sources: MirrorSources,
        publisher: &'a str,
        trust_key: &Path,
    ) -> Result<Self> {
        validate_publisher(publisher)?;
        let key = read_trust_root(trust_key)?;
        let anchor = read_tuf_root(trusted_root)?;
        Ok(Self {
            publisher,
            key,
            anchor,
            sources,
        })
    }

    fn promote(&self, repo: &Path, release: &StagedRelease, binding: Option<&str>) -> Result<()> {
        let state = repo.join(".tuf");
        let same_catalog = read_current(repo).is_ok_and(|hash| hash == release.current);
        if !same_catalog {
            cache::record_retention(&state, release)?;
        }
        if let Some(binding) = binding {
            write_atomic(&state.join(PROFILE_BINDING), binding.as_bytes(), true)?;
        }
        let signed = state.join(mirrors::SIGNED);
        match &release.signed_mirrors {
            SignedMirrors::Listed(bytes) => write_atomic(&signed, bytes, false)?,
            SignedMirrors::Absent if path_present(&signed)? => std::fs::remove_file(&signed)?,
            SignedMirrors::Absent | SignedMirrors::Unchanged => {}
        }
        self.sources.record(repo, &open_state(repo)?)?;
        write_atomic(
            &repo.join("current"),
            format!("{}\n", release.current).as_bytes(),
            false,
        )?;
        if same_catalog {
            cache::record_retention(&state, release)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum SyncSelection<'a> {
    Current {
        binding: Option<&'a str>,
        required: &'a [&'a CatalogPin],
        guard: Option<&'a ImageGuard>,
        defer_checkpoint: bool,
    },
    Archive(&'a str),
}

fn initialize_cache(
    repo: &Path,
    source: &SyncSource<'_>,
    selection: &SyncSelection<'_>,
) -> Result<Root> {
    let SyncSource {
        publisher,
        key,
        anchor,
        ..
    } = source;
    let state = repo.join(".tuf");
    let origin = format!(
        "{CACHE_FORMAT}{}\n{publisher}\n{}\n",
        digest(anchor),
        crate::repo::trust_root_genesis(key)?
    );
    let published = path_present(&repo.join("current"))?;
    if !path_present(&state)? {
        ensure!(!published, "TUF sync requires a new repository cache");
        let next = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(repo)?;
        write_atomic(&next.path().join("origin"), origin.as_bytes(), true)?;
        if let SyncSelection::Archive(pin) = selection {
            write_atomic(
                &next.path().join(ARCHIVE),
                format!("{pin}\n").as_bytes(),
                true,
            )?;
        }
        let parent = File::open(repo)?;
        let name = next
            .path()
            .file_name()
            .context("missing cache staging name")?;
        renameat_with(&parent, name, &parent, ".tuf", RenameFlags::NOREPLACE)?;
        parent.sync_all()?;
    }
    let directory = open_state(repo)?;
    let trusted_exists = path_present(&state.join("trusted"))?;
    let ready = published || path_present(&state.join(mirrors::ENDPOINTS))?;
    let archive = path_present(&state.join(ARCHIVE))?;
    match selection {
        SyncSelection::Current { .. } => ensure!(
            !archive,
            "archive cache requires repo sync --archive-catalog"
        ),
        SyncSelection::Archive(pin) => {
            ensure!(
                archive && !published,
                "archive sync requires a dedicated cache"
            );
            ensure!(
                read_pointer(&state, ARCHIVE)? == *pin,
                "archive cache is bound to a different catalog"
            );
        }
    }
    if path_present(&state.join(PROFILE_BINDING))? {
        let SyncSelection::Current {
            binding: Some(binding),
            ..
        } = selection
        else {
            anyhow::bail!("TUF cache is managed by repo sync-profile");
        };
        ensure!(
            read_limited(directory.file(PROFILE_BINDING)?, 65)? == binding.as_bytes(),
            "TUF cache is bound to a different release profile or companion cache set"
        );
    }
    ensure!(
        read_limited(directory.file("origin")?, origin.len() as u64)? == origin.as_bytes(),
        "TUF cache was initialized with a different trust root or publisher"
    );
    ensure!(
        !ready || trusted_exists,
        "TUF cache is missing its trusted metadata"
    );
    ensure!(
        !published || path_present(&repo.join(PUBLISHER_CHECKPOINT))?,
        "TUF cache is missing its publisher catalog checkpoint"
    );
    Ok(directory)
}

// The caller holds the cache lock until promotion or failure.
fn stage_release(
    repo: &Path,
    source: &SyncSource<'_>,
    full: bool,
    selection: SyncSelection<'_>,
) -> Result<(StagedRelease, StagedMirror)> {
    stage_release_inner(repo, source, full, selection, false)
}

fn stage_release_inner(
    repo: &Path,
    source: &SyncSource<'_>,
    full: bool,
    selection: SyncSelection<'_>,
    ephemeral: bool,
) -> Result<(StagedRelease, StagedMirror)> {
    let state = repo.join(".tuf");
    let directory = initialize_cache(repo, source, &selection)?;
    let mirror = source.sources.resolve(&directory)?;
    let runtime = crate::transport::runtime()?;
    let batch = Batch::new(repo)?;
    let (release, loaded) = try_mirrors(source.publisher, &mirror, |endpoint| {
        let auth = source
            .sources
            .resolved_auth_for_endpoint(&directory, endpoint)?;
        runtime.block_on(async {
            let loaded = load_mirror(
                &state,
                &directory,
                endpoint,
                Some(source.anchor.clone()),
                auth.as_ref(),
            )
            .await?;
            prepare_objects(repo)?;
            let release = match selection {
                SyncSelection::Current {
                    required,
                    guard,
                    defer_checkpoint,
                    ..
                } => {
                    materialize(
                        repo,
                        &loaded,
                        source,
                        MaterializeOptions {
                            full,
                            required,
                            guard,
                            defer_checkpoint,
                            ephemeral,
                        },
                    )
                    .await
                }
                SyncSelection::Archive(pin) => {
                    materialize_archive(repo, &loaded, source, full, pin).await
                }
            }?;
            // The caller is about to promote what was cached. Flush whenever a
            // pointer will change, any write occurred, or a previous interrupted
            // attempt left `.sync-dirty` on disk. Skip only for ephemeral
            // scratch verification or clean unchanged syncs.
            if !ephemeral {
                let current_path = repo.join("current");
                let pointer_changed = !path_present(&current_path)?
                    || read_pointer(repo, "current").ok().as_deref()
                        != Some(release.current.as_str());
                sync_if_needed(
                    repo,
                    &batch,
                    pointer_changed,
                    loaded.wrote_any.load(Ordering::Relaxed),
                )?;
            }
            Ok((release, loaded))
        })
    })?;
    Ok((
        release,
        StagedMirror {
            mirror: loaded,
            runtime,
        },
    ))
}

/// Verify one mirror's TUF metadata from the cache's trusted state.
async fn load_mirror(
    state: &Path,
    directory: &Root,
    endpoint: &Endpoint,
    anchor: Option<Vec<u8>>,
    auth: Option<&MirrorAuth>,
) -> Result<LoadedMirror> {
    let scratch = TempDir::new_in(state)?;
    // Each attempt has its own deadline, so a stalled mirror leaves time for the next.
    let mut transport = MirrorTransport::new(
        (endpoint.metadata.scheme() == "https" || endpoint.targets.scheme() == "https")
            .then(|| -> Result<Client> { Ok(https_client_with_auth(auth)?.build()?) })
            .transpose()?,
    )?;
    let trusted = state.join("trusted");
    let trusted_exists = path_present(&trusted)?;
    let root = if trusted_exists {
        directory.dir("trusted")?;
        copy_checkpoint(&trusted, scratch.path())?;
        read_limited(directory.file("trusted/root.json")?, ROOT_LIMIT)?
    } else {
        anchor.context("TUF cache is missing its trusted metadata")?
    };
    let roles = Arc::new(RoleCache::new(state, scratch.path())?);
    transport.roles = Some(Arc::clone(&roles));
    let load = async |root: Vec<u8>| {
        RepositoryLoader::new(&root, endpoint.metadata.clone(), endpoint.targets.clone())
            .transport(transport.clone())
            .limits(TUF_LIMITS)
            .datastore(scratch.path())
            .load()
            .await
    };
    let mut result = load(root).await;
    if result.as_ref().is_err_and(|error| roles.caused(error)) {
        // A saved role may be damaged, or belong to other metadata that was
        // published under the same version. Go on from the root that the
        // first attempt reached, or this one could go back to a revoked key.
        let reached = File::open(scratch.path().join("root.json"))?;
        roles.start_over()?;
        result = load(read_limited(reached, ROOT_LIMIT)?).await;
    }
    if let Ok(verified) = &result {
        check_mirror_mode(state, verified)?;
    }
    // The library writes root, timestamp and snapshot only after verifying each role.
    // Retain that progress even when a later role or the release contents fail to download.
    if path_present(&scratch.path().join("root.json"))? {
        checkpoint(state, scratch.path(), trusted_exists)?;
    }
    let verified = result.context("verifying TUF metadata")?;
    roles.keep()?;

    let index = load_mirror_index(state, &verified).await?;
    Ok(LoadedMirror {
        verified,
        targets_base: endpoint.targets.clone(),
        transport,
        index,
        wrote_any: AtomicBool::new(false),
        _scratch: scratch,
    })
}

async fn load_mirror_index(
    state: &Path,
    verified: &Repository,
) -> Result<Option<Arc<MirrorIndexLookup>>> {
    let target_name = TargetName::new(INDEX_TARGET)?;
    let Ok(target) = verified.targets().signed.find_target(&target_name, false) else {
        return Ok(None);
    };
    ensure!(
        target.length <= INDEX_LIMIT,
        MirrorContent(format!(
            "signed mirror object index exceeds {INDEX_LIMIT} bytes"
        ))
    );
    let expected_hash = hex::encode(target.hashes.sha256.as_ref());
    if let Ok(state_root) = Root::open(state)
        && let Ok(index_root) = state_root.subdir("index")
        && let Ok(file) = index_root.file(&expected_hash)
        && file.metadata().is_ok_and(|m| m.len() == target.length)
        && let Ok(bytes) = read_limited(file, INDEX_LIMIT)
        && digest(&bytes) == expected_hash
        && let Ok(index) = MirrorIndex::decode(&bytes)
    {
        return Ok(Some(Arc::new(index.lookup()?)));
    }
    let mut bytes = Vec::with_capacity(target.length as usize);
    download_target(verified, INDEX_TARGET, &target_name, target, &mut bytes).await?;
    let index = MirrorIndex::decode(&bytes).map_err(|err| {
        anyhow::Error::new(MirrorContent(format!("invalid {INDEX_TARGET}: {err:#}")))
    })?;
    let lookup = Arc::new(index.lookup()?);
    if let Ok(state_root) = Root::open(state) {
        let _ = rustix::fs::mkdirat(
            state_root.as_file(),
            "index",
            rustix::fs::Mode::from_raw_mode(0o700),
        );
        if let Ok(index_root) = state_root.subdir("index") {
            let dir_path = Root::fd_path(index_root.as_file());
            let _ = write_atomic(&dir_path.join(&expected_hash), &bytes, false);
            if let Ok(entries) = std::fs::read_dir(&dir_path) {
                for entry in entries.flatten() {
                    if let Ok(name) = entry.file_name().into_string()
                        && name != expected_hash
                        && validate_digest(&name).is_ok()
                    {
                        let _ = rustix::fs::unlinkat(
                            index_root.as_file(),
                            &name,
                            rustix::fs::AtFlags::empty(),
                        );
                    }
                }
            }
        }
    }
    Ok(Some(lookup))
}

fn check_mirror_mode(state: &Path, verified: &Repository) -> Result<()> {
    let targets = &verified.targets().signed;
    if path_present(&state.join(ARCHIVE))? {
        ensure!(
            targets
                .find_target(&TargetName::new("current")?, false)
                .is_err(),
            "archive mirror advertises a live catalog"
        );
        let pin = read_pointer(state, ARCHIVE)?;
        let marker = format!("{pin}\n");
        let size = marker.len() as u64;
        checked_target(
            verified,
            ARCHIVE,
            size,
            Some(&digest(marker.as_bytes())),
            Some(size),
        )
        .with_context(|| format!("checking the signed archive marker for catalog {pin}"))?;
    } else {
        ensure!(
            targets
                .find_target(&TargetName::new(ARCHIVE)?, false)
                .is_err(),
            "archive mirror requires repo sync --archive-catalog"
        );
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(crate) struct DeltaBase<'a> {
    pub path: &'a str,
    pub hash: &'a str,
    pub length: u64,
}

pub(crate) fn fetch_payloads<'a>(
    publisher: &Publisher,
    root: &Root,
    blobs: impl IntoIterator<Item = (&'a str, u64, Option<DeltaBase<'a>>)>,
) -> Result<()> {
    fetch_payload_set(
        &publisher.repo,
        &publisher.name,
        &publisher.key,
        blobs,
        Some(root),
    )
}

pub(crate) fn fetch_repository_payloads(
    repo: &Path,
    publisher: &str,
    key: &[u8],
    blobs: BTreeMap<&str, u64>,
) -> Result<()> {
    fetch_payload_set(
        repo,
        publisher,
        key,
        blobs.into_iter().map(|(hash, length)| (hash, length, None)),
        None,
    )
}

fn fetch_payload_set<'a>(
    repo: &Path,
    publisher: &str,
    key: &[u8],
    blobs: impl IntoIterator<Item = (&'a str, u64, Option<DeltaBase<'a>>)>,
    root: Option<&Root>,
) -> Result<()> {
    let mut missing: Vec<_> = blobs.into_iter().collect();
    if path_present(repo)? {
        let store = super::pack_cache::PayloadStore::open(repo)?;
        let check_items: Vec<(&str, u64)> = missing
            .iter()
            .map(|&(hash, length, _)| (hash, length))
            .collect();
        let mut cached = store.check_blobs(&check_items)?.into_iter();
        missing.retain(|_| cached.next() == Some(false));
    } else {
        for &(hash, _, _) in &missing {
            validate_digest(hash)?;
        }
    }
    if missing.is_empty() {
        if path_present(&repo.join(SYNC_DIRTY))? {
            let _lock = lock_repo(repo)?;
            sync_if_needed(repo, &Batch::new(repo)?, false, false)?;
        }
        return Ok(());
    }
    let state = repo.join(".tuf");
    ensure!(
        path_present(&state)?,
        "payload {} is missing or damaged and the repository has no TUF mirror",
        missing[0].0
    );
    let _lock = lock_repo(repo)?;
    let directory = open_state(repo)?;
    check_cache_origin(&directory, publisher, key)?;
    let mirror = Mirror::read(&directory)?;
    let batch = Batch::new(repo)?;
    let local_list = root.map(|root| {
        mirrors::local_list_path(&image_config_dir(&Root::fd_path(root.as_file())), publisher)
    });
    let runtime = crate::transport::runtime()?;
    let mut wrote_any = false;
    try_mirrors(publisher, &mirror, |endpoint| {
        let auth = MirrorSources::resolve_fetch_auth(&directory, endpoint, local_list.as_deref())?;
        runtime.block_on(async {
            let loaded = load_mirror(&state, &directory, endpoint, None, auth.as_ref()).await?;
            let store = super::pack_cache::PayloadStore::open(repo)?;
            let check_items: Vec<(&str, u64)> = missing
                .iter()
                .map(|&(hash, length, _)| (hash, length))
                .collect();
            let already_cached = store.check_blobs(&check_items)?;
            let mut full = Vec::new();
            for (&(hash, length, base), is_cached) in missing.iter().zip(already_cached) {
                // An earlier mirror may have delivered it before failing.
                if is_cached {
                    continue;
                }
                if let (Some(root), Some(base)) = (root, base)
                    && try_delta(&loaded, repo, &store, root, base, hash, length)
                        .await
                        .is_ok()
                {
                    continue;
                }
                full.push((hash, length));
            }
            loaded.fetch_payloads(repo, full).await?;
            wrote_any |= loaded.wrote_any.load(Ordering::Relaxed);
            Ok(())
        })
    })?;
    sync_if_needed(repo, &batch, false, wrote_any)?;
    Ok(())
}

async fn try_delta(
    mirror: &LoadedMirror,
    repo: &Path,
    store: &super::pack_cache::PayloadStore,
    image: &Root,
    base: DeltaBase<'_>,
    hash: &str,
    length: u64,
) -> Result<()> {
    ensure!(base.hash != hash, "delta base and result are identical");
    validate_digest(base.hash)?;
    let name = delta::target_name(base.hash, hash);
    // Check whether the mirror actually advertises a smaller delta BEFORE
    // opening and hashing the local base file or creating a temp patch file.
    enum DeltaSource<'a> {
        Index(&'a StandaloneRecord),
        Legacy(TargetName, &'a tough::schema::Target),
    }
    let delta_source = if let Some(index) = &mirror.index {
        let delta_rec = index
            .find_delta(&name)
            .context("delta not listed in mirror index")?;
        ensure!(
            delta_rec.stored_length <= delta::patch_limit(length),
            "delta exceeds patch limit"
        );
        let full_wire_len = match index.find(ObjectKind::Blobs, hash)? {
            Some(ObjectLocation::Standalone(idx)) => index.index.standalone[idx].stored_length,
            Some(ObjectLocation::Packed { length: len, .. }) => len,
            None => anyhow::bail!("missing payload in mirror index"),
        };
        ensure!(
            delta_rec.stored_length < full_wire_len,
            "delta is no smaller than the full payload"
        );
        DeltaSource::Index(delta_rec)
    } else {
        let (target_name, target) = checked_target(
            &mirror.verified,
            &name,
            delta::patch_limit(length),
            None,
            None,
        )?;
        let full = checked_payload_target(&mirror.verified, hash, length)?;
        ensure!(
            target.length < full.metadata.length,
            "delta is no smaller than the full payload"
        );
        DeltaSource::Legacy(target_name, target)
    };
    let base_file = store
        .open_blob_file(base.hash, base.length)
        .or_else(|_| delta::verified_file(image.file(base.path)?, base.hash, base.length))?;
    let parent = repo.join("blobs");
    let mut patch = NamedTempFile::new_in(&parent)?;
    match delta_source {
        DeltaSource::Index(delta_rec) => {
            mirror
                .download_served_file(
                    &delta_rec.served_name(),
                    delta_rec.stored_length,
                    Some(&delta_rec.stored_sha256),
                    &mut patch,
                )
                .await?;
        }
        DeltaSource::Legacy(target_name, target) => {
            download_target(&mirror.verified, &name, &target_name, target, &mut patch).await?;
        }
    }
    let mut result = NamedTempFile::new_in(&parent)?;
    delta::reconstruct(
        &base_file,
        base.length,
        std::io::BufReader::new(patch.reopen()?),
        &mut result,
        length,
    )?;
    result.as_file_mut().rewind()?;
    mirror.mark_dirty(repo)?;
    ensure!(
        digest_reader(result.as_file_mut())? == hash,
        "reconstructed payload digest mismatch"
    );
    result.persist(parent.join(hash))?;
    Ok(())
}

struct PayloadTarget<'a> {
    name: String,
    tuf_name: TargetName,
    metadata: &'a tough::schema::Target,
    compressed: bool,
}

fn checked_payload_target<'a>(
    verified: &'a Repository,
    hash: &str,
    length: u64,
) -> Result<PayloadTarget<'a>> {
    validate_digest(hash)?;
    let name = compressed_payload_name(hash);
    let tuf_name = TargetName::new(name.as_str())?;
    if let Ok(metadata) = verified.targets().signed.find_target(&tuf_name, false) {
        ensure!(
            metadata.length > 0 && metadata.length < length,
            "invalid signed length for {name}"
        );
        return Ok(PayloadTarget {
            name,
            tuf_name,
            metadata,
            compressed: true,
        });
    }

    let name = format!("blobs/{hash}");
    let (tuf_name, metadata) = checked_target(verified, &name, length, Some(hash), Some(length))?;
    Ok(PayloadTarget {
        name,
        tuf_name,
        metadata,
        compressed: false,
    })
}

async fn fetch_verified_payload(
    verified: &Repository,
    repo: &Path,
    hash: &str,
    length: u64,
) -> Result<()> {
    let target = checked_payload_target(verified, hash, length)?;
    let parent = repo.join("blobs");
    let destination = parent.join(hash);
    let mut result = NamedTempFile::new_in(&parent)?;
    if target.compressed {
        let mut compressed = spooled_tempfile_in(COMPRESSED_IN_MEMORY, &parent);
        download_target(
            verified,
            &target.name,
            &target.tuf_name,
            target.metadata,
            &mut compressed,
        )
        .await?;
        let digest = hash.to_owned();
        result = blocking(move || {
            compressed.rewind()?;
            copy_compressed_payload(compressed, result.as_file_mut(), &digest, length)
                .with_context(|| format!("decoding {}", target.name))?;
            Ok(result)
        })
        .await?;
    } else {
        download_target(
            verified,
            &target.name,
            &target.tuf_name,
            target.metadata,
            &mut result,
        )
        .await?;
    }
    // Not on the other thread: it goes on after a failed fetch is dropped, and
    // could replace a payload that a later fetch has flushed already.
    result.persist(destination)?;
    Ok(())
}

/// Hash or decode on another thread, so that downloads go on meanwhile.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work).await?
}

struct TrackedReader<R> {
    inner: R,
    local_error: Option<std::io::Error>,
}

impl<R: Read> Read for TrackedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self.inner.read(buf) {
            Ok(n) => Ok(n),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => Err(err),
            Err(err) => {
                self.local_error = Some(err);
                Err(std::io::Error::other("local read failed"))
            }
        }
    }
}

struct TrackedWriter<W> {
    inner: W,
    local_error: Option<std::io::Error>,
}

impl<W: Write> Write for TrackedWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self.inner.write(buf) {
            Ok(n) => Ok(n),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => Err(err),
            Err(err) => {
                self.local_error = Some(err);
                Err(std::io::Error::other("local write failed"))
            }
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self.inner.flush() {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => Err(err),
            Err(err) => {
                self.local_error = Some(err);
                Err(std::io::Error::other("local flush failed"))
            }
        }
    }
}

pub(crate) fn copy_compressed_payload(
    source: impl Read,
    destination: &mut File,
    hash: &str,
    length: u64,
) -> Result<()> {
    let mut tracked_src = TrackedReader {
        inner: source,
        local_error: None,
    };
    let mut tracked_dst = TrackedWriter {
        inner: destination,
        local_error: None,
    };
    let mut hashing = Hashing::new(&mut tracked_dst);
    let decode_res = decode_payload(&mut tracked_src, &mut hashing, hash, length);
    let actual = hashing.finish().sha256;
    if let Err(err) = decode_res {
        if let Some(local) = tracked_src
            .local_error
            .take()
            .or_else(|| tracked_dst.local_error.take())
        {
            return Err(local.into());
        }
        return Err(MirrorContent(format!("{err:#}")).into());
    }
    ensure!(
        actual == hash,
        MirrorContent(format!("decompressed payload digest mismatch for {hash}"))
    );
    Ok(())
}

/// Check a compressed payload without storing what it decodes to.
pub(super) fn check_compressed_payload(source: impl Read, hash: &str, length: u64) -> Result<()> {
    let mut decoded = Hashing::new(std::io::sink());
    decode_payload(source, &mut decoded, hash, length)?;
    ensure!(
        decoded.finish().sha256 == hash,
        "decompressed payload digest mismatch for {hash}"
    );
    Ok(())
}

fn decode_payload(
    mut source: impl Read,
    destination: &mut impl Write,
    hash: &str,
    length: u64,
) -> Result<()> {
    crate::io_util::decompress_stream(
        &mut source,
        destination,
        Some(PAYLOAD_ZSTD_WINDOW_LOG),
        length,
        true,
    )
    .with_context(|| format!("decompressed payload length mismatch for {hash}"))?;
    Ok(())
}

pub(in crate::repo) fn fetch_source_archives(
    repo: &Path,
    publisher: &str,
    key: &[u8],
    destination: &Root,
    missing: Vec<&FileDigest>,
) -> Result<()> {
    let state = repo.join(".tuf");
    ensure!(
        path_present(&state)?,
        "source archive object {} is missing and the repository has no TUF mirror",
        missing[0].sha256
    );
    let _lock = lock_repo(repo)?;
    let directory = open_state(repo)?;
    check_cache_origin(&directory, publisher, key)?;
    let mirror = Mirror::read(&directory)?;
    let runtime = crate::transport::runtime()?;
    try_mirrors(publisher, &mirror, |endpoint| {
        let auth = MirrorSources::resolve_fetch_auth(&directory, endpoint, None)?;
        runtime.block_on(async {
            let loaded = load_mirror(&state, &directory, endpoint, None, auth.as_ref()).await?;
            let output = Root::fd_path(destination.as_file());
            let loaded = &loaded;
            let output = &output;
            // An earlier mirror may have delivered some before failing.
            let mut wanted = Vec::new();
            for &pin in &missing {
                if !source_archive::contains(destination, pin)? {
                    wanted.push(pin);
                }
            }
            stream::iter(wanted)
                .map(|pin| async move {
                    let mut temp = NamedTempFile::new_in(output)?;
                    if let Some(index) = &loaded.index {
                        loaded.verify_source_archive_listed(&pin.sha256, pin.size)?;
                        let Some(ObjectLocation::Standalone(idx)) =
                            index.find(ObjectKind::SourceArchives, &pin.sha256)?
                        else {
                            anyhow::bail!(
                                "missing archived source {} in signed mirror index",
                                pin.sha256
                            );
                        };
                        let rec = &index.index.standalone[idx];
                        loaded
                            .download_served_file(
                                &rec.served_name(),
                                rec.stored_length,
                                Some(&rec.stored_sha256),
                                &mut temp,
                            )
                            .await?;
                    } else {
                        let name = format!("{}/{}", source_archive::OBJECTS, pin.sha256);
                        let (target_name, target) = checked_target(
                            &loaded.verified,
                            &name,
                            pin.size,
                            Some(&pin.sha256),
                            Some(pin.size),
                        )
                        .with_context(|| {
                            format!("checking archived source {} on the mirror", pin.sha256)
                        })?;
                        download_target(&loaded.verified, &name, &target_name, target, &mut temp)
                            .await?;
                    }
                    publish_verified(destination, temp, pin)
                })
                .buffer_unordered(DOWNLOADS)
                .try_for_each(|()| async { Ok(()) })
                .await
        })
    })
}

/// Require the cache to belong to `publisher` and the trust root history of
/// `key`. The cache records the history's genesis, not the pin itself, so it
/// stays usable as the pin advances through trust root rotations.
fn check_cache_origin(directory: &Root, publisher: &str, key: &[u8]) -> Result<()> {
    let identity = format!("\n{publisher}\n{}\n", crate::repo::trust_root_genesis(key)?);
    let origin = String::from_utf8(read_limited(
        directory.file("origin")?,
        (CACHE_FORMAT.len() + 64 + identity.len()) as u64,
    )?)?;
    let anchor = origin
        .strip_prefix(CACHE_FORMAT)
        .context("unsupported TUF cache format (pre-release v1 mirror caches must be removed and re-synced against v2 mirrors)")?
        .strip_suffix(&identity)
        .context("TUF cache is configured for a different publisher or key")?;
    validate_digest(anchor)
}

struct MaterializeOptions<'a> {
    full: bool,
    required: &'a [&'a CatalogPin],
    guard: Option<&'a ImageGuard>,
    defer_checkpoint: bool,
    ephemeral: bool,
}

async fn materialize(
    repo: &Path,
    mirror: &LoadedMirror,
    source: &SyncSource<'_>,
    options: MaterializeOptions<'_>,
) -> Result<StagedRelease> {
    let MaterializeOptions {
        full,
        required,
        guard,
        defer_checkpoint,
        ephemeral,
    } = options;
    let verified = &mirror.verified;
    let publisher = source.publisher;
    let key = &source.key;
    let batch = Batch::new(repo)?;
    let (current_name, current_target) = checked_target(verified, "current", 65, None, None)?;
    let current_sha256 = hex::encode(current_target.hashes.sha256.as_ref());
    let hash = if cached_object(repo, "current", &current_sha256, current_target.length)? {
        let bytes = read_limited(File::open(repo.join("current"))?, 65)?;
        parse_current(&String::from_utf8(bytes)?)?
    } else {
        let mut bytes = Vec::with_capacity(current_target.length as usize);
        download_target(
            verified,
            "current",
            &current_name,
            current_target,
            &mut bytes,
        )
        .await?;
        parse_current(&String::from_utf8(bytes)?)?
    };
    let signed_mirrors = signed_mirror_list(verified, repo).await?;
    fetch_catalog(mirror, repo, &hash).await?;
    // A current catalog becomes the rollback anchor, so its trust root must
    // be unexpired. Retained and archived catalogs are historical pins.
    let catalog = read_fresh_catalog(repo, &hash, publisher, key)?;
    if let Some(guard) = guard {
        guard.check(repo, source, &hash, &catalog)?;
    }
    let checkpoint = repo.join(PUBLISHER_CHECKPOINT);
    let trusted = path_present(&checkpoint)?
        .then(|| read_pointer(repo, PUBLISHER_CHECKPOINT))
        .transpose()?;
    if trusted.as_deref() != Some(&hash) {
        if let Some(previous) = trusted {
            read_catalog(repo, &previous, publisher, key)?.check_successor(&catalog)?;
        }
        // Remember the signed catalog even when its payloads cannot be fetched.
        if !defer_checkpoint {
            if !ephemeral {
                // Pointer is advancing: always make all cached objects durable
                // before recording the new checkpoint, and reset `wrote_any` so
                // later writes in this sync recreate `.sync-dirty`.
                sync_if_needed(repo, &batch, true, mirror.wrote_any.load(Ordering::Relaxed))?;
                mirror.wrote_any.store(false, Ordering::Relaxed);
            }
            record_catalog_checkpoint(repo, &hash)?;
        }
    }
    for pin in required.iter().filter(|pin| pin.sha256 == hash) {
        pin.check_lineage(&catalog)?;
    }
    cache_file_index(mirror, repo, &catalog).await?;
    let mut entries = BTreeMap::new();
    let mut attestations = BTreeSet::new();
    let mut rebuild_objects = BTreeMap::new();
    let mut retained_hashes = Vec::new();
    if verified
        .targets()
        .signed
        .find_target(&TargetName::new(RETAINED)?, false)
        .is_ok()
    {
        let file = download(verified, RETAINED, repo, RETAINED_LIMIT, None, None)
            .await?
            .context("missing retained catalog list download")?;
        let document = String::from_utf8(read_limited(file.reopen()?, RETAINED_LIMIT)?)?;
        let retained = retained_catalogs(document.lines(), &hash)?;
        for pin in retained {
            fetch_catalog(mirror, repo, pin).await?;
            let previous = read_catalog(repo, pin, publisher, key)?;
            previous.check_successor(&catalog).with_context(|| {
                format!("checking retained catalog {pin} against current {hash}")
            })?;
            for required in required.iter().filter(|required| required.sha256 == pin) {
                required.check_lineage(&previous)?;
            }
            cache_file_index(mirror, repo, &previous).await?;
            collect_rebuild_objects(&previous, &mut rebuild_objects, &mut attestations);
            entries.extend(previous.entries);
            attestations.extend(previous.attestations.into_values());
            retained_hashes.push(pin.to_owned());
        }
    }
    for pin in required {
        ensure!(
            pin.sha256 == hash || retained_hashes.contains(&pin.sha256),
            MirrorContent(format!(
                "mirror for {publisher} does not advertise required catalog {} as current or retained",
                pin.sha256
            ))
        );
    }
    collect_rebuild_objects(&catalog, &mut rebuild_objects, &mut attestations);
    entries.extend(catalog.entries.clone());
    attestations.extend(catalog.attestations.values().cloned());
    cache_release_metadata_and_objects(
        mirror,
        repo,
        publisher,
        &catalog,
        ReleaseMetadataSet {
            rebuild_objects,
            entries,
            attestations,
        },
        full,
    )
    .await?;
    Ok(StagedRelease {
        current: hash,
        retained: retained_hashes,
        signed_mirrors,
    })
}

/// Read the publisher's verified mirror list for the next mirror resolution.
/// An invalid list is the publisher's mistake, not the mirror's, so it is
/// ignored with a warning instead of failing the sync.
async fn signed_mirror_list(verified: &Repository, repo: &Path) -> Result<SignedMirrors> {
    let listed = verified
        .targets()
        .signed
        .find_target(&TargetName::new(SIGNED_MIRRORS_TARGET)?, false)
        .is_ok();
    if listed {
        let file = download(
            verified,
            SIGNED_MIRRORS_TARGET,
            repo,
            SIGNED_MIRRORS_LIMIT,
            None,
            None,
        )
        .await?
        .context("missing signed mirror list download")?;
        let bytes = read_limited(file.reopen()?, SIGNED_MIRRORS_LIMIT)?;
        match check_signed_list(&bytes) {
            Ok(_) => return Ok(SignedMirrors::Listed(bytes)),
            Err(error) => eprintln!("Warning: ignoring the publisher's mirror list: {error:#}"),
        }
    }
    Ok(SignedMirrors::Absent)
}

async fn materialize_archive(
    repo: &Path,
    mirror: &LoadedMirror,
    source: &SyncSource<'_>,
    full: bool,
    hash: &str,
) -> Result<StagedRelease> {
    fetch_catalog(mirror, repo, hash).await?;
    let catalog = read_catalog(repo, hash, source.publisher, &source.key)?;
    cache_file_index(mirror, repo, &catalog).await?;
    let mut rebuild_objects = BTreeMap::new();
    let mut attestations = BTreeSet::new();
    collect_rebuild_objects(&catalog, &mut rebuild_objects, &mut attestations);
    attestations.extend(catalog.attestations.values().cloned());
    let entries = catalog.entries.clone();
    cache_release_metadata_and_objects(
        mirror,
        repo,
        source.publisher,
        &catalog,
        ReleaseMetadataSet {
            rebuild_objects,
            entries,
            attestations,
        },
        full,
    )
    .await?;
    Ok(StagedRelease {
        current: hash.to_owned(),
        retained: Vec::new(),
        signed_mirrors: SignedMirrors::Unchanged,
    })
}

/// Fetch a signed catalog root and the shards it commits to. Shards already
/// cached under their digest are not transferred again.
async fn fetch_catalog(mirror: &LoadedMirror, repo: &Path, hash: &str) -> Result<()> {
    mirror
        .fetch_objects_batch(
            repo,
            vec![WantedObject {
                kind: ObjectKind::Catalogs,
                hash: hash.to_owned(),
                limit: CATALOG_ROOT_LIMIT,
                exact_len: None,
            }],
            true,
        )
        .await?;
    let shards = catalog_shards(repo, hash)?;
    let wanted = shards
        .into_iter()
        .map(|shard| WantedObject {
            kind: ObjectKind::CatalogShards,
            hash: shard,
            limit: SHARD_LIMIT,
            exact_len: None,
        })
        .collect();
    mirror.fetch_objects_batch(repo, wanted, true).await
}

async fn cache_file_index(mirror: &LoadedMirror, repo: &Path, catalog: &Catalog) -> Result<()> {
    let wanted = catalog
        .file_indexes()
        .into_iter()
        .map(|hash| WantedObject {
            kind: ObjectKind::FileIndexes,
            hash,
            limit: FILE_INDEX_LIMIT,
            exact_len: None,
        })
        .collect();
    mirror.fetch_objects_batch(repo, wanted, true).await
}

struct ReleaseMetadataSet {
    rebuild_objects: BTreeMap<String, u64>,
    entries: BTreeMap<String, CatalogEntry>,
    attestations: BTreeSet<String>,
}

async fn cache_release_metadata_and_objects(
    mirror: &LoadedMirror,
    repo: &Path,
    publisher: &str,
    catalog: &Catalog,
    objects: ReleaseMetadataSet,
    full: bool,
) -> Result<()> {
    let ReleaseMetadataSet {
        rebuild_objects,
        entries,
        attestations,
    } = objects;
    // Batch all package-level metadata (manifests, attestations, build-inputs)
    // together so shared metadata packs are downloaded at most once.
    let mut meta = Vec::with_capacity(rebuild_objects.len() + entries.len() + attestations.len());
    for (hash, limit) in rebuild_objects {
        meta.push(WantedObject {
            kind: ObjectKind::BuildInputs,
            hash,
            limit,
            exact_len: None,
        });
    }
    for entry in entries.values() {
        meta.push(WantedObject {
            kind: ObjectKind::Manifests,
            hash: entry.manifest_digest().to_owned(),
            limit: MANIFEST_LIMIT,
            exact_len: None,
        });
    }
    for sha256 in attestations {
        meta.push(WantedObject {
            kind: ObjectKind::Attestations,
            hash: sha256,
            limit: ATTESTATION_LIMIT,
            exact_len: None,
        });
    }
    mirror.fetch_objects_batch(repo, meta, false).await?;

    if catalog.source_archives_required {
        let recipes: BTreeMap<_, _> = catalog
            .build_inputs
            .values()
            .map(|inputs| (&inputs.recipe, inputs))
            .collect();
        let recipes: Vec<_> = recipes.into_values().collect();
        parallel::map(&recipes, |inputs| {
            for pin in source_archive::archived_pins(repo, inputs)? {
                mirror
                    .verify_source_archive_listed(&pin.sha256, pin.size)
                    .with_context(|| {
                        format!(
                            "checking required archived source {} on the mirror",
                            pin.sha256
                        )
                    })?;
            }
            Ok(())
        })?;
    }

    let payloads = catalog_payloads(repo, publisher, &entries)?;
    if full {
        mirror
            .fetch_payloads(
                repo,
                payloads
                    .iter()
                    .map(|(hash, length)| (hash.as_str(), *length)),
            )
            .await?;
    } else {
        let payloads: Vec<_> = payloads.iter().collect();
        parallel::map(&payloads, |&(sha256, length)| {
            mirror.verify_payload_listed(sha256, *length)
        })?;
    }
    Ok(())
}

fn collect_rebuild_objects(
    catalog: &Catalog,
    objects: &mut BTreeMap<String, u64>,
    attestations: &mut BTreeSet<String>,
) {
    for (id, inputs) in &catalog.build_inputs {
        for (hash, limit) in inputs.objects() {
            objects
                .entry(hash.to_owned())
                .and_modify(|current| *current = (*current).min(limit))
                .or_insert(limit);
        }
        if let Some((_, Some(hash))) = catalog.package_record(id) {
            // Include admitted evidence for withdrawn rebuilds in a fresh cache.
            attestations.insert(hash.to_owned());
        }
    }
}

fn record_catalog_checkpoint(repo: &Path, hash: &str) -> Result<()> {
    write_atomic(
        &repo.join(PUBLISHER_CHECKPOINT),
        format!("{hash}\n").as_bytes(),
        false,
    )
}

/// Cache a metadata object without flushing it: `stage_release` does that
/// once for all of them, before a pointer leads to any.
async fn fetch_object(
    verified: &Repository,
    repo: &Path,
    kind: &str,
    hash: &str,
    limit: u64,
    length: Option<u64>,
) -> Result<()> {
    validate_digest(hash)?;
    let name = format!("{kind}/{hash}");
    if let Some(file) = download(verified, &name, repo, limit, Some(hash), length).await? {
        // A verified download may repair a corrupted object at this digest.
        file.persist(repo.join(name))?;
    }
    Ok(())
}

fn checked_target<'a>(
    verified: &'a Repository,
    name: &str,
    limit: u64,
    hash: Option<&str>,
    length: Option<u64>,
) -> Result<(TargetName, &'a tough::schema::Target)> {
    let target_name = TargetName::new(name.replace('/', "-"))?;
    let target = verified
        .targets()
        .signed
        .find_target(&target_name, false)
        .with_context(|| format!("checking TUF target {name}"))?;
    ensure!(
        target.length <= limit && length.is_none_or(|length| target.length == length),
        "invalid signed length for {name}"
    );
    let signed_hash = hex::encode(target.hashes.sha256.as_ref());
    ensure!(
        hash.is_none_or(|hash| hash == signed_hash),
        "signed digest mismatch for {name}"
    );
    Ok((target_name, target))
}

pub(crate) fn cached_object(repo: &Path, name: &str, hash: &str, length: u64) -> Result<bool> {
    if !path_present(repo)? {
        return Ok(false);
    }
    if name.strip_prefix("blobs/") == Some(hash) {
        return super::pack_cache::PayloadStore::open(repo)?.contains_blob(hash, length);
    }
    let repo_dir = crate::io_util::RepoDir::open(repo)?;
    cached_object_in(&repo_dir, name, hash, length)
}

fn cached_object_in(
    repo_dir: &crate::io_util::RepoDir,
    name: &str,
    hash: &str,
    length: u64,
) -> Result<bool> {
    let Some(existing) = repo_dir.optional_file(name)? else {
        return Ok(false);
    };
    Ok(existing.metadata()?.len() == length
        && digest_reader(existing.take(length.saturating_add(1)))? == hash)
}

async fn download(
    verified: &Repository,
    name: &str,
    repo: &Path,
    limit: u64,
    hash: Option<&str>,
    length: Option<u64>,
) -> Result<Option<NamedTempFile>> {
    let (target_name, target) = checked_target(verified, name, limit, hash, length)?;
    if let Some(hash) = hash
        && cached_object(repo, name, hash, target.length)?
    {
        return Ok(None);
    }

    let parent = Path::new(name).parent().context("missing target parent")?;
    let mut file = NamedTempFile::new_in(repo.join(parent))?;
    download_target(verified, name, &target_name, target, &mut file).await?;
    Ok(Some(file))
}

async fn download_target(
    verified: &Repository,
    name: &str,
    target_name: &TargetName,
    target: &tough::schema::Target,
    output: &mut impl Write,
) -> Result<()> {
    let stream = verified
        .read_target(target_name)
        .await?
        .ok_or_else(|| MirrorContent(format!("missing TUF target {name}")))?;
    pin_mut!(stream);
    let mut written = 0u64;
    while let Some(bytes) = stream
        .try_next()
        .await
        .with_context(|| format!("reading target {name}"))?
    {
        written = written
            .checked_add(bytes.len() as u64)
            .filter(|length| *length <= target.length)
            .ok_or_else(|| MirrorContent(format!("download exceeds signed length for {name}")))?;
        output.write_all(&bytes)?;
    }
    ensure!(
        written == target.length,
        MirrorContent(format!("short download for {name}"))
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tough::IntoVec;

    fn classify_fetch(url: Url) -> RefreshFailure {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let transport = MirrorTransport::new(None).unwrap();
        let error = runtime
            .block_on(async { transport.fetch(url).await?.into_vec().await })
            .unwrap_err();
        classify_refresh_failure(&anyhow::Error::new(error).context("refreshing publisher extras"))
    }

    #[test]
    fn a_clock_moved_back_neither_freshens_a_cache_nor_revives_a_trust_root() -> Result<()> {
        assert_eq!(refresh_age(1_000, 400), Some(600));
        assert_eq!(refresh_age(400, 1_000), None);
        assert_eq!(known_time(400, Some(1_000))?.as_second(), 1_000);
        assert_eq!(known_time(1_000, Some(400))?.as_second(), 1_000);
        assert_eq!(known_time(1_000, None)?.as_second(), 1_000);
        Ok(())
    }

    #[test]
    fn a_lagging_mirror_with_an_expired_trust_root_fails_over() -> Result<()> {
        let mirror = Mirror::from_base("https://replica.example/")?
            .with_fallbacks(&["https://origin.example/".to_owned()])?;
        let expired = || {
            anyhow::Error::new(TrustRootExpired {
                version: 1,
                publisher: "example".into(),
                expires: "2026-01-01T00:00:00Z".into(),
            })
            .context("reading the current catalog")
        };
        let mut tried = Vec::new();
        let served = try_mirrors("example", &mirror, |endpoint| {
            tried.push(endpoint.to_string());
            if tried.len() == 1 {
                Err(expired())
            } else {
                Ok("renewed")
            }
        })?;
        assert_eq!(served, "renewed");
        assert_eq!(tried.len(), 2);

        // When every mirror lags, the failure is expiry, which a deferral
        // policy may accept, rather than a security failure.
        let error =
            try_mirrors("example", &mirror, |_| -> Result<()> { Err(expired()) }).unwrap_err();
        assert!(matches!(
            classify_refresh_failure(&error),
            RefreshFailure::Expired
        ));
        Ok(())
    }

    #[test]
    fn a_role_that_cannot_be_saved_is_still_served() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let served = dir.path().join("7.targets.json");
        std::fs::write(&served, "role")?;
        let saved = dir.path().join("roles");
        std::fs::create_dir(&saved)?;
        std::fs::write(saved.join("6.targets.json"), "old")?;
        let scratch = tempfile::tempdir_in(&dir)?;
        let roles = Arc::new(RoleCache::new(dir.path(), scratch.path())?);
        // The name is taken, so the download cannot be saved.
        std::fs::create_dir(roles.next.join("7.targets.json"))?;
        let mut transport = MirrorTransport::new(None)?;
        transport.roles = Some(Arc::clone(&roles));

        let url = Url::from_file_path(&served).unwrap();
        let bytes = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async { transport.fetch(url).await?.into_vec().await })?;
        assert_eq!(bytes, b"role");
        roles.keep()?;
        assert!(saved.join("6.targets.json").exists());
        Ok(())
    }

    #[test]
    fn oversized_metadata_is_never_deferred_as_an_outage() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("snapshot.json");
        std::fs::write(&path, vec![b' '; ROLE_LIMIT as usize + 1])?;
        let oversized = Url::from_file_path(&path).unwrap();
        assert!(matches!(
            classify_fetch(oversized),
            RefreshFailure::Security
        ));
        let missing = Url::from_file_path(dir.path().join("timestamp.json")).unwrap();
        assert!(matches!(
            classify_fetch(missing),
            RefreshFailure::Unavailable
        ));
        Ok(())
    }
}
