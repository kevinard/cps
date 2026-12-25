use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read, Seek, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
    thread,
    time::Duration,
};

use anyhow::{Result, anyhow, ensure};
use jiff::Timestamp;
use reqwest::{
    Client, StatusCode,
    header::{ACCEPT_ENCODING, RETRY_AFTER},
    redirect::Policy,
};
use rustix::io::Errno;
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use tokio::runtime::Runtime;
use url::Url;

use crate::{
    image::root::Root,
    kdl_format::build::{self, Source},
    model::{FileDigest, digest_reader},
    transport::{self, TransferBudget, TransferError, TransferLimits, https_client},
};

pub(crate) const OBJECTS: &str = "sha256";

pub(crate) enum SourceInput<'a> {
    Fetch { local: Option<&'a Path> },
    Import(&'a Path),
}

/// Verify pinned recipe inputs and populate the source cache.
pub(crate) fn cache_sources(recipe: &Path, cache: &Path, input: SourceInput<'_>) -> Result<usize> {
    let (local, fetch) = match input {
        SourceInput::Fetch { local } => (local, true),
        SourceInput::Import(local) => (Some(local), false),
    };
    let local = local.map(Root::open).transpose()?;
    let (_, recipe) = build::read(recipe)?;
    fs::create_dir_all(cache)?;
    let cache = Root::open(cache)?.ensure_dir(OBJECTS)?;
    let directory = Root::fd_path(cache.as_file());
    let mut objects = BTreeMap::<&str, Vec<(&str, &Source)>>::new();
    for (name, source) in &recipe.sources {
        objects
            .entry(&source.pin.sha256)
            .or_default()
            .push((name, source));
    }
    let mut https = None;
    for (hash, aliases) in objects {
        let (name, source) = aliases[0];
        let pin = &source.pin;
        match cache.file(hash) {
            Ok(file) => {
                verify_cached(file, pin)?;
                continue;
            }
            Err(err) if err.downcast_ref::<Errno>() == Some(&Errno::NOENT) => {}
            Err(err) => return Err(err.context(format!("opening cached source {}", pin.sha256))),
        }
        let mut temp = NamedTempFile::new_in(&directory)?;
        let local_file = match &local {
            Some(root) => find_local(root, &aliases)?,
            None => None,
        };
        if let Some((name, file)) = local_file {
            copy_verified(file, temp.as_file_mut(), pin, name)?;
        } else {
            ensure!(fetch, "no local source file for {name}");
            let urls: Vec<_> = aliases
                .iter()
                .flat_map(|(_, source)| &source.urls)
                .collect();
            ensure!(!urls.is_empty(), "source {name} is uncached and has no URL");
            let (runtime, client, budget) = match &https {
                Some(https) => https,
                None => https.insert(http()?),
            };
            // Each URL must deliver the pinned bytes; the next one is tried
            // only after a failure.
            let mut failures = Vec::new();
            for url in urls {
                match fetch_url(runtime, client, *budget, url, temp.as_file_mut(), pin) {
                    Ok(()) => {
                        failures.clear();
                        break;
                    }
                    Err(error) => failures.push(format!("{url}: {error:#}")),
                }
            }
            ensure!(
                failures.is_empty(),
                "fetching source {name} failed from every URL:\n  {}",
                failures.join("\n  ")
            );
        }
        publish_verified(&cache, temp, pin)?;
    }
    Ok(recipe.sources.len())
}

fn find_local<'a>(root: &Root, aliases: &[(&'a str, &Source)]) -> Result<Option<(&'a str, File)>> {
    for &(name, _) in aliases {
        match root.file(name) {
            Ok(file) => return Ok(Some((name, file))),
            Err(err) if err.downcast_ref::<Errno>() == Some(&Errno::NOENT) => {}
            Err(err) => return Err(err.context(format!("opening source {name}"))),
        }
    }
    Ok(None)
}

