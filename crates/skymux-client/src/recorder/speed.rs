//! Timed downloads and uploads, and the round trip of a small encrypted request.

use super::measure::{in_order, millis, round};
use super::packets::{resolve, PacketRun};
use super::targets::{Plan, Targets};
use serde::{Deserialize, Serialize};
use skymux_net::{parse_server_name, tcp_counters, SendQueue, TcpCounters};
use std::io::{self, ErrorKind};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout_at;
use tokio_rustls::{client::TlsStream, TlsConnector};

const SAMPLE: Duration = Duration::from_millis(500);
/// How often an upload updates its progress while the link accepts nothing.
const UPLOAD_CHECK: Duration = Duration::from_millis(100);
const MAX_HEAD_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Down,
    Up,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Transfer {
    pub direction: Direction,
    pub connections: u32,
    /// From sending the request to the last byte, or to the time limit.
    pub seconds: f64,
    pub bytes: u64,
    pub first_byte_ms: Option<f64>,
    /// Average from the first byte on. It includes the time the connections took to speed up.
    pub mbps: Option<f64>,
    /// Total bytes at each half second.
    pub progress: Vec<u64>,
    /// What the kernel counted, one entry per connection. Linux and Android only. Equipment that
    /// splits the connection on the plane hides the satellite's losses from these.
    pub tcp: Vec<TcpCounters>,
    /// Why connections ended early, if any did.
    pub errors: Vec<String>,
    /// Small packets sent alongside.
    pub packets: Vec<PacketRun>,
}

#[derive(Clone, Copy)]
pub(super) struct TransferSpec {
    pub(super) direction: Direction,
    pub(super) connections: u32,
    pub(super) max_bytes: u64,
}

pub(crate) struct Head {
    pub(crate) status: Option<u16>,
    length: Option<u64>,
    /// Body bytes that arrived with the head.
    pub(crate) extra: u64,
}

pub(crate) async fn get(
    stream: &mut (impl AsyncWrite + Unpin),
    host: &str,
    path: &str,
) -> io::Result<()> {
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: SkyMux/{}\r\n\r\n",
        env!("CARGO_PKG_VERSION")
    );
    stream.write_all(request.as_bytes()).await?;
    stream.flush().await
}

pub(crate) async fn read_head(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<Head> {
    let mut head = Vec::new();
    loop {
        if let Some(parsed) = parse_head(&head) {
            return Ok(parsed);
        }
        if head.len() > MAX_HEAD_BYTES {
            return Err(ErrorKind::InvalidData.into());
        }
        if stream.read_buf(&mut head).await? == 0 {
            return Err(ErrorKind::UnexpectedEof.into());
        }
    }
}

fn parse_head(received: &[u8]) -> Option<Head> {
    let end = received.windows(4).position(|w| w == b"\r\n\r\n")?;
    let text = String::from_utf8_lossy(&received[..end]);
    Some(Head {
        status: parse_status(&text),
        length: header(&text, "content-length").and_then(|v| v.parse().ok()),
        extra: (received.len() - end - 4) as u64,
    })
}

/// The status code in the first line of a response head.
pub(crate) fn parse_status(head: &str) -> Option<u16> {
    head.lines().next()?.split_whitespace().nth(1)?.parse().ok()
}

/// The first header called `name`, whatever its capitals.
pub(crate) fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines()
        .skip(1)
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim())
}

fn require_ok(head: &Head) -> io::Result<()> {
    match head.status {
        Some(200) => Ok(()),
        Some(code) => Err(io::Error::other(format!("the server answered {code}"))),
        None => Err(ErrorKind::InvalidData.into()),
    }
}

/// An encrypted connection to the speed server.
pub(crate) struct Connection {
    stream: TlsStream<TcpStream>,
    host: String,
}

impl Connection {
    pub(crate) async fn open(targets: &Targets, port: u16, timeout: Duration) -> io::Result<Self> {
        tokio::time::timeout(timeout, async {
            let addr = resolve(&targets.speed_host, port, timeout).await?;
            Self::open_at(targets, addr).await
        })
        .await?
    }

    /// Like [`Self::open`], for callers that looked the address up and keep time themselves.
    pub(crate) async fn open_at(targets: &Targets, addr: SocketAddr) -> io::Result<Self> {
        let host = targets.speed_host.clone();
        let tls = TlsConnector::from(targets.tls.clone());
        let tcp = TcpStream::connect(addr).await?;
        tcp.set_nodelay(true)?;
        let name = parse_server_name(&host).map_err(io::Error::other)?;
        let stream = tls.connect(name, tcp).await?;
        Ok(Self { stream, host })
    }

    fn tcp(&self) -> &TcpStream {
        self.stream.get_ref().0
    }

    /// The round trip of a request with an empty answer.
    pub(crate) async fn reply(&mut self, timeout: Duration) -> io::Result<Duration> {
        let started = Instant::now();
        tokio::time::timeout(timeout, async {
            get(&mut self.stream, &self.host, "/__down?bytes=0").await?;
            let head = read_head(&mut self.stream).await?;
            require_ok(&head)?;
            if head.length != Some(0) || head.extra != 0 {
                return Err(ErrorKind::InvalidData.into());
            }
            Ok(started.elapsed())
        })
        .await?
    }

