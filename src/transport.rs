use std::{
    ffi::OsStr,
    fmt,
    fs::{self, File},
    io::{self, Read},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use futures_util::TryStreamExt;
use reqwest::{
    Certificate, Client, ClientBuilder, Identity, RequestBuilder, Response, StatusCode,
    header::{AUTHORIZATION, HeaderMap, HeaderValue},
    redirect::Policy,
};
use serde::{Deserialize, Serialize};
use url::Url;

const CA_CERT_LIMIT: u64 = 1024 * 1024;
const CLIENT_CERT_LIMIT: u64 = 256 * 1024;
const CLIENT_KEY_LIMIT: u64 = 64 * 1024;
const BEARER_TOKEN_LIMIT: u64 = 8 * 1024;

const DEADLINE_VARIABLE: &str = "CPS_TRANSFER_DEADLINE_SECONDS";
const MIN_RATE_VARIABLE: &str = "CPS_TRANSFER_MIN_BYTES_PER_SECOND";
const DEFAULT_DEADLINE: Duration = Duration::from_secs(4 * 60 * 60);
const DEFAULT_MIN_RATE: u64 = 4096;
/// Each response body must deliver the minimum rate over every window of this length.
pub(crate) const RATE_WINDOW: Duration = Duration::from_secs(60);
/// The longest a single read may stall before the transfer fails.
pub(crate) const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Product token sent on every CPS HTTPS request.
const USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));

/// The single-threaded runtime every network operation blocks on.
pub(crate) fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

/// Optional TLS client authentication, private CA bundle, and bearer token
/// file for HTTPS mirrors.
///
/// Only file paths are stored; secret contents are read on demand with strict
/// permission checks and redacted from debug formatting.
#[derive(Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MirrorAuth {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_cert: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_cert: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_key: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bearer_token_file: Option<PathBuf>,
}

impl fmt::Debug for MirrorAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MirrorAuth")
            .field("ca_cert", &self.ca_cert)
            .field("client_cert", &self.client_cert)
            .field(
                "client_key",
                &self.client_key.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "bearer_token_file",
                &self.bearer_token_file.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl MirrorAuth {
    pub(crate) fn is_empty(&self) -> bool {
        self.ca_cert.is_none()
            && self.client_cert.is_none()
            && self.client_key.is_none()
            && self.bearer_token_file.is_none()
    }

    /// Whether this auth configuration sends client credentials (mTLS identity
    /// or bearer token) rather than only adding private CA trust roots.
    pub(crate) fn has_credentials(&self) -> bool {
        self.client_cert.is_some() || self.client_key.is_some() || self.bearer_token_file.is_some()
    }

    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            self.client_cert.is_some() == self.client_key.is_some(),
            "mirror authentication requires both client-cert and client-key"
        );
        for (label, path) in [
            ("ca-cert", self.ca_cert.as_deref()),
            ("client-cert", self.client_cert.as_deref()),
            ("client-key", self.client_key.as_deref()),
            ("bearer-token-file", self.bearer_token_file.as_deref()),
        ] {
            if let Some(path) = path {
                ensure!(
                    !path.as_os_str().is_empty(),
                    "mirror auth {label} path must not be empty"
                );
                ensure!(
                    path.is_absolute(),
                    "mirror auth {label} path {} must be absolute",
                    path.display()
                );
            }
        }
        Ok(())
    }
}

pub(crate) fn https_client() -> ClientBuilder {
    Client::builder()
        .user_agent(USER_AGENT)
        .referer(false)
        .https_only(true)
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(READ_TIMEOUT)
        .http2_initial_stream_window_size(2 * 1024 * 1024)
        .http2_initial_connection_window_size(8 * 1024 * 1024)
        .http2_adaptive_window(true)
}