pub(crate) fn copy_verified(
    source: File,
    destination: &mut File,
    pin: &FileDigest,
    name: &str,
) -> Result<()> {
    ensure!(
        source.metadata()?.len() == pin.size,
        "source length mismatch for {name}"
    );
    let copied = io::copy(&mut source.take(pin.size.saturating_add(1)), destination)?;
    destination.rewind()?;
    ensure!(
        copied == pin.size && digest_reader(destination)? == pin.sha256,
        "source digest or length mismatch for {name}"
    );
    Ok(())
}

pub(crate) fn verify_cached(file: File, pin: &FileDigest) -> Result<()> {
    ensure!(
        file.metadata()?.len() == pin.size
            && digest_reader(file.take(pin.size.saturating_add(1)))? == pin.sha256,
        "cached source {} differs from its pin",
        pin.sha256
    );
    Ok(())
}

pub(crate) fn publish_verified(cache: &Root, temp: NamedTempFile, pin: &FileDigest) -> Result<()> {
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o444))?;
    temp.as_file().sync_all()?;
    match temp.persist_noclobber(Root::fd_path(cache.as_file()).join(&pin.sha256)) {
        Ok(_) => cache.as_file().sync_all()?,
        Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => {
            verify_cached(cache.file(&pin.sha256)?, pin)?;
        }
        Err(err) => return Err(err.into()),
    }
    Ok(())
}

/// The most redirects a source download follows.
const MAX_REDIRECTS: usize = 10;
/// The most times a single source URL is attempted before moving to the next.
const MAX_ATTEMPTS: u32 = 4;
/// Base delay before the first retry when the server does not send `Retry-After`.
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
/// The longest `Retry-After` delay accepted before giving up on a URL.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

/// The runtime and client for one fetch, with the transfer budget that
/// bounds every download in it.
fn http() -> Result<(Runtime, Client, TransferBudget)> {
    let runtime = crate::transport::runtime()?;
    // Release assets and mirrors usually redirect. The content is pinned by
    // digest, so following HTTPS redirects cannot change what is accepted.
    let redirects = Policy::custom(|attempt| {
        if attempt.previous().len() > MAX_REDIRECTS {
            attempt.error(format!("more than {MAX_REDIRECTS} redirects"))
        } else if attempt.url().scheme() != "https" {
            attempt.error("redirect leaves HTTPS")
        } else {
            attempt.follow()
        }
    });
    let client = https_client().redirect(redirects).build()?;
    // CPS_TRANSFER_DEADLINE_SECONDS bounds the whole fetch, and each body must
    // keep CPS_TRANSFER_MIN_BYTES_PER_SECOND, as for mirror transfers.
    Ok((runtime, client, TransferLimits::from_env()?.start()))
}

enum DownloadError {
    /// Permanent failure for this URL (4xx, bad digest, invalid redirect, I/O error).
    Permanent(anyhow::Error),
    /// Transient transport or server failure that may succeed on retry.
    Transient {
        error: anyhow::Error,
        retry_after: Option<Duration>,
    },
}

/// Download one URL into `file`, retrying bounded transient errors with backoff.
fn fetch_url(
    runtime: &Runtime,
    client: &Client,
    budget: TransferBudget,
    url: &Url,
    file: &mut File,
    pin: &FileDigest,
) -> Result<()> {
    for attempt in 1..=MAX_ATTEMPTS {
        file.set_len(0)?;
        file.rewind()?;
        match runtime.block_on(download(client, budget, url, file, pin)) {
            Ok(()) => return Ok(()),
            Err(DownloadError::Permanent(error)) => return Err(error),
            Err(DownloadError::Transient { error, retry_after }) => {
                let Some(delay) = retry_delay(attempt, retry_after) else {
                    return Err(error);
                };
                if !delay.is_zero() {
                    thread::sleep(delay);
                }
            }
        }
    }
    unreachable!("MAX_ATTEMPTS is non-zero")
}

