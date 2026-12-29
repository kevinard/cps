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
    Batch, CATALOG_ROOT_LIMIT, Catalog, CatalogEntry, CatalogPin, FILE_INDEX_LIMIT,
    FILE_INDEX_OBJECTS, MANIFEST_LIMIT, Published, Root, SHARD_LIMIT, SHARD_OBJECTS,
    catalog_shards, current_trust_root, lock_repo, parse_current, path_present, prepare_objects,
    read_catalog, read_current, read_fresh_catalog, read_limited, read_pointer, read_trust_root,
    rebuild, source_archive, write_atomic,
};

use crate::attestation::ATTESTATION_LIMIT;
use crate::repo::keys::trust::TrustRootExpired;

use super::{
    ARCHIVE, DOWNLOADS, Hashing, MAX_RETAINED, PAYLOAD_ZSTD_WINDOW_LOG, PUBLISHER_NAME_TARGET,
    RETAINED, ROLE_LIMIT, ROOT_LIMIT, TIMESTAMP_LIMIT, TRUST_ROOT_TARGET, TUF_LIMITS,
    catalog_payloads, compressed_payload_name, delta, read_tuf_root,
};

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
const COMPRESSED_IN_MEMORY: usize = 1 << 20;
const CACHE_FORMAT: &str = "cps mirror cache v1\n";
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

    /// The file name of a versioned targets role, such as `7.objects-a.json`.
    fn role_name(url: &Url) -> Option<&str> {
        let name = url.path_segments()?.next_back()?;
        let (version, role) = name.strip_suffix(".json")?.split_once('.')?;
        (!version.is_empty()
            && version.bytes().all(|byte| byte.is_ascii_digit())
            && (role == "targets" || role.starts_with("objects-"))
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
        "unsupported TUF cache format"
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
            stage_release(repo, &source, !index_only, SyncSelection::Archive(catalog))?;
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
    sync_current_locked(repo, &source, !index_only, &pins, guard.as_ref())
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

struct StagedMirror {
    verified: Repository,
    _scratch: TempDir,
    runtime: tokio::runtime::Runtime,
}

impl StagedMirror {
    fn fetch_payloads(&self, repo: &Path, blobs: &BTreeMap<String, u64>) -> Result<()> {
        let batch = Batch::new(repo)?;
        self.runtime.block_on(fetch_verified_payloads(
            &self.verified,
            repo,
            blobs.iter().map(|(hash, length)| (hash.as_str(), *length)),
        ))?;
        batch.sync()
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
    let state = repo.join(".tuf");
    let directory = initialize_cache(repo, source, &selection)?;
    let mirror = source.sources.resolve(&directory)?;
    let runtime = crate::transport::runtime()?;
    let batch = Batch::new(repo)?;
    let (release, verified, scratch) = try_mirrors(source.publisher, &mirror, |endpoint| {
        let auth = source
            .sources
            .resolved_auth_for_endpoint(&directory, endpoint)?;
        runtime.block_on(async {
            let (verified, scratch) = load_mirror(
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
                        &verified,
                        source,
                        full,
                        required,
                        guard,
                        defer_checkpoint,
                    )
                    .await
                }
                SyncSelection::Archive(pin) => {
                    materialize_archive(repo, &verified, source, full, pin).await
                }
            }?;
            // The caller is about to promote what was cached.
            batch.sync()?;
            Ok((release, verified, scratch))
        })
    })?;
    Ok((
        release,
        StagedMirror {
            verified,
            _scratch: scratch,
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
) -> Result<(Repository, TempDir)> {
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
    Ok((verified, scratch))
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
    let mut cached = parallel::map(&missing, |&(hash, length, _)| {
        validate_digest(hash)?;
        cached_object(repo, &format!("blobs/{hash}"), hash, length)
    })?
    .into_iter();
    missing.retain(|_| cached.next() == Some(false));
    if missing.is_empty() {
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
    try_mirrors(publisher, &mirror, |endpoint| {
        let auth = MirrorSources::resolve_fetch_auth(&directory, endpoint, local_list.as_deref())?;
        runtime.block_on(async {
            let (verified, _scratch) =
                load_mirror(&state, &directory, endpoint, None, auth.as_ref()).await?;
            let mut full = Vec::new();
            for &(hash, length, base) in &missing {
                // An earlier mirror may have delivered it before failing.
                if cached_object(repo, &format!("blobs/{hash}"), hash, length)? {
                    continue;
                }
                if let (Some(root), Some(base)) = (root, base)
                    && try_delta(&verified, repo, root, base, hash, length)
                        .await
                        .is_ok()
                {
                    continue;
                }
                full.push((hash, length));
            }
            fetch_verified_payloads(&verified, repo, full).await
        })
    })?;
    batch.sync()
}

async fn try_delta(
    verified: &Repository,
    repo: &Path,
    image: &Root,
    base: DeltaBase<'_>,
    hash: &str,
    length: u64,
) -> Result<()> {
    ensure!(base.hash != hash, "delta base and result are identical");
    validate_digest(base.hash)?;
    let name = delta::target_name(base.hash, hash);
    let (target_name, target) =
        checked_target(verified, &name, delta::patch_limit(length), None, None)?;
    let full = checked_payload_target(verified, hash, length)?;
    ensure!(
        target.length < full.metadata.length,
        "delta is no smaller than the full payload"
    );
    let base_file = Root::open(repo)?
        .file(&format!("blobs/{}", base.hash))
        .and_then(|file| delta::verified_file(file, base.hash, base.length))
        .or_else(|_| delta::verified_file(image.file(base.path)?, base.hash, base.length))?;
    let parent = repo.join("blobs");
    let mut patch = NamedTempFile::new_in(&parent)?;
    download_target(verified, &name, &target_name, target, &mut patch).await?;
    let mut result = NamedTempFile::new_in(&parent)?;
    delta::reconstruct(
        &base_file,
        base.length,
        std::io::BufReader::new(patch.reopen()?),
        &mut result,
        length,
    )?;
    result.as_file_mut().rewind()?;
    ensure!(
        digest_reader(result.as_file_mut())? == hash,
        "reconstructed payload digest mismatch"
    );
    result.persist(parent.join(hash))?;
    Ok(())
}

/// Download payloads into the cache without flushing them. A power loss may
/// leave some damaged under their final name, which `cached_object` detects,
/// so callers flush once, after the last one.
async fn fetch_verified_payloads<'a>(
    verified: &Repository,
    repo: &Path,
    blobs: impl IntoIterator<Item = (&'a str, u64)>,
) -> Result<()> {
    stream::iter(blobs)
        .map(|(hash, length)| fetch_verified_payload(verified, repo, hash, length))
        .buffer_unordered(DOWNLOADS)
        .try_for_each(|()| async { Ok(()) })
        .await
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
    let (cache, digest) = (repo.to_owned(), hash.to_owned());
    if blocking(move || cached_object(&cache, &format!("blobs/{digest}"), &digest, length)).await? {
        return Ok(());
    }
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

pub(crate) fn copy_compressed_payload(
    source: impl Read,
    destination: &mut File,
    hash: &str,
    length: u64,
) -> Result<()> {
    let mut destination = Hashing::new(destination);
    decode_payload(source, &mut destination, hash, length)?;
    ensure!(
        destination.finish().sha256 == hash,
        "decompressed payload digest mismatch for {hash}"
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
    source: impl Read,
    destination: &mut impl Write,
    hash: &str,
    length: u64,
) -> Result<()> {
    let mut decoder = zstd::stream::read::Decoder::new(source)?;
    decoder.window_log_max(PAYLOAD_ZSTD_WINDOW_LOG)?;
    let copied = std::io::copy(&mut decoder.by_ref().take(length), destination)?;
    ensure!(
        copied == length && decoder.read(&mut [0])? == 0,
        "decompressed payload length mismatch for {hash}"
    );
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
            let (verified, _scratch) =
                load_mirror(&state, &directory, endpoint, None, auth.as_ref()).await?;
            let output = Root::fd_path(destination.as_file());
            let verified = &verified;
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
                    let name = format!("{}/{}", source_archive::OBJECTS, pin.sha256);
                    let (target_name, target) = checked_target(
                        verified,
                        &name,
                        pin.size,
                        Some(&pin.sha256),
                        Some(pin.size),
                    )
                    .with_context(|| {
                        format!("checking archived source {} on the mirror", pin.sha256)
                    })?;
                    let mut temp = NamedTempFile::new_in(output)?;
                    download_target(verified, &name, &target_name, target, &mut temp).await?;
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
        .context("unsupported TUF cache format")?
        .strip_suffix(&identity)
        .context("TUF cache is configured for a different publisher or key")?;
    validate_digest(anchor)
}

async fn materialize(
    repo: &Path,
    verified: &Repository,
    source: &SyncSource<'_>,
    full: bool,
    required: &[&CatalogPin],
    guard: Option<&ImageGuard>,
    defer_checkpoint: bool,
) -> Result<StagedRelease> {
    let publisher = source.publisher;
    let key = &source.key;
    let batch = Batch::new(repo)?;
    let pointer = download(verified, "current", repo, 65, None, None)
        .await?
        .context("missing catalog pointer download")?;
    let hash = parse_current(&String::from_utf8(read_limited(pointer.reopen()?, 65)?)?)?;
    let signed_mirrors = signed_mirror_list(verified, repo).await?;
    fetch_catalog(verified, repo, &hash).await?;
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
            batch.sync()?;
            record_catalog_checkpoint(repo, &hash)?;
        }
    }
    for pin in required.iter().filter(|pin| pin.sha256 == hash) {
        pin.check_lineage(&catalog)?;
    }
    cache_file_index(verified, repo, &catalog).await?;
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
            fetch_catalog(verified, repo, pin).await?;
            let previous = read_catalog(repo, pin, publisher, key)?;
            previous.check_successor(&catalog).with_context(|| {
                format!("checking retained catalog {pin} against current {hash}")
            })?;
            for required in required.iter().filter(|required| required.sha256 == pin) {
                required.check_lineage(&previous)?;
            }
            cache_file_index(verified, repo, &previous).await?;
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
    cache_rebuild_objects(verified, repo, &catalog, rebuild_objects).await?;
    entries.extend(catalog.entries);
    attestations.extend(catalog.attestations.into_values());
    cache_objects(verified, repo, publisher, entries, attestations, full).await?;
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
    verified: &Repository,
    source: &SyncSource<'_>,
    full: bool,
    hash: &str,
) -> Result<StagedRelease> {
    fetch_catalog(verified, repo, hash).await?;
    let catalog = read_catalog(repo, hash, source.publisher, &source.key)?;
    cache_file_index(verified, repo, &catalog).await?;
    let mut rebuild_objects = BTreeMap::new();
    let mut attestations = BTreeSet::new();
    collect_rebuild_objects(&catalog, &mut rebuild_objects, &mut attestations);
    cache_rebuild_objects(verified, repo, &catalog, rebuild_objects).await?;
    attestations.extend(catalog.attestations.into_values());
    cache_objects(
        verified,
        repo,
        source.publisher,
        catalog.entries,
        attestations,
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
async fn fetch_catalog(verified: &Repository, repo: &Path, hash: &str) -> Result<()> {
    fetch_object(verified, repo, "catalogs", hash, CATALOG_ROOT_LIMIT, None).await?;
    let shards = catalog_shards(repo, hash)?;
    stream::iter(shards)
        .map(|shard| async move {
            fetch_object(verified, repo, SHARD_OBJECTS, &shard, SHARD_LIMIT, None).await
        })
        .buffer_unordered(DOWNLOADS)
        .try_for_each(|()| async { Ok(()) })
        .await
}

async fn cache_file_index(verified: &Repository, repo: &Path, catalog: &Catalog) -> Result<()> {
    stream::iter(catalog.file_indexes())
        .map(|hash| async move {
            fetch_object(
                verified,
                repo,
                FILE_INDEX_OBJECTS,
                &hash,
                FILE_INDEX_LIMIT,
                None,
            )
            .await
        })
        .buffer_unordered(DOWNLOADS)
        .try_for_each(|()| async { Ok(()) })
        .await
}

async fn cache_rebuild_objects(
    verified: &Repository,
    repo: &Path,
    catalog: &Catalog,
    rebuild_objects: BTreeMap<String, u64>,
) -> Result<()> {
    stream::iter(rebuild_objects)
        .map(|(hash, limit)| async move {
            fetch_object(verified, repo, rebuild::OBJECTS, &hash, limit, None).await
        })
        .buffer_unordered(DOWNLOADS)
        .try_for_each(|()| async { Ok(()) })
        .await?;
    if catalog.source_archives_required {
        let recipes: BTreeMap<_, _> = catalog
            .build_inputs
            .values()
            .map(|inputs| (&inputs.recipe, inputs))
            .collect();
        let recipes: Vec<_> = recipes.into_values().collect();
        parallel::map(&recipes, |inputs| {
            for pin in source_archive::archived_pins(repo, inputs)? {
                let name = format!("{}/{}", source_archive::OBJECTS, pin.sha256);
                checked_target(verified, &name, pin.size, Some(&pin.sha256), Some(pin.size))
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

async fn cache_objects(
    verified: &Repository,
    repo: &Path,
    publisher: &str,
    entries: BTreeMap<String, CatalogEntry>,
    attestations: BTreeSet<String>,
    full: bool,
) -> Result<()> {
    stream::iter(entries.values())
        .map(|entry| {
            fetch_object(
                verified,
                repo,
                "manifests",
                entry.manifest_digest(),
                MANIFEST_LIMIT,
                None,
            )
        })
        .buffer_unordered(DOWNLOADS)
        .try_for_each(|()| async { Ok(()) })
        .await?;
    let payloads = catalog_payloads(repo, publisher, &entries)?;
    let payloads = payloads
        .iter()
        .map(|(hash, length)| (hash.as_str(), *length));
    if full {
        fetch_verified_payloads(verified, repo, payloads).await?;
    } else {
        let payloads: Vec<_> = payloads.collect();
        parallel::map(&payloads, |&(sha256, length)| {
            checked_payload_target(verified, sha256, length).map(drop)
        })?;
    }
    stream::iter(attestations)
        .map(|sha256| async move {
            fetch_object(
                verified,
                repo,
                "attestations",
                &sha256,
                ATTESTATION_LIMIT,
                None,
            )
            .await
        })
        .buffer_unordered(DOWNLOADS)
        .try_for_each(|()| async { Ok(()) })
        .await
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
    if !path_present(&repo.join(name))? {
        return Ok(false);
    }
    let existing = Root::open(repo)?.file(name)?;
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
