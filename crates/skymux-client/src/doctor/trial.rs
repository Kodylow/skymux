//! Opens the same kind of page in two ways, taking turns, to show whether a fix really helps.

use super::Exam;
use crate::recorder::measure::{in_order, round};
use crate::recorder::packets::random;
use crate::recorder::speed::{get, read_head};
use serde::{Deserialize, Serialize};
use skymux_net::parse_server_name;
use std::io;
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;

const TURNS: usize = 3;
/// Sites that each page opens one after another, as pages do with their fonts, scripts and ads.
const SITES: usize = 2;
const ROUNDS: usize = 3;
const FILES: usize = 4;
const FILE_BYTES: usize = 60_000;
/// What a page counts for that never finishes.
const GIVE_UP: Duration = Duration::from_secs(15);

/// The most data one comparison uses.
pub const TRIAL_MB: u64 = (2 * TURNS * ROUNDS * FILES * FILE_BYTES) as u64 / 1_000_000 + 1;

/// Seconds to load the test page, the middle one of three tries.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Trial {
    pub without: f64,
    /// `None` if there was nothing to compare with.
    pub with: Option<f64>,
}

impl Trial {
    /// Whether the fix made a difference that chance doesn't explain.
    pub fn is_better(&self) -> bool {
        self.with.is_some_and(|with| with < self.without * 0.8)
    }
}

/// Load the test page straight, and through the HTTP proxy at `with`, in turns.
pub async fn compare(exam: &Exam, with: Option<SocketAddr>) -> Trial {
    let mut times = [Vec::new(), Vec::new()];
    // Each load gets names that no cache on this device has seen from us.
    let mut names = exam.names.chunks(SITES);
    for _ in 0..TURNS {
        for i in shuffled() {
            if i == 1 && with.is_none() {
                continue;
            }
            let sites = names.next().unwrap_or_default();
            let started = Instant::now();
            let loading = load(exam, sites, if i == 1 { with } else { None });
            let took = match tokio::time::timeout(GIVE_UP, loading).await {
                Ok(Ok(())) => started.elapsed(),
                _ => GIVE_UP,
            };
            times[i].push(took.as_secs_f64());
        }
    }
    let [without, with] = times.map(|mut times| {
        times.sort_by(f64::total_cmp);
        times.get(times.len() / 2).map(|t| round(*t, 2))
    });
    Trial {
        without: without.unwrap_or_default(),
        with,
    }
}

async fn load(exam: &Exam, sites: &[String], proxy: Option<SocketAddr>) -> io::Result<()> {
    for site in sites {
        open(exam, site, 443, proxy).await?;
    }
    let targets = &exam.targets;
    let opening = (0..FILES).map(|_| {
        let exam = exam.clone();
        async move {
            let targets = &exam.targets;
            open(&exam, &targets.speed_host, targets.speed_port, proxy).await
        }
    });
    let mut lines = Vec::new();
    for stream in in_order(opening).await {
        lines.push(stream?);
    }
    for _ in 0..ROUNDS {
        let host = targets.speed_host.clone();
        let fetching = std::mem::take(&mut lines).into_iter().map(|mut stream| {
            let host = host.clone();
            async move {
                fetch(&mut stream, &host).await?;
                io::Result::Ok(stream)
            }
        });
        for stream in in_order(fetching).await {
            lines.push(stream?);
        }
    }
    Ok(())
}

async fn fetch(stream: &mut TlsStream<TcpStream>, host: &str) -> io::Result<()> {
    get(stream, host, &format!("/__down?bytes={FILE_BYTES}")).await?;
    let head = read_head(stream).await?;
    if head.status != Some(200) {
        return Err(io::Error::other("the test server refused"));
    }
    let mut left = (FILE_BYTES as u64).saturating_sub(head.extra);
    let mut buf = vec![0; 16 * 1024];
    while left > 0 {
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        left = left.saturating_sub(n as u64);
    }
    Ok(())
}

/// A secure connection to `host`, opened the way a browser would with or without a proxy.
async fn open(
    exam: &Exam,
    host: &str,
    port: u16,
    proxy: Option<SocketAddr>,
) -> io::Result<TlsStream<TcpStream>> {
    let tcp = match proxy {
        None => TcpStream::connect((host, port)).await?,
        Some(proxy) => {
            let mut tcp = TcpStream::connect(proxy).await?;
            let ask = format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n\r\n");
            tcp.write_all(ask.as_bytes()).await?;
            if read_head(&mut tcp).await?.status != Some(200) {
                return Err(io::Error::other("SkyMux couldn't connect"));
            }
            tcp
        }
    };
    tcp.set_nodelay(true)?;
    let name = parse_server_name(host).map_err(io::Error::other)?;
    TlsConnector::from(exam.targets.tls.clone())
        .connect(name, tcp)
        .await
}

/// Both ways in a random order, so that neither profits from always going second.
fn shuffled() -> [usize; 2] {
    if random::<1>()[0] & 1 == 0 {
        [0, 1]
    } else {
        [1, 0]
    }
}
