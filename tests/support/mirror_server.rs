//! An HTTP/2 mirror on localhost with the latency and bandwidth of a remote
//! one, for `tests/benchmark-mirror.py`.
//!
//! `mirror-server ROOT CERT KEY LATENCY_MS MBIT` prints the port it listens
//! on. Each response starts LATENCY_MS after its request, and all responses
//! together stay within MBIT megabits per second (0: no limit). It does not
//! model TCP slow start or packet loss, so real transfers of large files are
//! slower.

use std::{
    error::Error,
    future::poll_fn,
    net::Ipv4Addr,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use bytes::Bytes;
use h2::{RecvStream, server::SendResponse};
use http::{Request, Response, StatusCode};
use tokio::{
    io::AsyncReadExt,
    net::TcpListener,
    time::{Instant, sleep, sleep_until},
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{
        ServerConfig,
        pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    },
};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

const CHUNK: usize = 64 * 1024;
/// What NGINX allows by default.
const MAX_STREAMS: u32 = 128;

struct Mirror {
    root: PathBuf,
    latency: Duration,
    bytes_per_second: f64,
    /// When the simulated link has sent everything accepted so far.
    link_free: Mutex<Instant>,
}

impl Mirror {
    /// Wait until the link has carried `count` more bytes.
    async fn transmit(&self, count: usize) {
        if self.bytes_per_second > 0.0 {
            let done = {
                let mut free = self.link_free.lock().unwrap();
                *free = (*free).max(Instant::now())
                    + Duration::from_secs_f64(count as f64 / self.bytes_per_second);
                *free
            };
            sleep_until(done).await;
        }
    }

    async fn respond(
        &self,
        request: Request<RecvStream>,
        mut respond: SendResponse<Bytes>,
    ) -> Result<()> {
        sleep(self.latency).await;
        let relative = Path::new(request.uri().path().trim_start_matches('/'));
        let safe = relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)));
        let file = match tokio::fs::File::open(self.root.join(relative)).await {
            Ok(file) if safe => file,
            _ => {
                let missing = Response::builder().status(StatusCode::NOT_FOUND).body(())?;
                respond.send_response(missing, true)?;
                return Ok(());
            }
        };
        let mut left = file.metadata().await?.len();
        let head = Response::builder()
            .header("content-length", left)
            .body(())?;
        let mut body = respond.send_response(head, left == 0)?;
        let mut file = file.take(left);
        while left > 0 {
            let mut chunk = Vec::with_capacity(CHUNK.min(left as usize));
            if file.read_buf(&mut chunk).await? == 0 {
                return Err("file truncated while serving it".into());
            }
            left -= chunk.len() as u64;
            self.transmit(chunk.len()).await;
            let mut chunk = Bytes::from(chunk);
            while !chunk.is_empty() {
                body.reserve_capacity(chunk.len());
                let ready = poll_fn(|context| body.poll_capacity(context))
                    .await
                    .ok_or("stream closed")??;
                let part = chunk.split_to(ready.min(chunk.len()));
                body.send_data(part, left == 0 && chunk.is_empty())?;
            }
        }
        Ok(())
    }
}

fn main() -> Result<()> {
    tokio::runtime::Runtime::new()?.block_on(serve())
}

async fn serve() -> Result<()> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let [root, certificate, key, latency, mbit] = arguments.as_slice() else {
        return Err("usage: mirror-server ROOT CERT KEY LATENCY_MS MBIT".into());
    };
    let mirror = Arc::new(Mirror {
        root: root.into(),
        latency: Duration::from_millis(latency.parse()?),
        bytes_per_second: mbit.parse::<f64>()? * 125_000.0,
        link_free: Mutex::new(Instant::now()),
    });
    let mut tls = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            CertificateDer::pem_file_iter(certificate)?.collect::<std::result::Result<_, _>>()?,
            PrivateKeyDer::from_pem_file(key)?,
        )?;
    tls.alpn_protocols = vec![b"h2".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(tls));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    println!("{}", listener.local_addr()?.port());
    loop {
        let (socket, _) = listener.accept().await?;
        socket.set_nodelay(true)?;
        let (acceptor, mirror) = (acceptor.clone(), mirror.clone());
        tokio::spawn(async move {
            let socket = acceptor.accept(socket).await?;
            let mut connection = h2::server::Builder::new()
                .max_concurrent_streams(MAX_STREAMS)
                .handshake(socket)
                .await?;
            while let Some(request) = connection.accept().await {
                let (request, respond) = request?;
                let mirror = mirror.clone();
                tokio::spawn(async move { mirror.respond(request, respond).await });
            }
            Result::Ok(())
        });
    }
}