/// Build an HTTPS client configured with optional private CA certificates,
/// mTLS client identity, and a sensitive `Authorization: Bearer` header.
pub(crate) fn https_client_with_auth(auth: Option<&MirrorAuth>) -> Result<ClientBuilder> {
    let mut builder = https_client();
    let Some(auth) = auth.filter(|auth| !auth.is_empty()) else {
        return Ok(builder);
    };
    auth.validate()?;
    if let Some(ca_path) = &auth.ca_cert {
        let pem = read_bounded_file(ca_path, CA_CERT_LIMIT, false, "mirror CA certificate")?;
        let certs = Certificate::from_pem_bundle(&pem)
            .with_context(|| format!("parsing mirror CA certificate {}", ca_path.display()))?;
        ensure!(
            !certs.is_empty(),
            "mirror CA certificate {} contains no PEM certificates",
            ca_path.display()
        );
        for cert in certs {
            builder = builder.add_root_certificate(cert);
        }
    }
    if let (Some(cert_path), Some(key_path)) = (&auth.client_cert, &auth.client_key) {
        let mut combined = read_bounded_file(
            cert_path,
            CLIENT_CERT_LIMIT,
            false,
            "mirror client certificate",
        )?;
        if !combined.ends_with(b"\n") {
            combined.push(b'\n');
        }
        let key = read_bounded_file(key_path, CLIENT_KEY_LIMIT, true, "mirror client key")?;
        combined.extend_from_slice(&key);
        let identity = Identity::from_pem(&combined).with_context(|| {
            format!(
                "loading mirror client identity from {} and {}",
                cert_path.display(),
                key_path.display()
            )
        })?;
        builder = builder.identity(identity);
    }
    if let Some(token_path) = &auth.bearer_token_file {
        let raw = read_bounded_file(
            token_path,
            BEARER_TOKEN_LIMIT,
            true,
            "mirror bearer token file",
        )?;
        let token = String::from_utf8(raw).with_context(|| {
            format!("mirror bearer token {} is not UTF-8", token_path.display())
        })?;
        let token = token.trim_end_matches(['\r', '\n']);
        ensure!(
            !token.is_empty() && token.bytes().all(|b| (0x21..=0x7e).contains(&b)),
            "mirror bearer token {} must be a single non-empty line of printable ASCII without whitespace",
            token_path.display()
        );
        let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
            .context("invalid mirror bearer token header")?;
        value.set_sensitive(true);
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, value);
        builder = builder.default_headers(headers);
    }
    Ok(builder)
}

fn read_bounded_file(path: &Path, limit: u64, private: bool, label: &str) -> Result<Vec<u8>> {
    let meta = fs::metadata(path).with_context(|| format!("opening {label} {}", path.display()))?;
    ensure!(
        meta.is_file(),
        "{label} {} is not a regular file",
        path.display()
    );
    if private {
        let mode = meta.permissions().mode();
        ensure!(
            mode & 0o077 == 0,
            "{label} {} must not be accessible to group or others (chmod 600)",
            path.display()
        );
    }
    ensure!(
        meta.len() <= limit,
        "{label} {} exceeds {limit} bytes",
        path.display()
    );
    let mut file =
        File::open(path).with_context(|| format!("opening {label} {}", path.display()))?;
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.by_ref()
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("reading {label} {}", path.display()))?;
    ensure!(
        bytes.len() as u64 <= limit,
        "{label} {} exceeds {limit} bytes",
        path.display()
    );
    Ok(bytes)
}

/// Bounds for one mirror operation that holds a repository lock.
///
/// The deadline covers the whole operation, including every metadata and payload
/// request. The throughput floor applies to all response bodies together: many
/// downloads that share a slow connection are each slow, but not stalled.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TransferLimits {
    pub deadline: Duration,
    pub min_rate: u64,
}

impl Default for TransferLimits {
    fn default() -> Self {
        Self {
            deadline: DEFAULT_DEADLINE,
            min_rate: DEFAULT_MIN_RATE,
        }
    }
}

impl TransferLimits {
    /// Read `CPS_TRANSFER_DEADLINE_SECONDS` and `CPS_TRANSFER_MIN_BYTES_PER_SECOND`.
    pub(crate) fn from_env() -> Result<Self> {
        Self::parse(
            std::env::var_os(DEADLINE_VARIABLE).as_deref(),
            std::env::var_os(MIN_RATE_VARIABLE).as_deref(),
        )
    }

