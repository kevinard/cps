use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{File, OpenOptions, Permissions},
    io::{Read, Seek, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, TryStreamExt, pin_mut, stream};
use reqwest::{Client, StatusCode};
use rustix::fs::{RenameFlags, renameat_with};
use rustix::process::geteuid;
use tempfile::{NamedTempFile, TempDir};
use tough::{
    FilesystemTransport, Limits, Repository, RepositoryLoader, TargetName, Transport,
    TransportError, TransportErrorKind, TransportStream, async_trait,
};
use url::Url;

use crate::{
    build::sources::publish_verified,
    image::{Image, Publisher, State},
    model::{Action, FileDigest, digest, digest_reader, validate_digest, validate_publisher},
    transport::{TransferBudget, TransferLimits, https_client},
};

use super::{
    CATALOG_ROOT_LIMIT, Catalog, CatalogEntry, CatalogPin, FILE_INDEX_LIMIT, FILE_INDEX_OBJECTS,
    MANIFEST_LIMIT, Published, Root, SHARD_LIMIT, SHARD_OBJECTS, Snapshot, catalog_shards,
    catalog_snapshot, current_trust_root, lock_repo, parse_current, path_present, prepare_objects,
    read_catalog, read_current, read_current_catalog, read_fresh_catalog, read_limited,
    read_package, read_pointer, read_trust_root, rebuild, source_archive, write_atomic,
};

use super::keys::trust::TrustRootExpired;
use crate::attestation::ATTESTATION_LIMIT;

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
const DESCRIPTOR_LIMIT: u64 = 1024 * 1024;
/// The newest trust root of the current catalog, for publisher discovery.
const TRUST_ROOT_TARGET: &str = "trust-root.json";
const METADATA_DOWNLOADS: usize = 8;
const PAYLOAD_DOWNLOADS: usize = 8;
const PAYLOAD_ZSTD_LEVEL: i32 = 3;
const PAYLOAD_ZSTD_WINDOW_LOG: u32 = 21;
const CACHE_FORMAT: &str = "cps mirror cache v1\n";
const PUBLISHER_CHECKPOINT: &str = ".tuf/catalog";
const PROFILE_BINDING: &str = "profile";
const REFRESH_ROOT: &str = "refresh-root.json";
const REFRESHED: &str = "refreshed";
const ARCHIVE: &str = "archive";
const RETAINED: &str = "retained";
const MAX_RETAINED: usize = 32;
const RETAINED_LIMIT: u64 = (65 * MAX_RETAINED) as u64;

mod sign;
pub(crate) use sign::{RefreshMetadata, ReleaseKeys, SignExport, refresh_metadata, sign_export};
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
}

impl MirrorTransport {
    fn new(client: Option<Client>) -> Result<Self> {
        Ok(Self {
            client,
            budget: TransferLimits::from_env()?.start(),
        })
    }

    /// Use a shorter operation deadline than the configured one.
    fn with_deadline(client: Option<Client>, deadline: std::time::Duration) -> Result<Self> {
        let mut limits = TransferLimits::from_env()?;
        limits.deadline = limits.deadline.min(deadline);
        Ok(Self {
            client,
            budget: limits.start(),
        })
    }

    async fn open(&self, url: Url) -> std::result::Result<TransportStream, TransportError> {
        let remaining = self.budget.remaining().map_err(|err| {
            TransportError::new_with_cause(TransportErrorKind::Other, url.as_str(), err)
        })?;
        if url.scheme() == "file" {
            return FilesystemTransport.fetch(url).await;
        }
        let error = |kind| TransportError::new(kind, url.as_str());
        let client = self
            .client
            .as_ref()
            .filter(|_| url.scheme() == "https")
            .ok_or_else(|| error(TransportErrorKind::UnsupportedUrlScheme))?;
        // The request timeout bounds a stalled body that the throughput check cannot observe.
        let response = client
            .get(url.clone())
            .timeout(remaining)
            .send()
            .await
            .map_err(|err| {
                TransportError::new_with_cause(TransportErrorKind::Other, url.as_str(), err)
            })?;
        match response.status() {
            StatusCode::NOT_FOUND | StatusCode::GONE => {
                return Err(error(TransportErrorKind::FileNotFound));
            }
            StatusCode::OK => {}
            status => {
                return Err(TransportError::new_with_cause(
                    TransportErrorKind::Other,
                    url.as_str(),
                    std::io::Error::other(format!("HTTP status {status}")),
                ));
            }
        }
        Ok(Box::pin(response.bytes_stream().map_err(move |err| {
            TransportError::new_with_cause(TransportErrorKind::Other, url.as_str(), err)
        })))
    }
}