    /// Asks for all `size` bytes, and stops once every connection together has them. Giving each a
    /// share would time the slowest one instead of the link.
    pub(crate) async fn download(
        &mut self,
        size: u64,
        total: &AtomicU64,
        first_byte: &AtomicU64,
        started: Instant,
    ) -> io::Result<()> {
        get(
            &mut self.stream,
            &self.host,
            &format!("/__down?bytes={size}"),
        )
        .await?;
        let head = read_head(&mut self.stream).await?;
        require_ok(&head)?;
        first_byte.fetch_min(started.elapsed().as_micros() as u64, Ordering::Relaxed);
        total.fetch_add(head.extra, Ordering::Relaxed);
        let mut buf = vec![0u8; 64 * 1024];
        while total.load(Ordering::Relaxed) < size {
            let n = self.stream.read(&mut buf).await?;
            if n == 0 {
                return Err(ErrorKind::UnexpectedEof.into());
            }
            total.fetch_add(n as u64, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Counts what the other end has acknowledged, not what fits in the send buffer.
    pub(crate) async fn upload(&mut self, size: u64, total: &AtomicU64) -> io::Result<()> {
        let head = format!(
            "POST /__up HTTP/1.1\r\nHost: {}\r\nUser-Agent: SkyMux/{}\r\n\
             Content-Type: application/octet-stream\r\nContent-Length: {size}\r\n\r\n",
            self.host,
            env!("CARGO_PKG_VERSION")
        );
        self.stream.write_all(head.as_bytes()).await?;
        let queue = SendQueue::of(self.tcp())?;
        let chunk = [0u8; 16 * 1024];
        let mut written = 0u64;
        while written < size {
            let next = &chunk[..chunk.len().min((size - written) as usize)];
            // Dropping an unfinished `write` loses nothing: it reports bytes once it took them.
            if let Ok(n) = tokio::time::timeout(UPLOAD_CHECK, self.stream.write(next)).await {
                written += n? as u64;
            }
            let unsent = queue.unacked_bytes().unwrap_or(0);
            total.fetch_max(written.saturating_sub(unsent), Ordering::Relaxed);
        }
        self.stream.flush().await?;
        let mut head = Vec::new();
        loop {
            let reading = self.stream.read_buf(&mut head);
            if let Ok(n) = tokio::time::timeout(UPLOAD_CHECK, reading).await {
                if n? == 0 {
                    return Err(ErrorKind::UnexpectedEof.into());
                }
            }
            if let Some(head) = parse_head(&head) {
                require_ok(&head)?;
                total.fetch_max(size, Ordering::Relaxed);
                return Ok(());
            }
            let unsent = queue.unacked_bytes().unwrap_or(0);
            total.fetch_max(size.saturating_sub(unsent), Ordering::Relaxed);
        }
    }
}

pub(super) async fn transfer(targets: &Targets, plan: &Plan, spec: TransferSpec) -> Transfer {
    let mut result = Transfer {
        direction: spec.direction,
        connections: spec.connections,
        seconds: 0.0,
        bytes: 0,
        first_byte_ms: None,
        mbps: None,
        progress: Vec::new(),
        tcp: Vec::new(),
        errors: Vec::new(),
        packets: Vec::new(),
    };
    let opening = (0..spec.connections).map(|_| {
        let (targets, timeout) = (targets.clone(), plan.timeout);
        async move { Connection::open(&targets, targets.speed_port, timeout).await }
    });
    let mut open = Vec::new();
    for conn in in_order(opening).await {
        match conn {
            Ok(conn) => open.push(conn),
            Err(e) => result.errors.push(e.to_string()),
        }
    }
    if open.is_empty() {
        return result;
    }

    let total = Arc::new(AtomicU64::new(0));
    let first_byte = Arc::new(AtomicU64::new(u64::MAX));
    let size = spec.max_bytes;
    let started = Instant::now();
    let deadline = tokio::time::Instant::now() + plan.transfer_time;
    let running = in_order(open.into_iter().map(|mut conn| {
        let (total, first_byte) = (total.clone(), first_byte.clone());
        async move {
            let work = async {
                match spec.direction {
                    Direction::Down => conn.download(size, &total, &first_byte, started).await,
                    Direction::Up => conn.upload(size, &total).await,
                }
            };
            // Reaching the time limit is a normal end.
            let error = timeout_at(deadline, work).await.ok().and_then(Result::err);
            (error, tcp_counters(conn.tcp()))
        }
    }));
    tokio::pin!(running);
    let mut sample = tokio::time::interval_at(tokio::time::Instant::now() + SAMPLE, SAMPLE);
    let done = loop {
        tokio::select! {
            done = &mut running => break done,
            _ = sample.tick() => result.progress.push(total.load(Ordering::Relaxed)),
        }
    };
    let elapsed = started.elapsed();
    for (error, counters) in done {
        result.errors.extend(error.map(|e| e.to_string()));
        result.tcp.extend(counters);
    }
    let bytes = total.load(Ordering::Relaxed);
    let first = match spec.direction {
        Direction::Down => match first_byte.load(Ordering::Relaxed) {
            u64::MAX => None,
            micros => Some(Duration::from_micros(micros)),
        },
        Direction::Up => Some(Duration::ZERO),
    };
    result.bytes = bytes;
    result.seconds = round(elapsed.as_secs_f64(), 2);
    result.first_byte_ms = first
        .filter(|_| spec.direction == Direction::Down)
        .map(millis);
    result.mbps = first.filter(|_| bytes > 0).map(|first| {
        let active = (elapsed - first).as_secs_f64().max(0.001);
        round(bytes as f64 * 8.0 / 1e6 / active, 2)
    });
    result
}