fn is_transient_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::REQUEST_TIMEOUT
            | StatusCode::TOO_MANY_REQUESTS
            | StatusCode::INTERNAL_SERVER_ERROR
            | StatusCode::BAD_GATEWAY
            | StatusCode::SERVICE_UNAVAILABLE
            | StatusCode::GATEWAY_TIMEOUT
    )
}

fn classify_reqwest(err: reqwest::Error) -> DownloadError {
    let transient = !err.is_redirect() && !err.is_builder();
    let error: anyhow::Error = err.without_url().into();
    if transient {
        DownloadError::Transient {
            error,
            retry_after: None,
        }
    } else {
        DownloadError::Permanent(error)
    }
}

/// Parse an RFC 9110 `Retry-After` header value (delay-seconds or HTTP-date).
fn parse_retry_after(value: &str, now: Timestamp) -> Option<Duration> {
    let trimmed = value.trim();
    if let Ok(seconds) = trimmed.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let target = jiff::fmt::rfc2822::parse(trimmed).ok()?.timestamp();
    let delta = target.duration_since(now);
    if delta.is_negative() {
        Some(Duration::ZERO)
    } else {
        Duration::try_from(delta).ok()
    }
}

/// Return how long to wait after failed `attempt`, or `None` to stop retrying.
fn retry_delay(attempt: u32, retry_after: Option<Duration>) -> Option<Duration> {
    if attempt >= MAX_ATTEMPTS {
        return None;
    }
    match retry_after {
        Some(delay) if delay <= MAX_RETRY_AFTER => Some(delay),
        Some(_) => None,
        None => Some(INITIAL_BACKOFF.saturating_mul(1u32 << (attempt - 1))),
    }
}

impl From<TransferError> for DownloadError {
    fn from(error: TransferError) -> Self {
        match error {
            TransferError::Http(err) => classify_reqwest(err),
            TransferError::Limit(err) => Self::Permanent(err.into()),
            TransferError::TooLarge(_) => {
                Self::Permanent(anyhow!("source exceeded its pinned size"))
            }
            TransferError::Status(status) => {
                Self::Permanent(anyhow!("expected HTTP 200, received {status}"))
            }
        }
    }
}