#[async_trait]
impl Transport for MirrorTransport {
    async fn fetch(&self, url: Url) -> std::result::Result<TransportStream, TransportError> {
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

mod archive;
mod bootstrap;
mod cache;
mod delta;
mod deploy;
mod mirrors;
mod profile;
mod provision;
mod replica;
mod web_config;
mod web_files;
pub(crate) use archive::ArchiveCache;
pub(crate) use bootstrap::PublisherBootstrap;
#[cfg(test)]
pub(crate) use cache::prune_payloads;
pub(crate) use cache::{CacheRetention, PruneReport, prune_payloads_with_locks};
pub(crate) use cache::{prune_system_payloads, prune_with_registered_roots};
pub(crate) use deploy::{Lifetimes, Publication, deploy_mirror, parse_lifetime, refresh_mirror};
use mirrors::{Endpoint, MAX_ATTEMPTS, SIGNED_MIRRORS_LIMIT, check_signed_list};
pub(crate) use mirrors::{Mirror, MirrorSources, list_publisher_mirrors, rank_publisher_mirrors};
#[cfg(test)]
pub(crate) use mirrors::{MirrorSource, MirrorStatus};
pub(crate) use mirrors::{SIGNED_MIRRORS_TARGET, image_config_dir};
#[cfg(test)]
pub(crate) use profile::sync_profile;
pub(crate) use profile::{ProfilePayloads, sync_profile_for_image, sync_profile_with_payloads};
pub(crate) use provision::init_publisher;
pub(crate) use replica::replicate;
pub(crate) use web_config::{Mount, WebConfig, WebServer, nginx_config};

fn read_tuf_root(path: &Path) -> Result<Vec<u8>> {
    (|| read_limited(File::open(path)?, ROOT_LIMIT))()
        .with_context(|| format!("reading trusted TUF root {}", path.display()))
}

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
    sync_with_options(
        repo,
        trusted_root,
        metadata_url,
        targets_url,
        publisher,
        trust_key,
        SyncOptions::default(),
    )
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
    sync_with_options(
        repo,
        trusted_root,
        metadata_url,
        targets_url,
        publisher,
        trust_key,
        SyncOptions {
            index_only: true,
            image: None,
        },
    )
}

#[derive(Default)]
pub(crate) struct SyncOptions<'a> {
    pub index_only: bool,
    pub image: Option<&'a Path>,
}

#[cfg(test)]
pub(crate) fn sync_with_options(
    repo: &Path,
    trusted_root: &Path,
    metadata_url: &str,
    targets_url: &str,
    publisher: &str,
    trust_key: &Path,
    options: SyncOptions<'_>,
) -> Result<String> {
    sync_with_required_catalogs(
        repo,
        trusted_root,
        metadata_url,
        targets_url,
        publisher,
        trust_key,
        options,
        &[],
    )
}

/// Sync only if the authenticated mirror also advertises all the requested catalog pins.
#[allow(clippy::too_many_arguments)]
#[cfg(test)]
pub(crate) fn sync_with_required_catalogs(
    repo: &Path,
    trusted_root: &Path,
    metadata_url: &str,
    targets_url: &str,
    publisher: &str,
    trust_key: &Path,
    options: SyncOptions<'_>,
    required: &[String],
) -> Result<String> {
    sync_mirrors(
        repo,
        trusted_root,
        MirrorSources::explicit(Mirror::new(metadata_url, targets_url)?),
        publisher,
        trust_key,
        options,
        required,
    )
}

