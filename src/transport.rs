use std::{
    ffi::OsStr,
    fmt, io,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use futures_util::TryStreamExt;
use reqwest::{Client, ClientBuilder, RequestBuilder, Response, StatusCode, redirect::Policy};
use url::Url;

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

pub(crate) fn https_client() -> ClientBuilder {
    Client::builder()
        .user_agent(USER_AGENT)
        .referer(false)
        .https_only(true)
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(READ_TIMEOUT)
}

/// Bounds for one mirror operation that holds a repository lock.
///
/// The deadline covers the whole operation, including every metadata and payload
/// request. The throughput floor applies separately to each response body.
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
        }
    }
}

/// A started operation deadline shared by every request in that operation.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TransferBudget {
    deadline: Instant,
    limits: TransferLimits,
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
        RateMeter::new(*self, Instant::now())
    }
}

/// Enforces the operation deadline and the throughput floor for one response body.
#[derive(Debug)]
pub(crate) struct RateMeter {
    budget: TransferBudget,
    window_start: Instant,
    window_bytes: u64,
}

impl RateMeter {
    fn new(budget: TransferBudget, now: Instant) -> Self {
        Self {
            budget,
            window_start: now,
            window_bytes: 0,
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
        self.window_bytes = self.window_bytes.saturating_add(bytes as u64);
        let elapsed = now.saturating_duration_since(self.window_start);
        if elapsed >= RATE_WINDOW {
            let required = self
                .budget
                .limits
                .min_rate
                .saturating_mul(RATE_WINDOW.as_secs());
            // Count the chunk that ends the window, but not a long stall before it.
            if self.window_bytes < required {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!(
                        "mirror transfer fell below {} bytes per second ({MIN_RATE_VARIABLE})",
                        self.budget.limits.min_rate
                    ),
                ));
            }
            self.window_start = now;
            self.window_bytes = 0;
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
        };
        let mut meter = RateMeter::new(budget, start);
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

        let mut meter = RateMeter::new(budget, start);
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
        };
        let url = Url::parse("http://127.0.0.1:1/never").unwrap();
        let err = rt
            .block_on(get_bytes(&client, url, 16, Some(&expired)))
            .unwrap_err();
        assert!(matches!(err, TransferError::Limit(_)));

        Ok(())
    }
}
