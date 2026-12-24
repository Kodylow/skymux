//! Loopback benchmark for the relay data path (Linux only: reads `/proc`).
//!
//! `cargo run --release -p skymux-relay --example relay_bench [-- <scenario substring>]`
//!
//! The relay runs in a child process so its CPU time and resident memory are measured
//! separately from the load generator and the fake origin, which live in this process.

use anyhow::{anyhow, bail, Context, Result};
use bytes::Bytes;
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use skymux_net::{
    build_client_tls_config, build_server_tls_config, generate_mtls_pki, parse_server_name,
    EgressPolicy,
};
use skymux_proto::session::is_counted;
use skymux_proto::{
    read_frame, write_frame, Frame, FrameType, Purpose, DEFAULT_STREAM_WINDOW, MAX_CHUNK_LEN,
    PROTO_MAGIC,
};
use skymux_relay::{run_relay, run_ws_relay, NoApp, RelayConfig};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::task::{ready, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

/// The allocator of the `skymux` command on Linux.
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

const TOKEN: &str = "9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e7b0d5a3f";
const MEASURE: Duration = Duration::from_secs(2);
const WARMUP: Duration = Duration::from_millis(400);
/// Response size left on every stream in the idle-memory scenario.
const IDLE_RESPONSE: usize = 40 * 1024;

type Reader = Box<dyn AsyncRead + Unpin + Send>;
type Writer = Box<dyn AsyncWrite + Unpin + Send>;

#[derive(Clone, Copy, PartialEq)]
enum Transport {
    Tls,
    Ws,
}

impl Transport {
    fn name(self) -> &'static str {
        match self {
            Self::Tls => "tls",
            Self::Ws => "ws",
        }
    }
}

struct Relay {
    child: Child,
    addr: SocketAddr,
    transport: Transport,
    pki: PathBuf,
}

impl Drop for Relay {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Relay {
    async fn spawn(transport: Transport, pki: &Path) -> Result<Self> {
        let probe = TcpListener::bind("127.0.0.1:0").await?;
        let addr = probe.local_addr()?;
        drop(probe);
        let child = Command::new(std::env::current_exe()?)
            .args(["serve", transport.name(), &addr.to_string()])
            .arg(pki)
            .stdin(Stdio::null())
            .spawn()?;
        let relay = Self {
            child,
            addr,
            transport,
            pki: pki.to_path_buf(),
        };
        for _ in 0..100 {
            if TcpStream::connect(addr).await.is_ok() {
                return Ok(relay);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        bail!("relay did not start on {addr}")
    }

    fn cpu(&self) -> Result<Duration> {
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", self.child.id()))?;
        let fields: Vec<&str> = stat
            .rsplit_once(')')
            .context("malformed /proc stat")?
            .1
            .split_whitespace()
            .collect();
        // utime and stime, in USER_HZ (100 per second on every Linux ABI) ticks.
        let ticks: u64 = fields[11].parse::<u64>()? + fields[12].parse::<u64>()?;
        Ok(Duration::from_millis(ticks * 10))
    }

    fn rss_kib(&self) -> Result<i64> {
        let status = std::fs::read_to_string(format!("/proc/{}/status", self.child.id()))?;
        status
            .lines()
            .find_map(|l| l.strip_prefix("VmRSS:"))
            .and_then(|v| v.split_whitespace().next())
            .context("no VmRSS")?
            .parse()
            .context("bad VmRSS")
    }

    async fn carrier(&self) -> Result<(Reader, Writer)> {
        let tcp = TcpStream::connect(self.addr).await?;
        tcp.set_nodelay(true)?;
        let (rd, mut wr): (Reader, Writer) = match self.transport {
            Transport::Tls => {
                let cfg = build_client_tls_config(
                    &self.pki.join("ca.crt"),
                    &self.pki.join("client.crt"),
                    &self.pki.join("client.key"),
                )?;
                let tls = TlsConnector::from(cfg)
                    .connect(parse_server_name("127.0.0.1")?, tcp)
                    .await?;
                let (rd, wr) = tokio::io::split(tls);
                (Box::new(rd), Box::new(wr))
            }
            Transport::Ws => {
                let mut req = format!("ws://{}/mux", self.addr).into_client_request()?;
                req.headers_mut()
                    .insert("Authorization", format!("Bearer {TOKEN}").parse()?);
                let (ws, _) = tokio_tungstenite::client_async(req, tcp).await?;
                let (tx, rx) = ws.split();
                (
                    Box::new(WsReader {
                        inner: rx,
                        pending: Vec::new(),
                        pos: 0,
                    }),
                    Box::new(WsWriter(tx)),
                )
            }
        };
        wr.write_all(PROTO_MAGIC).await?;
        wr.flush().await?;
        Ok((Box::new(BufReader::with_capacity(256 * 1024, rd)), wr))
    }
}

struct WsReader<S> {
    inner: S,
    pending: Vec<u8>,
    pos: usize,
}

impl<S: Stream<Item = Result<Message, WsError>> + Unpin> AsyncRead for WsReader<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        while self.pos == self.pending.len() {
            match ready!(self.inner.poll_next_unpin(cx)) {
                Some(Ok(Message::Binary(data))) => {
                    self.pending = data;
                    self.pos = 0;
                }
                Some(Ok(_)) => {}
                _ => return Poll::Ready(Ok(())),
            }
        }
        let n = out.remaining().min(self.pending.len() - self.pos);
        out.put_slice(&self.pending[self.pos..self.pos + n]);
        self.pos += n;
        Poll::Ready(Ok(()))
    }
}

struct WsWriter<S>(S);

impl<S: Sink<Message, Error = WsError> + Unpin> AsyncWrite for WsWriter<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        ready!(self.0.poll_ready_unpin(cx)).map_err(std::io::Error::other)?;
        self.0
            .start_send_unpin(Message::Binary(buf.to_vec()))
            .map_err(std::io::Error::other)?;
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        self.0.poll_flush_unpin(cx).map_err(std::io::Error::other)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        self.0.poll_close_unpin(cx).map_err(std::io::Error::other)
    }
}