    fn parse(deadline: Option<&OsStr>, min_rate: Option<&OsStr>) -> Result<Self> {
        fn number(name: &str, value: &OsStr) -> Result<u64> {
            value
                .to_str()
                .filter(|value| !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|value| value.parse().ok())
                .with_context(|| format!("{name} must be a decimal integer"))
        }
        let mut limits = Self::default();
        if let Some(value) = deadline {
            let seconds = number(DEADLINE_VARIABLE, value)?;
            ensure!(
                (1..=7 * 24 * 60 * 60).contains(&seconds),
                "{DEADLINE_VARIABLE} must be between 1 second and 7 days"
            );
            limits.deadline = Duration::from_secs(seconds);
        }
        if let Some(value) = min_rate {
            limits.min_rate = number(MIN_RATE_VARIABLE, value)?;
        }
        Ok(limits)
    }

    pub(crate) fn start(self) -> TransferBudget {
        TransferBudget {
            deadline: Instant::now() + self.deadline,
            limits: self,
            received: Arc::default(),
        }
    }
}

/// A started operation deadline shared by every request in that operation.
#[derive(Clone, Debug)]
pub(crate) struct TransferBudget {
    deadline: Instant,
    limits: TransferLimits,
    /// Bytes of every response body so far.
    received: Arc<AtomicU64>,
}

impl TransferBudget {
    /// Time left before the operation deadline, or an error once it has passed.
    pub(crate) fn remaining(&self) -> std::io::Result<Duration> {
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(|| self.deadline_error())
    }

    fn deadline_error(&self) -> std::io::Error {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!(
                "mirror transfer exceeded the {} second deadline ({DEADLINE_VARIABLE})",
                self.limits.deadline.as_secs()
            ),
        )
    }

    pub(crate) fn meter(&self) -> RateMeter {
        RateMeter::new(self.clone(), Instant::now())
    }
}

/// Enforces the operation deadline and the throughput floor while one response
/// body arrives.
#[derive(Debug)]
pub(crate) struct RateMeter {
    budget: TransferBudget,
    window_start: Instant,
    /// What the operation had received when the window started.
    received_before: u64,
}

impl RateMeter {
    fn new(budget: TransferBudget, now: Instant) -> Self {
        Self {
            received_before: budget.received.load(Ordering::Relaxed),
            budget,
            window_start: now,
        }
    }

    /// Account for a received chunk. Stalls are bounded by the read timeout, so a
    /// check on each arrival catches a body that trickles below the floor.
    pub(crate) fn record(&mut self, bytes: usize) -> std::io::Result<()> {
        self.record_at(bytes, Instant::now())
    }

    fn record_at(&mut self, bytes: usize, now: Instant) -> std::io::Result<()> {
        if now >= self.budget.deadline {
            return Err(self.budget.deadline_error());
        }
        let bytes = bytes as u64;
        let received = self.budget.received.fetch_add(bytes, Ordering::Relaxed) + bytes;
        let elapsed = now.saturating_duration_since(self.window_start);
        if elapsed >= RATE_WINDOW {
            let required = self
                .budget
                .limits
                .min_rate
                .saturating_mul(RATE_WINDOW.as_secs());
            // Count the chunk that ends the window, but not a long stall before it.
            if received - self.received_before < required {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!(
                        "mirror transfer fell below {} bytes per second ({MIN_RATE_VARIABLE})",
                        self.budget.limits.min_rate
                    ),
                ));
            }
            self.window_start = now;
            self.received_before = received;
        }
        Ok(())
    }
}

/// Failure while sending an HTTPS request or streaming its response body.
#[derive(Debug)]
pub(crate) enum TransferError {
    /// The operation deadline expired or throughput fell below the floor.
    Limit(io::Error),
    /// The HTTP client failed while connecting, sending, or reading the body.
    Http(reqwest::Error),
    /// The server returned an unexpected HTTP status.
    Status(StatusCode),
    /// The response body exceeded the caller's byte cap.
    TooLarge(u64),
}