async fn download(
    client: &Client,
    budget: TransferBudget,
    url: &Url,
    file: &mut File,
    pin: &FileDigest,
) -> std::result::Result<(), DownloadError> {
    let response = transport::send(
        client.get(url.clone()).header(ACCEPT_ENCODING, "identity"),
        Some(&budget),
    )
    .await?;
    let status = response.status();
    if status != StatusCode::OK {
        let error = anyhow!("expected HTTP 200, received {status}");
        if is_transient_status(status) {
            let retry_after = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| parse_retry_after(value, Timestamp::now()));
            return Err(DownloadError::Transient { error, retry_after });
        }
        return Err(DownloadError::Permanent(error));
    }
    if response
        .content_length()
        .is_some_and(|length| length != pin.size)
    {
        return Err(DownloadError::Permanent(anyhow!(
            "source Content-Length differs from its pin"
        )));
    }
    let mut hasher = Sha256::new();
    let mut written = 0u64;
    transport::stream_body::<DownloadError>(response, Some(&budget), Some(pin.size), |chunk| {
        file.write_all(chunk)
            .map_err(|err| DownloadError::Permanent(err.into()))?;
        hasher.update(chunk);
        written += chunk.len() as u64;
        Ok(())
    })
    .await?;
    if written != pin.size {
        return Err(DownloadError::Permanent(anyhow!(
            "source is shorter than its pinned size"
        )));
    }
    if hex::encode(hasher.finalize()) != pin.sha256 {
        return Err(DownloadError::Permanent(anyhow!(
            "source digest differs from its pin"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_parses_seconds_and_http_dates() {
        let now: Timestamp = "2026-01-01T12:00:00Z".parse().unwrap();
        assert_eq!(parse_retry_after("0", now), Some(Duration::ZERO));
        assert_eq!(
            parse_retry_after(" 15 ", now),
            Some(Duration::from_secs(15))
        );
        assert_eq!(
            parse_retry_after("Thu, 01 Jan 2026 12:00:25 GMT", now),
            Some(Duration::from_secs(25))
        );
        assert_eq!(
            parse_retry_after("Thu, 01 Jan 2026 11:59:00 GMT", now),
            Some(Duration::ZERO)
        );
        for invalid in ["", "-5", "soon"] {
            assert_eq!(parse_retry_after(invalid, now), None, "accepted {invalid}");
        }
    }

    #[test]
    fn retry_delay_backs_off_and_caps_retry_after() {
        assert_eq!(retry_delay(1, None), Some(Duration::from_secs(1)));
        assert_eq!(retry_delay(2, None), Some(Duration::from_secs(2)));
        assert_eq!(retry_delay(3, None), Some(Duration::from_secs(4)));
        assert_eq!(retry_delay(4, None), None);
        assert_eq!(retry_delay(1, Some(Duration::ZERO)), Some(Duration::ZERO));
        assert_eq!(
            retry_delay(1, Some(Duration::from_secs(60))),
            Some(Duration::from_secs(60))
        );
        assert_eq!(retry_delay(1, Some(Duration::from_secs(61))), None);
        assert_eq!(retry_delay(4, Some(Duration::ZERO)), None);
    }

    #[test]
    fn concurrent_cache_sources_handles_shared_objects() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let staging = dir.path().join("staging");
        let cache = dir.path().join("sources");
        fs::create_dir_all(&staging)?;

        let payload = b"shared source archive content for concurrent cache test\n";
        let src_path = staging.join("shared.tar");
        fs::write(&src_path, payload)?;
        let digest = |bytes: &[u8]| hex::encode(Sha256::digest(bytes));
        let zero = "0".repeat(64);
        let src_sha = digest(payload);

        let recipe_dir = dir.path().join("recipe");
        fs::create_dir_all(&recipe_dir)?;
        let manifest_path = recipe_dir.join("package.kdl");
        fs::write(
            &manifest_path,
            "schema-version 1 kind=\"package-manifest\"\n\
             package \"apps/shared\" publisher=\"demo\" version=\"1.0.0-1\" summary=\"test\" license=\"MIT\" homepage=\"https://example.org\" {\n\
                 file \"usr/bin/shared\"\n\
             }\n",
        )?;
        let manifest_sha = digest(&fs::read(&manifest_path)?);
        let recipe_path = recipe_dir.join("build.kdl");
        fs::write(
            &recipe_path,
            format!(
                "schema-version 1 kind=\"build-recipe\"\n\
                 build architecture=\"x86_64\" epoch=1 {{\n\
                     version \"1.0.0-1\" upstream-version=\"1.0.0\"\n\
                     toolchain solver=\"sat-v2\" {{\n\
                         publisher \"demo\" catalog-sha256=\"{zero}\" key-sha256=\"{zero}\"\n\
                         package \"build/base\"\n\
                     }}\n\
                     manifest \"package.kdl\" sha256=\"{manifest_sha}\"\n\
                     source \"shared.tar\" size={} sha256=\"{src_sha}\"\n\
                     script \"\"\"\n\
                     true\n\
                     \"\"\"\n\
                 }}\n",
                payload.len()
            ),
        )?;

        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..8 {
                let recipe = &recipe_path;
                let cache = &cache;
                let staging = &staging;
                handles.push(scope.spawn(move || {
                    cache_sources(
                        recipe,
                        cache,
                        SourceInput::Fetch {
                            local: Some(staging),
                        },
                    )
                }));
            }
            for handle in handles {
                assert_eq!(handle.join().unwrap()?, 1);
            }
            Ok::<_, anyhow::Error>(())
        })?;

        let cached = cache.join("sha256").join(&src_sha);
        assert_eq!(fs::read(&cached)?, payload);
        Ok(())
    }
}