/// Fake origin. The first byte from the client picks the behaviour:
/// `D` sends forever, `U` discards the upload, `I` sends one response then idles,
/// `Q` stays silent like a parked keep-alive connection.
async fn origin() -> Result<SocketAddr> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = vec![0u8; 256 * 1024];
                let mode = sock.read_u8().await?;
                match mode {
                    b'D' => loop {
                        sock.write_all(&buf).await?;
                    },
                    b'U' => while sock.read(&mut buf).await? > 0 {},
                    _ => {
                        if mode == b'I' {
                            sock.write_all(&buf[..IDLE_RESPONSE]).await?;
                        }
                        buf = vec![0; 16];
                        while sock.read(&mut buf).await? > 0 {}
                    }
                }
                Ok::<(), std::io::Error>(())
            });
        }
    });
    Ok(addr)
}

async fn open(wr: &mut Writer, sid: u32, origin: SocketAddr, mode: u8) -> Result<()> {
    write_frame(
        wr,
        &Frame::open(
            sid,
            &origin.ip().to_string(),
            origin.port(),
            Purpose::Ordinary,
        ),
    )
    .await?;
    write_frame(wr, &Frame::data(sid, 0, Bytes::copy_from_slice(&[mode]))).await?;
    wr.flush().await?;
    Ok(())
}

/// Frames between two acknowledgements.
const ACK_EVERY: u64 = 2;

/// Read `until`, returning (data bytes received in the measured window, pong latencies).
async fn drain(
    rd: &mut Reader,
    from: Instant,
    until: Instant,
    counted: watch::Sender<u64>,
) -> Result<(u64, Vec<Duration>)> {
    let mut bytes = 0;
    let mut pongs = Vec::new();
    while let Ok(frame) = tokio::time::timeout_at(until.into(), read_frame(rd)).await {
        let frame = frame?;
        if is_counted(frame.frame_type) {
            counted.send_modify(|n| *n += 1);
        }
        match frame.frame_type {
            FrameType::Data if Instant::now() >= from => bytes += frame.payload.len() as u64,
            FrameType::Pong => {
                let sent = u64::from_be_bytes(frame.payload[..8].try_into()?);
                pongs.push(Duration::from_nanos(monotonic_ns() - sent));
            }
            FrameType::Rst => bail!("relay reset stream {}", frame.stream_id),
            _ => {}
        }
    }
    Ok((bytes, pongs))
}

fn monotonic_ns() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