/// Verify and cache a release from the first of `sources` that can serve it.
pub(crate) fn sync_mirrors(
    repo: &Path,
    trusted_root: &Path,
    sources: MirrorSources,
    publisher: &str,
    trust_key: &Path,
    options: SyncOptions<'_>,
    required: &[String],
) -> Result<String> {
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
    let guard = options.image.map(ImageGuard::open).transpose()?;
    if let Some(guard) = &guard {
        ensure!(
            guard.state.publishers.release_profile().is_none()
                || guard.state.publishers.is_local(publisher),
            "use repo sync-profile --root for an image that follows a signed profile"
        );
        guard.check_source(&source)?;
    }
    let _lock = lock_repo(repo)?;
    sync_current_locked(repo, &source, !options.index_only, &pins, guard.as_ref())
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
) -> Result<()> {
    let source = SyncSource::new(
        trusted_root,
        MirrorSources::publisher(Mirror::from_base(base)?, config_dir, publisher),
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
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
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

pub(crate) struct ArchiveSyncOptions<'a> {
    pub catalog: &'a str,
    pub index_only: bool,
}

/// Cache one exact catalog from a separate, authenticated archive mirror.
#[cfg(test)]
pub(crate) fn sync_archive(
    repo: &Path,
    trusted_root: &Path,
    metadata_url: &str,
    targets_url: &str,
    publisher: &str,
    trust_key: &Path,
    options: ArchiveSyncOptions<'_>,
) -> Result<String> {
    sync_archive_mirrors(
        repo,
        trusted_root,
        MirrorSources::explicit(Mirror::new(metadata_url, targets_url)?),
        publisher,
        trust_key,
        options,
    )
}

pub(crate) fn sync_archive_mirrors(
    repo: &Path,
    trusted_root: &Path,
    sources: MirrorSources,
    publisher: &str,
    trust_key: &Path,
    options: ArchiveSyncOptions<'_>,
) -> Result<String> {
    validate_digest(options.catalog)?;
    let source = SyncSource::new(trusted_root, sources, publisher, trust_key)?;
    let _lock = lock_repo(repo)?;
    stage_release(
        repo,
        &source,
        !options.index_only,
        SyncSelection::Archive(options.catalog),
    )?;
    source.sources.record(repo, &open_state(repo)?)?;
    Ok(options.catalog.to_owned())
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
            super::same_trust_root(&publisher.key, &source.key)?,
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
        self.runtime.block_on(fetch_verified_payloads(
            &self.verified,
            repo,
            blobs.iter().map(|(hash, length)| (hash.as_str(), *length)),
        ))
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
        hex::encode(key)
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
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (release, verified, scratch) = try_mirrors(source.publisher, &mirror, |endpoint| {
        runtime.block_on(async {
            let (verified, scratch) =
                load_mirror(&state, &directory, endpoint, Some(source.anchor.clone())).await?;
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
) -> Result<(Repository, TempDir)> {
    let scratch = TempDir::new_in(state)?;
    // Each attempt has its own deadline, so a stalled mirror leaves time for the next.
    let transport = MirrorTransport::new(
        (endpoint.metadata.scheme() == "https" || endpoint.targets.scheme() == "https")
            .then(|| https_client().build())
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
    let result = RepositoryLoader::new(&root, endpoint.metadata.clone(), endpoint.targets.clone())
        .transport(transport)
        .limits(TUF_LIMITS)
        .datastore(scratch.path())
        .load()
        .await;
    if let Ok(verified) = &result {
        check_mirror_mode(state, verified)?;
    }
    // The library writes root, timestamp and snapshot only after verifying each role.
    // Retain that progress even when a later role or the release contents fail to download.
    if path_present(&scratch.path().join("root.json"))? {
        checkpoint(state, scratch.path(), trusted_exists)?;
    }
    let verified = result.context("verifying TUF metadata")?;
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
    let mut missing = Vec::new();
    for (hash, length, base) in blobs {
        validate_digest(hash)?;
        if !cached_object(repo, &format!("blobs/{hash}"), hash, length)? {
            missing.push((hash, length, base));
        }
    }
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
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    try_mirrors(publisher, &mirror, |endpoint| {
        runtime.block_on(async {
            let (verified, _scratch) = load_mirror(&state, &directory, endpoint, None).await?;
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
    })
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
    let patch = download_target(verified, &name, &target_name, target, &parent).await?;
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
    result.as_file().sync_all()?;
    result.persist(parent.join(hash))?;
    File::open(&parent)?.sync_all()?;
    Ok(())
}

async fn fetch_verified_payloads<'a>(
    verified: &Repository,
    repo: &Path,
    blobs: impl IntoIterator<Item = (&'a str, u64)>,
) -> Result<()> {
    stream::iter(blobs)
        .map(|(hash, length)| fetch_verified_payload(verified, repo, hash, length))
        .buffer_unordered(PAYLOAD_DOWNLOADS)
        .try_for_each(|()| async { Ok(()) })
        .await
}

struct PayloadTarget<'a> {
    name: String,
    tuf_name: TargetName,
    metadata: &'a tough::schema::Target,
    compressed: bool,
}

pub(crate) fn compressed_payload_name(hash: &str) -> String {
    format!("blobs-{hash}.zst")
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
    if cached_object(repo, &format!("blobs/{hash}"), hash, length)? {
        return Ok(());
    }
    let parent = repo.join("blobs");
    let file = download_target(
        verified,
        &target.name,
        &target.tuf_name,
        target.metadata,
        &parent,
    )
    .await?;
    let result = if target.compressed {
        decompress_payload(file, &parent, hash, length)
            .with_context(|| format!("decoding {}", target.name))?
    } else {
        file
    };
    result.persist(parent.join(hash))?;
    File::open(&parent)?.sync_all()?;
    Ok(())
}

fn decompress_payload(
    mut compressed: NamedTempFile,
    parent: &Path,
    hash: &str,
    length: u64,
) -> Result<NamedTempFile> {
    compressed.as_file_mut().rewind()?;
    let mut result = NamedTempFile::new_in(parent)?;
    copy_compressed_payload(compressed.as_file_mut(), result.as_file_mut(), hash, length)?;
    result.as_file().sync_all()?;
    Ok(result)
}

pub(crate) fn copy_compressed_payload(
    source: impl Read,
    destination: &mut File,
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
    destination.rewind()?;
    ensure!(
        digest_reader(destination)? == hash,
        "decompressed payload digest mismatch for {hash}"
    );
    Ok(())
}

pub(super) fn fetch_source_archives(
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
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    try_mirrors(publisher, &mirror, |endpoint| {
        runtime.block_on(async {
            let (verified, _scratch) = load_mirror(&state, &directory, endpoint, None).await?;
            let output = Root::fd_path(destination.as_file());
            let verified = &verified;
            let output = &output;
            // An earlier mirror may have delivered some before failing.
            let mut wanted = Vec::new();
            for &pin in &missing {
                if !super::source_archive::contains(destination, pin)? {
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
                    let temp =
                        download_target(verified, &name, &target_name, target, output).await?;
                    publish_verified(destination, temp, pin)
                })
                .buffer_unordered(PAYLOAD_DOWNLOADS)
                .try_for_each(|()| async { Ok(()) })
                .await
        })
    })
}

fn check_cache_origin(directory: &Root, publisher: &str, key: &[u8]) -> Result<()> {
    let identity = format!("\n{publisher}\n{}\n", hex::encode(key));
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
        .buffer_unordered(METADATA_DOWNLOADS)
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
        .buffer_unordered(METADATA_DOWNLOADS)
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
        .buffer_unordered(METADATA_DOWNLOADS)
        .try_for_each(|()| async { Ok(()) })
        .await?;
    if catalog.source_archives_required {
        let mut recipes = BTreeSet::new();
        for inputs in catalog.build_inputs.values() {
            if recipes.insert(&inputs.recipe) {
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
            }
        }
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

async fn cache_objects(
    verified: &Repository,
    repo: &Path,
    publisher: &str,
    entries: BTreeMap<String, CatalogEntry>,
    attestations: BTreeSet<String>,
    full: bool,
) -> Result<()> {
    let packages: Vec<_> = stream::iter(entries)
        .map(|(id, entry)| async move {
            fetch_object(
                verified,
                repo,
                "manifests",
                entry.manifest_digest(),
                MANIFEST_LIMIT,
                None,
            )
            .await?;
            read_package(repo, publisher, &id, &entry)
        })
        .buffer_unordered(METADATA_DOWNLOADS)
        .try_collect()
        .await?;
    for (sha256, length) in release_blobs(&packages)? {
        if full {
            fetch_verified_payload(verified, repo, sha256, length).await?;
        } else {
            checked_payload_target(verified, sha256, length)?;
        }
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
        .buffer_unordered(METADATA_DOWNLOADS)
        .try_for_each(|()| async { Ok(()) })
        .await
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
        let path = repo.join(name);
        // A verified download may repair a corrupted object at this digest.
        file.persist(&path)?;
        File::open(path.parent().context("missing object directory")?)?.sync_all()?;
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
    Ok(Some(
        download_target(verified, name, &target_name, target, &repo.join(parent)).await?,
    ))
}

async fn download_target(
    verified: &Repository,
    name: &str,
    target_name: &TargetName,
    target: &tough::schema::Target,
    parent: &Path,
) -> Result<NamedTempFile> {
    let mut file = NamedTempFile::new_in(parent)?;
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
        file.write_all(&bytes)?;
    }
    ensure!(
        written == target.length,
        MirrorContent(format!("short download for {name}"))
    );
    file.as_file().sync_all()?;
    Ok(file)
}

/// Export the signed catalog and its reachable objects as a tree of TUF targets.
pub(crate) fn export(
    repo: &Path,
    publisher: &str,
    trust_key: &Path,
    output: &Path,
) -> Result<String> {
    export_with_retained(repo, publisher, trust_key, output, &[])
}

/// Include retained signed catalogs and their objects in the current TUF target set.
pub(crate) fn export_with_retained(
    repo: &Path,
    publisher: &str,
    trust_key: &Path,
    output: &Path,
    retained: &[String],
) -> Result<String> {
    export_targets(
        repo,
        publisher,
        trust_key,
        output,
        ExportSelection::Current(retained),
        false,
        &[],
    )
}

/// Also include large source targets attached to the signed catalog.
pub(crate) fn export_with_sources(
    repo: &Path,
    publisher: &str,
    trust_key: &Path,
    output: &Path,
    retained: &[String],
) -> Result<String> {
    export_targets(
        repo,
        publisher,
        trust_key,
        output,
        ExportSelection::Current(retained),
        true,
        &[],
    )
}

/// Include optional payload patches based on earlier signed catalogs.
pub(crate) fn export_with_deltas(
    repo: &Path,
    publisher: &str,
    trust_key: &Path,
    output: &Path,
    retained: &[String],
    include_sources: bool,
    delta_from: &[String],
) -> Result<String> {
    export_targets(
        repo,
        publisher,
        trust_key,
        output,
        ExportSelection::Current(retained),
        include_sources,
        delta_from,
    )
}

/// Export a pinned catalog to a separate archive target set without a live pointer.
pub(crate) fn export_archive(
    repo: &Path,
    publisher: &str,
    trust_key: &Path,
    output: &Path,
    pin: &str,
    include_sources: bool,
) -> Result<String> {
    export_targets(
        repo,
        publisher,
        trust_key,
        output,
        ExportSelection::Archive(pin),
        include_sources,
        &[],
    )
}

enum ExportSelection<'a> {
    Current(&'a [String]),
    Archive(&'a str),
}

fn export_targets(
    repo: &Path,
    publisher: &str,
    trust_key: &Path,
    output: &Path,
    selection: ExportSelection<'_>,
    include_sources: bool,
    delta_from: &[String],
) -> Result<String> {
    let key = &read_trust_root(trust_key)?;
    let (catalog, current) = read_current_catalog(repo, publisher, key)?;
    let trust_root = catalog.latest_trust_root()?;
    let (pointer, hash, catalog, retained) = match selection {
        ExportSelection::Current(retained) => {
            let pins = retained_catalogs(retained.iter().map(String::as_str), &current)?;
            ("current", current, catalog, pins)
        }
        ExportSelection::Archive(pin) => {
            let archived = if pin == current {
                catalog
            } else {
                let archived = read_catalog(repo, pin, publisher, key)?;
                archived.check_successor(&catalog).with_context(|| {
                    format!("checking archive catalog {pin} against current {current}")
                })?;
                archived
            };
            (ARCHIVE, pin.to_owned(), archived, BTreeSet::new())
        }
    };
    let root = Root::open(repo)?;
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stage = TempDir::new_in(parent)?;
    let mut blobs = BTreeMap::new();
    for pin in &retained {
        let previous = read_catalog(repo, pin, publisher, key)?;
        previous
            .check_successor(&catalog)
            .with_context(|| format!("checking retained catalog {pin} against current {hash}"))?;
        let release = catalog_snapshot(repo, previous, (*pin).to_owned())?;
        export_catalog(&root, stage.path(), &release, &mut blobs)?;
    }
    let include_sources = include_sources || catalog.source_archives_required;
    let release = catalog_snapshot(repo, catalog, hash.clone())?;
    export_catalog(&root, stage.path(), &release, &mut blobs)?;
    for (hash, length) in blobs {
        export_payload(&root, stage.path(), &hash, length)?;
    }
    if !delta_from.is_empty() {
        let pins = retained_catalogs(delta_from.iter().map(String::as_str), &hash)
            .context("checking delta base catalog pins")?;
        let current = read_catalog(repo, &hash, publisher, key)?;
        let mut seen = BTreeSet::new();
        for pin in pins {
            let previous = read_catalog(repo, pin, publisher, key)?;
            previous
                .check_successor(&current)
                .with_context(|| format!("checking delta base catalog {pin}"))?;
            let previous = catalog_snapshot(repo, previous, pin.to_owned())?;
            delta::export(&root, stage.path(), &previous, &release, &mut seen)?;
        }
    }
    if include_sources {
        for object in source_objects(repo, &release)? {
            export_object(&root, stage.path(), &object)?;
        }
    }
    if !retained.is_empty() {
        let mut document = String::new();
        for pin in retained {
            document.push_str(pin);
            document.push('\n');
        }
        write_atomic(&stage.path().join(RETAINED), document.as_bytes(), false)?;
    }
    if pointer == "current" {
        write_atomic(
            &stage.path().join(PUBLISHER_NAME_TARGET),
            publisher.as_bytes(),
            false,
        )?;
        write_atomic(&stage.path().join(TRUST_ROOT_TARGET), &trust_root, false)?;
    }
    write_atomic(
        &stage.path().join(pointer),
        format!("{hash}\n").as_bytes(),
        false,
    )?;

    let directory = File::open(parent)?;
    renameat_with(
        &directory,
        stage
            .path()
            .file_name()
            .context("missing export staging name")?,
        &directory,
        output.file_name().context("missing export name")?,
        RenameFlags::NOREPLACE,
    )?;
    directory.sync_all()?;
    Ok(hash)
}

/// Add the publisher's signed mirror list to an export of the current catalog.
pub(crate) fn export_mirror_list(output: &Path, list: &Path) -> Result<()> {
    let bytes = read_limited(File::open(list)?, SIGNED_MIRRORS_LIMIT)
        .with_context(|| format!("reading mirror list {}", list.display()))?;
    check_signed_list(&bytes)?;
    ensure!(
        path_present(&output.join("current"))?,
        "only an export of the current catalog carries a mirror list"
    );
    write_atomic(&output.join(SIGNED_MIRRORS_TARGET), &bytes, true)
}

/// One object a signed catalog reaches: its object directory, digest, size
/// limit, and exact length where the catalog signs one.
struct Reachable {
    kind: &'static str,
    hash: String,
    limit: u64,
    length: Option<u64>,
}

impl Reachable {
    fn new(kind: &'static str, hash: &str, limit: u64) -> Self {
        Self {
            kind,
            hash: hash.to_owned(),
            limit,
            length: None,
        }
    }

    fn exact(kind: &'static str, hash: &str, length: u64) -> Self {
        Self {
            kind,
            hash: hash.to_owned(),
            limit: length,
            length: Some(length),
        }
    }

    fn name(&self) -> String {
        format!("{}/{}", self.kind, self.hash)
    }
}

/// Every object `release` reaches except payloads and archived sources.
/// Payloads go into `blobs`, shared across catalogs, because export
/// compresses them separately.
fn catalog_objects(
    release: &Snapshot,
    blobs: &mut BTreeMap<String, u64>,
) -> Result<Vec<Reachable>> {
    let mut objects = vec![Reachable::new(
        "catalogs",
        &release.sha256,
        CATALOG_ROOT_LIMIT,
    )];
    for (kind, hash, limit) in &release.metadata {
        objects.push(Reachable::new(kind, hash, *limit));
    }
    for package in &release.packages {
        objects.push(Reachable::new("manifests", &package.sha256, MANIFEST_LIMIT));
    }
    for (hash, length) in release_blobs(&release.packages)? {
        let saved = blobs.entry(hash.to_owned()).or_insert(length);
        ensure!(*saved == length, "conflicting payload lengths for {hash}");
    }
    for hash in release.builds.attestations.values() {
        objects.push(Reachable::new("attestations", hash, ATTESTATION_LIMIT));
    }
    for inputs in release.build_inputs.values() {
        for (hash, limit) in inputs.objects() {
            objects.push(Reachable::new(rebuild::OBJECTS, hash, limit));
        }
    }
    Ok(objects)
}

/// The source files a catalog says it archives for its builds.
fn source_objects(repo: &Path, release: &Snapshot) -> Result<Vec<Reachable>> {
    let mut objects = Vec::new();
    for inputs in release
        .build_inputs
        .values()
        .filter(|inputs| inputs.sources_archived)
    {
        for pin in source_archive::archived_pins(repo, inputs)? {
            objects.push(Reachable::exact(
                source_archive::OBJECTS,
                &pin.sha256,
                pin.size,
            ));
        }
    }
    Ok(objects)
}

fn export_catalog(
    root: &Root,
    output: &Path,
    release: &Snapshot,
    blobs: &mut BTreeMap<String, u64>,
) -> Result<()> {
    for object in catalog_objects(release, blobs)? {
        export_object(root, output, &object)?;
    }
    Ok(())
}

fn export_payload(root: &Root, output: &Path, hash: &str, length: u64) -> Result<()> {
    export_object(root, output, &Reachable::exact("blobs", hash, length))?;
    let raw_path = output.join(format!("blobs-{hash}"));
    let compressed_path = output.join(compressed_payload_name(hash));
    let compressed = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&compressed_path)?;
    let mut encoder = zstd::stream::write::Encoder::new(compressed, PAYLOAD_ZSTD_LEVEL)?;
    encoder.window_log(PAYLOAD_ZSTD_WINDOW_LOG)?;
    encoder.set_pledged_src_size(Some(length))?;
    std::io::copy(&mut File::open(&raw_path)?, &mut encoder)?;
    let compressed = encoder.finish()?;
    if compressed.metadata()?.len() < length {
        compressed.sync_all()?;
        std::fs::remove_file(raw_path)?;
    } else {
        std::fs::remove_file(compressed_path)?;
    }
    Ok(())
}

fn export_object(root: &Root, output: &Path, object: &Reachable) -> Result<()> {
    let name = object.name();
    let destination = output.join(format!("{}-{}", object.kind, object.hash));
    if path_present(&destination)? {
        let size = std::fs::metadata(destination)?.len();
        ensure!(
            size <= object.limit && object.length.is_none_or(|length| size == length),
            "conflicting object length for {name}"
        );
        return Ok(());
    }
    let source = root.file(&name)?;
    let mut dest = OpenOptions::new()
        .create_new(true)
        .write(true)
        .read(true)
        .open(destination)?;
    let copied = std::io::copy(&mut source.take(object.limit.saturating_add(1)), &mut dest)?;
    dest.rewind()?;
    ensure!(
        copied <= object.limit
            && object.length.is_none_or(|length| copied == length)
            && digest_reader(&mut dest)? == object.hash,
        "corrupt object {name}"
    );
    dest.sync_all()?;
    Ok(())
}

/// What `verify_objects` checked.
#[derive(Debug)]
pub(crate) struct ObjectCheck {
    pub(crate) catalog: String,
    pub(crate) objects: usize,
    pub(crate) rebuild_inputs: usize,
}

/// Check that every object the current catalog, or the pinned one, reaches is
/// present and intact, including payloads and archived sources, and that each
/// archived set of rebuild inputs authenticates against its attestation.
pub(crate) fn verify_objects(
    repo: &Path,
    publisher: &str,
    trust_key: &Path,
    pin: Option<&str>,
) -> Result<ObjectCheck> {
    let key = read_trust_root(trust_key)?;
    let (catalog, hash) = match pin {
        Some(pin) => (read_catalog(repo, pin, publisher, &key)?, pin.to_owned()),
        None => read_current_catalog(repo, publisher, &key)?,
    };
    for id in catalog.build_inputs.keys() {
        rebuild::read_archived(repo, &catalog, id)
            .with_context(|| format!("checking the archived rebuild inputs of {id}"))?;
    }
    let rebuild_inputs = catalog.build_inputs.len();
    let release = catalog_snapshot(repo, catalog, hash.clone())?;
    let mut blobs = BTreeMap::new();
    let mut objects = catalog_objects(&release, &mut blobs)?;
    objects.extend(
        blobs
            .iter()
            .map(|(hash, length)| Reachable::exact("blobs", hash, *length)),
    );
    objects.extend(source_objects(repo, &release)?);
    let root = Root::open(repo)?;
    for object in &objects {
        let name = object.name();
        let file = root
            .file(&name)
            .with_context(|| format!("missing object {name}"))?;
        let size = file.metadata()?.len();
        ensure!(
            size <= object.limit
                && object.length.is_none_or(|length| size == length)
                && digest_reader(&mut file.take(object.limit))? == object.hash,
            "corrupt object {name}"
        );
    }
    Ok(ObjectCheck {
        catalog: hash,
        objects: objects.len(),
        rebuild_inputs,
    })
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