impl fmt::Display for TransferError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Limit(err) => err.fmt(f),
            Self::Http(err) => err.fmt(f),
            Self::Status(status) => write!(f, "HTTP status {status}"),
            Self::TooLarge(limit) => write!(f, "the file exceeds the {limit}-byte limit"),
        }
    }
}

impl std::error::Error for TransferError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Limit(err) => Some(err),
            Self::Http(err) => Some(err),
            Self::Status(_) | Self::TooLarge(_) => None,
        }
    }
}

/// Attribute a client timeout to the operation deadline once that deadline has passed.
pub(crate) fn classify_timeout(
    err: reqwest::Error,
    budget: Option<&TransferBudget>,
) -> TransferError {
    if err.is_timeout()
        && let Some(budget) = budget
        && let Err(limit) = budget.remaining()
    {
        return TransferError::Limit(limit);
    }
    TransferError::Http(err)
}

/// Send `request`, bounding the whole exchange by `budget` when one is active.
pub(crate) async fn send(
    request: RequestBuilder,
    budget: Option<&TransferBudget>,
) -> std::result::Result<Response, TransferError> {
    let request = match budget {
        Some(budget) => request.timeout(budget.remaining().map_err(TransferError::Limit)?),
        None => request,
    };
    request
        .send()
        .await
        .map_err(|err| classify_timeout(err, budget))
}

/// Send a GET request that must succeed with HTTP 200.
pub(crate) async fn get_ok(
    client: &Client,
    url: Url,
    budget: Option<&TransferBudget>,
) -> std::result::Result<Response, TransferError> {
    let response = send(client.get(url), budget).await?;
    match response.status() {
        StatusCode::OK => Ok(response),
        status => Err(TransferError::Status(status)),
    }
}

/// Send a GET request, returning `Ok(None)` on 404 or 410 and requiring 200 otherwise.
pub(crate) async fn get_optional(
    client: &Client,
    url: Url,
    budget: Option<&TransferBudget>,
) -> std::result::Result<Option<Response>, TransferError> {
    let response = send(client.get(url), budget).await?;
    match response.status() {
        StatusCode::NOT_FOUND | StatusCode::GONE => Ok(None),
        StatusCode::OK => Ok(Some(response)),
        status => Err(TransferError::Status(status)),
    }
}

/// Stream `response` into `on_chunk`, enforcing an optional transfer budget and byte limit.
pub(crate) async fn stream_body<E>(
    response: Response,
    budget: Option<&TransferBudget>,
    limit: Option<u64>,
    mut on_chunk: impl FnMut(&[u8]) -> std::result::Result<(), E>,
) -> std::result::Result<(), E>
where
    E: From<TransferError>,
{
    if let Some(limit) = limit
        && response.content_length().is_some_and(|len| len > limit)
    {
        return Err(TransferError::TooLarge(limit).into());
    }
    let mut meter = budget.map(TransferBudget::meter);
    let mut total = 0u64;
    let mut chunks = response.bytes_stream();
    while let Some(chunk) = chunks
        .try_next()
        .await
        .map_err(|err| classify_timeout(err, budget))?
    {
        if let Some(meter) = &mut meter {
            meter.record(chunk.len()).map_err(TransferError::Limit)?;
        }
        if let Some(limit) = limit {
            total = total
                .checked_add(chunk.len() as u64)
                .filter(|&n| n <= limit)
                .ok_or(TransferError::TooLarge(limit))?;
        }
        on_chunk(&chunk)?;
    }
    Ok(())
}