async fn download(
    relay: &Relay,
    origin: SocketAddr,
    carriers: usize,
    streams: u32,
    parked: bool,
) -> Result<String> {
    let mut parked_carrier = relay.carrier().await?;
    if parked {
        open(&mut parked_carrier.1, 1, origin, b'Q').await?;
        // Long enough that nobody could still call the parked connection "loading".
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
    let from = Instant::now() + WARMUP;
    let until = from + MEASURE;
    let mut tasks = Vec::new();
    for _ in 0..carriers {
        let (mut rd, mut wr) = relay.carrier().await?;
        for sid in 1..=streams {
            open(&mut wr, sid, origin, b'D').await?;
            // Enough for the whole run, so the relay is never waiting for this client.
            write_frame(&mut wr, &Frame::window_update(sid, u64::MAX)).await?;
        }
        wr.flush().await?;
        tasks.push(tokio::spawn(async move {
            let (counted, mut to_ack) = watch::channel(0);
            let pinger = tokio::spawn(async move {
                let (mut seq, mut acked) = (0, 0);
                let mut ping = tokio::time::interval(Duration::from_millis(60));
                loop {
                    let frame = tokio::select! {
                        _ = ping.tick() => {
                            seq += 1;
                            Frame::ping(monotonic_ns(), seq)
                        }
                        changed = to_ack.wait_for(|n| *n >= acked + ACK_EVERY) => {
                            acked = *changed?;
                            Frame::ack(0, acked)
                        }
                    };
                    write_frame(&mut wr, &frame).await?;
                    wr.flush().await?;
                }
                #[allow(unreachable_code)]
                Ok::<(), anyhow::Error>(())
            });
            let res = drain(&mut rd, from, until, counted).await;
            pinger.abort();
            res
        }));
    }
    tokio::time::sleep_until(from.into()).await;
    let cpu0 = relay.cpu()?;
    tokio::time::sleep_until(until.into()).await;
    let cpu = relay.cpu()? - cpu0;
    let mut bytes = 0;
    let mut pongs = Vec::new();
    for t in tasks {
        let (b, p) = t.await??;
        bytes += b;
        pongs.extend(p);
    }
    pongs.sort();
    let p50 = pongs.get(pongs.len() / 2).copied().unwrap_or_default();
    Ok(format!(
        "{}  ping p50 {:>6.2} ms",
        rate(bytes, cpu),
        p50.as_secs_f64() * 1e3
    ))
}

fn rate(bytes: u64, cpu: Duration) -> String {
    let gb = bytes as f64 / 1e9;
    format!(
        "{:>8.1} MB/s  relay CPU {:>5.0} ms/GB",
        bytes as f64 / 1e6 / MEASURE.as_secs_f64(),
        cpu.as_secs_f64() * 1e3 / gb.max(1e-9)
    )
}

async fn upload(relay: &Relay, origin: SocketAddr) -> Result<String> {
    let (mut rd, mut wr) = relay.carrier().await?;
    open(&mut wr, 1, origin, b'U').await?;
    let (limit_tx, mut limit) = watch::channel(u64::from(DEFAULT_STREAM_WINDOW));
    tokio::spawn(async move {
        while let Ok(frame) = read_frame(&mut rd).await {
            if frame.frame_type == FrameType::WindowUpdate {
                let _ = limit_tx.send(frame.offset);
            }
        }
    });
    let payload = Bytes::from(vec![0u8; MAX_CHUNK_LEN]);
    // The byte that chose the mode came first.
    let mut offset = 1;
    let from = Instant::now() + WARMUP;
    let until = from + MEASURE;
    let mut bytes = 0;
    let mut cpu0 = None;
    while Instant::now() < until {
        let end = offset + MAX_CHUNK_LEN as u64;
        limit.wait_for(|limit| *limit >= end).await?;
        write_frame(&mut wr, &Frame::data(1, offset, payload.clone())).await?;
        offset = end;
        wr.flush().await?;
        if Instant::now() >= from {
            if cpu0.is_none() {
                cpu0 = Some(relay.cpu()?);
            }
            bytes += MAX_CHUNK_LEN as u64;
        }
    }
    let cpu = relay.cpu()? - cpu0.ok_or_else(|| anyhow!("upload stalled"))?;
    Ok(rate(bytes, cpu))
}

/// Resident memory of parked carriers, then of streams that finished one response and idle.
async fn idle_memory(relay: &Relay, origin: SocketAddr) -> Result<String> {
    const CARRIERS: usize = 100;
    const STREAMS: u32 = 20;
    let base = relay.rss_kib()?;
    let mut carriers = Vec::new();
    for _ in 0..CARRIERS {
        carriers.push(relay.carrier().await?);
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let idle = relay.rss_kib()?;
    for (rd, wr) in &mut carriers {
        for sid in 1..=STREAMS {
            open(wr, sid, origin, b'I').await?;
        }
        let mut left = IDLE_RESPONSE * STREAMS as usize;
        let mut counted = 0;
        while left > 0 {
            let f = tokio::time::timeout(Duration::from_secs(10), read_frame(rd)).await??;
            counted += u64::from(is_counted(f.frame_type));
            if f.frame_type == FrameType::Data {
                left -= f.payload.len();
                write_frame(wr, &Frame::ack(0, counted)).await?;
                wr.flush().await?;
            }
        }
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let used = relay.rss_kib()?;
    Ok(format!(
        "{CARRIERS} carriers: {:>7} KiB; +{} idle streams: {:>7} KiB ({:.1} KiB/stream)",
        idle - base,
        CARRIERS * STREAMS as usize,
        used - idle,
        (used - idle) as f64 / (CARRIERS as f64 * STREAMS as f64)
    ))
}

/// Resident memory held for one client that opens bulk downloads and then stops reading.
async fn stalled_memory(relay: &Relay, origin: SocketAddr) -> Result<String> {
    let base = relay.rss_kib()?;
    let (_rd, mut wr) = relay.carrier().await?;
    for sid in 1..=16 {
        open(&mut wr, sid, origin, b'D').await?;
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    Ok(format!("{:>7} KiB", relay.rss_kib()? - base))
}

async fn serve(transport: &str, addr: &str, pki: &Path) -> Result<()> {
    let config = RelayConfig {
        listen_addr: addr.to_string(),
        egress_policy: EgressPolicy {
            allow_loopback: true,
            allow_private: false,
            allowed_ports: None,
        },
        // Loopback runs far past the default per-carrier flood limit.
        max_frames_per_sec: 0,
        ..RelayConfig::default()
    };
    if transport == "ws" {
        run_ws_relay(config, TOKEN.to_string(), Arc::new(NoApp)).await
    } else {
        let tls = build_server_tls_config(
            &pki.join("ca.crt"),
            &pki.join("relay.crt"),
            &pki.join("relay.key"),
        )?;
        run_relay(config, tls).await
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [cmd, transport, addr, pki] = args.as_slice() {
        if cmd == "serve" {
            return serve(transport, addr, Path::new(pki)).await;
        }
    }
    let filter = args.first().map(String::as_str).unwrap_or("");
    let pki = std::env::temp_dir().join(format!("skymux-relay-bench-{}", std::process::id()));
    generate_mtls_pki(&pki, &["127.0.0.1".to_string()])?;
    let res = run_all(filter, &pki).await;
    let _ = std::fs::remove_dir_all(&pki);
    res
}

async fn run_all(filter: &str, pki: &Path) -> Result<()> {
    let origin = origin().await?;
    for transport in [Transport::Tls, Transport::Ws] {
        for scenario in [
            "download-1x1",
            "download-8x4",
            "download-1x1-parked-peer",
            "upload-1x1",
            "memory-idle",
            "memory-stalled-client",
        ] {
            let label = format!("{}/{scenario}", transport.name());
            if !label.contains(filter) {
                continue;
            }
            // A fresh relay per scenario keeps memory readings independent.
            let relay = Relay::spawn(transport, pki).await?;
            let line = match scenario {
                "download-1x1" => download(&relay, origin, 1, 1, false).await?,
                "download-8x4" => download(&relay, origin, 8, 4, false).await?,
                "download-1x1-parked-peer" => download(&relay, origin, 1, 1, true).await?,
                "upload-1x1" => upload(&relay, origin).await?,
                "memory-idle" => idle_memory(&relay, origin).await?,
                _ => stalled_memory(&relay, origin).await?,
            };
            println!("{label:<30} {line}");
        }
    }
    Ok(())
}