/// Fetch a small file into memory, returning `Ok(None)` on 404 or 410.
pub(crate) async fn get_bytes(
    client: &Client,
    url: Url,
    limit: u64,
    budget: Option<&TransferBudget>,
) -> std::result::Result<Option<Vec<u8>>, TransferError> {
    let Some(response) = get_optional(client, url, budget).await? else {
        return Ok(None);
    };
    let mut body = Vec::new();
    stream_body::<TransferError>(response, budget, Some(limit), |chunk| {
        body.extend_from_slice(chunk);
        Ok(())
    })
    .await?;
    Ok(Some(body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_parse_overrides_and_reject_invalid_values() -> Result<()> {
        assert_eq!(
            TransferLimits::parse(None, None)?,
            TransferLimits::default()
        );
        let limits = TransferLimits::parse(Some(OsStr::new("90")), Some(OsStr::new("0")))?;
        assert_eq!(limits.deadline, Duration::from_secs(90));
        assert_eq!(limits.min_rate, 0);
        for invalid in ["", "0", "-1", "1e3", "999999999"] {
            assert!(TransferLimits::parse(Some(OsStr::new(invalid)), None).is_err());
        }
        assert!(TransferLimits::parse(None, Some(OsStr::new("fast"))).is_err());
        Ok(())
    }

    #[test]
    fn meter_rejects_a_trickling_body_and_the_deadline() {
        let limits = TransferLimits {
            deadline: Duration::from_secs(600),
            min_rate: 100,
        };
        let start = Instant::now();
        let budget = TransferBudget {
            deadline: start + limits.deadline,
            limits,
            received: Arc::default(),
        };
        let mut meter = RateMeter::new(budget.clone(), start);
        // A fast first window cannot buy time for a later trickle.
        meter
            .record_at(1_000_000, start + Duration::from_secs(1))
            .unwrap();
        meter
            .record_at(1, start + Duration::from_secs(61))
            .expect("the first window met the floor");
        meter
            .record_at(10, start + Duration::from_secs(90))
            .expect("the window is still open");
        let error = meter
            .record_at(10, start + Duration::from_secs(125))
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);

        // Other downloads of the operation count towards the floor.
        let mut slow = RateMeter::new(budget.clone(), start);
        budget.received.fetch_add(6000, Ordering::Relaxed);
        slow.record_at(1, start + Duration::from_secs(60)).unwrap();
        slow.record_at(1, start + Duration::from_secs(120))
            .unwrap_err();

        let mut meter = RateMeter::new(budget.clone(), start);
        meter
            .record_at(6000, start + Duration::from_secs(60))
            .expect("exactly the floor");
        let error = meter
            .record_at(1_000_000, start + Duration::from_secs(600))
            .unwrap_err();
        assert!(error.to_string().contains("deadline"));
        assert!(budget.remaining().is_ok());
    }

    fn serve_once(response: &'static [u8]) -> (Url, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(response);
            let _ = stream.flush();
        });
        (Url::parse(&format!("http://{addr}/item")).unwrap(), handle)
    }

    #[test]
    fn get_bytes_and_get_ok_handle_status_and_size_limits() -> Result<()> {
        let rt = runtime()?;
        let client = Client::new();

        // 200 OK within limit
        let (url, server) = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello");
        let body = rt.block_on(get_bytes(&client, url, 5, None))?;
        server.join().unwrap();
        assert_eq!(body.as_deref(), Some(b"hello".as_slice()));

        // 404 and 410 map to Ok(None) for get_bytes, but Status for get_ok
        for raw in [
            &b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n"[..],
            &b"HTTP/1.1 410 Gone\r\nContent-Length: 0\r\n\r\n"[..],
        ] {
            let (url, server) = serve_once(raw);
            let body = rt.block_on(get_bytes(&client, url, 16, None))?;
            server.join().unwrap();
            assert_eq!(body, None);
        }

        let (url, server) = serve_once(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
        let err = rt.block_on(get_ok(&client, url, None)).unwrap_err();
        server.join().unwrap();
        assert!(matches!(err, TransferError::Status(StatusCode::NOT_FOUND)));

        // Unexpected 5xx status
        let (url, server) =
            serve_once(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n");
        let err = rt.block_on(get_bytes(&client, url, 16, None)).unwrap_err();
        server.join().unwrap();
        assert!(matches!(
            err,
            TransferError::Status(StatusCode::SERVICE_UNAVAILABLE)
        ));

        // Oversized response rejected via Content-Length
        let (url, server) = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nhello!");
        let err = rt.block_on(get_bytes(&client, url, 5, None)).unwrap_err();
        server.join().unwrap();
        assert!(matches!(err, TransferError::TooLarge(5)));

        // Oversized chunked response rejected mid-stream without Content-Length
        let (url, server) = serve_once(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n3\r\ndef\r\n0\r\n\r\n",
        );
        let err = rt.block_on(get_bytes(&client, url, 5, None)).unwrap_err();
        server.join().unwrap();
        assert!(matches!(err, TransferError::TooLarge(5)));

        // Expired transfer budget fails with TransferError::Limit before connecting
        let expired = TransferBudget {
            deadline: Instant::now() - Duration::from_secs(1),
            limits: TransferLimits::default(),
            received: Arc::default(),
        };
        let url = Url::parse("http://127.0.0.1:1/never").unwrap();
        let err = rt
            .block_on(get_bytes(&client, url, 16, Some(&expired)))
            .unwrap_err();
        assert!(matches!(err, TransferError::Limit(_)));

        Ok(())
    }

    #[test]
    fn mirror_auth_enforces_permissions_redacts_debug_and_loads_credentials() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let token = dir.path().join("bearer.token");
        fs::write(&token, "super-secret-token\n")?;
        // World/group-readable token file must be rejected.
        fs::set_permissions(&token, fs::Permissions::from_mode(0o644))?;
        let auth = MirrorAuth {
            bearer_token_file: Some(token.clone()),
            ..MirrorAuth::default()
        };
        assert!(https_client_with_auth(Some(&auth)).is_err());

        // Mode 0600 is accepted and Debug redacts secret paths.
        fs::set_permissions(&token, fs::Permissions::from_mode(0o600))?;
        let debug = format!("{auth:?}");
        assert!(!debug.contains("bearer.token"));
        assert!(debug.contains("<redacted>"));
        let _client = https_client_with_auth(Some(&auth))?.build()?;

        // Reject whitespace or multiline bearer tokens.
        fs::write(&token, "token with space\n")?;
        assert!(https_client_with_auth(Some(&auth)).is_err());

        // Reject client-cert without client-key.
        let half = MirrorAuth {
            client_cert: Some(dir.path().join("client.crt")),
            ..MirrorAuth::default()
        };
        assert!(half.validate().is_err());

        // If openssl is available, verify real PEM CA + mTLS client identity loading.
        if std::process::Command::new("openssl")
            .arg("version")
            .output()
            .is_ok_and(|out| out.status.success())
        {
            let cert = dir.path().join("client.crt");
            let key = dir.path().join("client.key");
            let status = std::process::Command::new("openssl")
                .args([
                    "req",
                    "-x509",
                    "-newkey",
                    "ec",
                    "-pkeyopt",
                    "ec_paramgen_curve:P-256",
                    "-nodes",
                    "-days",
                    "1",
                    "-subj",
                    "/CN=cps-test",
                    "-keyout",
                ])
                .arg(&key)
                .arg("-out")
                .arg(&cert)
                .stderr(std::process::Stdio::null())
                .status()?;
            assert!(status.success());

            fs::set_permissions(&key, fs::Permissions::from_mode(0o644))?;
            fs::write(&token, "valid-token-123\n")?;
            let full = MirrorAuth {
                ca_cert: Some(cert.clone()),
                client_cert: Some(cert),
                client_key: Some(key.clone()),
                bearer_token_file: Some(token),
            };
            // World-readable private key must fail.
            assert!(https_client_with_auth(Some(&full)).is_err());

            fs::set_permissions(&key, fs::Permissions::from_mode(0o600))?;
            let _mtls_client = https_client_with_auth(Some(&full))?.build()?;
        }
        Ok(())
    }
}
