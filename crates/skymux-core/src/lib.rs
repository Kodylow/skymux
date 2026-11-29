use std::net::{IpAddr, Ipv6Addr, SocketAddr};

pub mod spki;

use anyhow::{anyhow, Result};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use rustls::pki_types::ServerName;
use rustls::ClientConfig;
use serde::{Deserialize, Serialize};
use skymux_proto::{read_frame, tune_tcp_stream, write_frame, Frame, FrameType, MAX_CHUNK_LEN};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, Mutex, RwLock};
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};
use zeroize::Zeroize;

/// Configuration for the carrier pool and scheduler.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PoolConfig {
    pub relay_addr: String,
    pub server_name: String,
    pub num_carriers: usize,
    pub optimistic_open: bool,
    pub priority_scheduling: bool,
    pub blackhole_watchdog: bool,
    pub mss: Option<u32>,
    #[serde(default)]
    pub auth_token: Option<String>,
    /// Explicitly allow sending a bearer auth token over plaintext `ws://` (local testing only).
    #[serde(default)]
    pub allow_insecure_ws: bool,
    #[serde(default)]
    pub relay_spki_pin_sha256: Option<String>,
}

impl Drop for PoolConfig {
    fn drop(&mut self) {
        if let Some(ref mut token) = self.auth_token {
            token.zeroize();
        }
    }
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            relay_addr: "127.0.0.1:8444".to_string(),
            server_name: "localhost".to_string(),
            num_carriers: 12,
            // Round 0 baseline defaults:
            optimistic_open: false,
            priority_scheduling: false,
            blackhole_watchdog: false,
            mss: Some(1280),
            auth_token: None,
            allow_insecure_ws: false,
            relay_spki_pin_sha256: None,
        }
    }
}

fn is_plaintext_ws_url(url: &str) -> bool {
    url.get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case("ws://"))
}

fn is_ws_url(url: &str) -> bool {
    is_plaintext_ws_url(url)
        || url
            .get(..6)
            .is_some_and(|p| p.eq_ignore_ascii_case("wss://"))
}

/// Refuse transmitting bearer tokens over unencrypted `ws://` unless explicitly enabled for local testing.
pub fn validate_ws_transport_security(config: &PoolConfig) -> Result<()> {
    if is_plaintext_ws_url(&config.relay_addr)
        && config.auth_token.as_deref().is_some_and(|t| !t.is_empty())
        && !config.allow_insecure_ws
    {
        return Err(anyhow!(
            "refusing to send bearer auth token over plaintext ws:// (use wss:// or explicitly enable allow_insecure_ws for local testing)"
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CarrierSnapshot {
    pub id: usize,
    pub alive: bool,
    pub healthy: bool,
    pub active_streams: usize,
    pub inflight_opens: u32,
    pub ewma_rtt_ms: f64,
    pub decayed_load_bytes: f64,
    pub queued_hi: usize,
    pub queued_lo: usize,
    pub congestion_control: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PoolMetrics {
    pub relay_addr: String,
    pub target_carriers: usize,
    pub live_carriers: usize,
    pub healthy_carriers: usize,
    pub total_streams_opened: u64,
    pub blackhole_evictions: u64,
    pub hedged_failovers: u64,
    pub edge_requests: u64,
    pub edge_cache_hits: u64,
    pub zstd_raw_bytes: u64,
    pub zstd_wire_bytes: u64,
    pub bytes_tx: u64,
    pub bytes_rx: u64,
    pub avg_rtt_ms: f64,
    pub optimistic_open: bool,
    pub priority_scheduling: bool,
    pub blackhole_watchdog: bool,
    pub carriers: Vec<CarrierSnapshot>,
}

#[derive(Debug)]
pub enum StreamEvent {
    Data(Bytes),
    EdgeResp(Bytes),
    EdgeRespZstd(Bytes),
    Fin,
    Rst,
}

struct StreamEntry {
    rx_tx: mpsc::Sender<StreamEvent>,
    open_ok: Option<oneshot::Sender<bool>>,
    got_first_byte: bool,
}

struct LoadState {
    bytes: f64,
    ts: Instant,
    ewma_rtt_ms: f64,
    last_rx: Instant,
    pending_ping_sent: Option<Instant>,
    congestion_control: String,
}

pub struct Carrier {
    pub id: usize,
    alive: AtomicBool,
    healthy: AtomicBool,
    next_sid: AtomicU32,
    inflight_opens: AtomicU32,
    hi_tx: mpsc::Sender<Frame>,
    lo_tx: mpsc::Sender<Frame>,
    priority_scheduling: bool,
    streams: Mutex<HashMap<u32, StreamEntry>>,
    load: Mutex<LoadState>,
    bytes_tx: Arc<AtomicU64>,
    bytes_rx: Arc<AtomicU64>,
    cancel_tx: Mutex<Option<oneshot::Sender<()>>>,
}

impl Carrier {
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    pub fn is_healthy(&self) -> bool {
        self.alive.load(Ordering::Relaxed) && self.healthy.load(Ordering::Relaxed)
    }

    async fn record_load(&self, n: usize) {
        let mut st = self.load.lock().await;
        let now = Instant::now();
        let dt = now.duration_since(st.ts).as_secs_f64();
        if dt > 0.0 {
            st.bytes *= 0.35_f64.powf(dt);
            st.ts = now;
        }
        st.bytes += n as f64;
    }

    async fn current_load(&self) -> (f64, f64) {
        let st = self.load.lock().await;
        let dt = Instant::now().duration_since(st.ts).as_secs_f64();
        (st.bytes * 0.35_f64.powf(dt), st.ewma_rtt_ms)
    }

    pub async fn send_frame(&self, frame: Frame, high_priority: bool) -> Result<()> {
        if !self.is_alive() {
            return Err(anyhow!("carrier {} is closed", self.id));
        }
        let n = frame.payload.len() + skymux_proto::HEADER_LEN;
        self.record_load(n).await;
        self.bytes_tx.fetch_add(n as u64, Ordering::Relaxed);
        let tx = if self.priority_scheduling && high_priority {
            &self.hi_tx
        } else {
            &self.lo_tx
        };
        tx.send(frame)
            .await
            .map_err(|_| anyhow!("carrier {} write queue closed", self.id))
    }

    pub async fn mark_dead(&self) {
        self.alive.store(false, Ordering::Relaxed);
        self.healthy.store(false, Ordering::Relaxed);
        if let Some(tx) = self.cancel_tx.lock().await.take() {
            let _ = tx.send(());
        }
        let mut streams = self.streams.lock().await;
        for (_, mut entry) in streams.drain() {
            if let Some(ok_tx) = entry.open_ok.take() {
                let _ = ok_tx.send(false);
            }
            let _ = entry.rx_tx.try_send(StreamEvent::Rst);
        }
    }

    pub async fn snapshot(&self) -> CarrierSnapshot {
        let (ld, rtt) = self.current_load().await;
        let active_streams = self.streams.lock().await.len();
        let cc = self.load.lock().await.congestion_control.clone();
        CarrierSnapshot {
            id: self.id,
            alive: self.is_alive(),
            healthy: self.is_healthy(),
            active_streams,
            inflight_opens: self.inflight_opens.load(Ordering::Relaxed),
            ewma_rtt_ms: (rtt * 10.0).round() / 10.0,
            decayed_load_bytes: ld.round(),
            queued_hi: self
                .hi_tx
                .max_capacity()
                .saturating_sub(self.hi_tx.capacity()),
            queued_lo: self
                .lo_tx
                .max_capacity()
                .saturating_sub(self.lo_tx.capacity()),
            congestion_control: cc,
        }
    }
}

pub struct MuxStream {
    carrier: Arc<Carrier>,
    stream_id: u32,
    rx: mpsc::Receiver<StreamEvent>,
    bytes_sent: usize,
    used_lo: bool,
    closed: bool,
}

impl MuxStream {
    pub fn stream_id(&self) -> u32 {
        self.stream_id
    }

    pub fn carrier_id(&self) -> usize {
        self.carrier.id
    }

    pub async fn recv(&mut self) -> Option<StreamEvent> {
        self.rx.recv().await
    }

    /// Send data; the first 8 KiB of a stream are treated as high-priority
    /// (TLS ClientHello + HTTP request headers) when priority_scheduling is enabled.
    /// Once a stream transitions to lo_tx, all subsequent frames (including FIN)
    /// stay on lo_tx to preserve strict per-stream FIFO ordering.
    pub async fn send_data(&mut self, data: &[u8]) -> Result<()> {
        for chunk in data.chunks(MAX_CHUNK_LEN) {
            let high_prio = !self.used_lo && self.bytes_sent < 8192;
            if !high_prio {
                self.used_lo = true;
            }
            self.bytes_sent += chunk.len();
            self.carrier
                .send_frame(
                    Frame::new(
                        FrameType::Data,
                        self.stream_id,
                        Bytes::copy_from_slice(chunk),
                    ),
                    high_prio,
                )
                .await?;
        }
        Ok(())
    }

    pub async fn send_fin(&mut self) {
        if !self.closed {
            self.closed = true;
            let _ = self
                .carrier
                .send_frame(
                    Frame::new(FrameType::Fin, self.stream_id, Bytes::new()),
                    !self.used_lo,
                )
                .await;
        }
    }

    pub async fn send_rst(&mut self) {
        if !self.closed {
            self.closed = true;
            self.carrier.streams.lock().await.remove(&self.stream_id);
            let _ = self
                .carrier
                .send_frame(
                    Frame::new(FrameType::Rst, self.stream_id, Bytes::new()),
                    true,
                )
                .await;
        }
    }
}

impl Drop for MuxStream {
    fn drop(&mut self) {
        if !self.closed {
            let carrier = self.carrier.clone();
            let sid = self.stream_id;
            tokio::spawn(async move {
                carrier.streams.lock().await.remove(&sid);
                let _ = carrier
                    .send_frame(Frame::new(FrameType::Rst, sid, Bytes::new()), true)
                    .await;
            });
        }
    }
}

fn starts_with_url_scheme(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    [
        "http://",
        "https://",
        "ws://",
        "wss://",
        "socks5://",
        "socks5h://",
        "tcp://",
        "tls://",
    ]
    .iter()
    .any(|scheme| lower.starts_with(scheme))
}

/// Scrub hostnames, IP addresses, socket endpoints, and URLs from free-form diagnostic
/// strings (`DiagnosticEvent::detail`, `AbProbeModeStats::last_error`, etc.) so operational
/// errors do not leak internal host or relay endpoint identifiers.
pub fn scrub_endpoint_identifiers(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut token_start: Option<usize> = None;

    for (idx, ch) in input.char_indices() {
        let in_url = token_start.is_some_and(|start| starts_with_url_scheme(&input[start..idx]));
        let is_delim = ch.is_whitespace()
            || matches!(
                ch,
                '(' | ')' | '\'' | '"' | ',' | ';' | '<' | '>' | '{' | '}'
            )
            || (ch == '=' && !in_url);
        if is_delim {
            if let Some(start) = token_start.take() {
                out.push_str(&scrub_token(&input[start..idx]));
            }
            out.push(ch);
        } else if token_start.is_none() {
            token_start = Some(idx);
        }
    }
    if let Some(start) = token_start {
        out.push_str(&scrub_token(&input[start..]));
    }
    out
}

fn scrub_token(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }

    // Peel trailing sentence punctuation without disturbing bare IPv6 addresses like "::1".
    let mut end = raw.len();
    while end > 0 {
        let slice = &raw[..end];
        let last = slice.as_bytes()[end - 1];
        if matches!(last, b'.' | b'!' | b'?')
            || (last == b':' && !slice.ends_with("::") && slice.parse::<IpAddr>().is_err())
        {
            end -= 1;
        } else {
            break;
        }
    }
    let core = &raw[..end];
    let suffix = &raw[end..];
    if core.is_empty() {
        return raw.to_string();
    }

    let lower = core.to_ascii_lowercase();
    for scheme in [
        "http://",
        "https://",
        "ws://",
        "wss://",
        "socks5://",
        "socks5h://",
        "tcp://",
        "tls://",
    ] {
        if lower.starts_with(scheme) {
            return format!("<redacted-url>{suffix}");
        }
    }

    if is_bracketed_ipv6(core) || core.parse::<SocketAddr>().is_ok() {
        return format!("<redacted-endpoint>{suffix}");
    }

    if core.parse::<IpAddr>().is_ok() {
        return format!("<redacted-ip>{suffix}");
    }

    if let Some((host, port_str)) = core.rsplit_once(':') {
        if !host.is_empty()
            && port_str.parse::<u16>().is_ok()
            && (host.eq_ignore_ascii_case("localhost")
                || host.parse::<IpAddr>().is_ok()
                || is_hostname(host))
        {
            return format!("<redacted-endpoint>{suffix}");
        }
    }

    if core.eq_ignore_ascii_case("localhost") || is_hostname(core) {
        return format!("<redacted-host>{suffix}");
    }

    raw.to_string()
}

fn is_bracketed_ipv6(s: &str) -> bool {
    let Some(rest) = s.strip_prefix('[') else {
        return false;
    };
    let Some((inside, after)) = rest.split_once(']') else {
        return false;
    };
    let addr_part = inside.split('%').next().unwrap_or(inside);
    if addr_part.parse::<Ipv6Addr>().is_err() {
        return false;
    }
    if after.is_empty() {
        return true;
    }
    after
        .strip_prefix(':')
        .is_some_and(|p| p.parse::<u16>().is_ok())
}

fn is_hostname(s: &str) -> bool {
    if !s.contains('.') || s.len() > 253 {
        return false;
    }
    let labels: Vec<&str> = s.split('.').collect();
    if labels.len() < 2 {
        return false;
    }
    let Some(tld) = labels.last() else {
        return false;
    };
    if tld.len() < 2 || !tld.bytes().all(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    labels.iter().all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

fn scrub_probe_mode_stats(mut stats: AbProbeModeStats) -> AbProbeModeStats {
    stats.last_error = stats.last_error.map(|err| scrub_endpoint_identifiers(&err));
    stats
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticEvent {
    pub ts_unix_ms: u64,
    pub kind: String,
    pub carrier_id: Option<usize>,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AbProbeModeStats {
    pub ok: usize,
    pub total: usize,
    pub samples_ms: Vec<f64>,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub bytes: usize,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AbProbeRun {
    pub ts_unix_ms: u64,
    pub target_url: String,
    pub rounds: usize,
    pub baseline_direct: AbProbeModeStats,
    pub skymux_socks_e2e: AbProbeModeStats,
    pub skymux_edge_1rtt: Option<AbProbeModeStats>,
    pub socks_vs_direct_speedup: Option<f64>,
    pub edge_vs_direct_speedup: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticBundle {
    pub schema: String,
    pub version: String,
    pub os: String,
    pub arch: String,
    pub started_at_unix_ms: u64,
    pub uptime_secs: u64,
    pub metrics: PoolMetrics,
    pub ab_probes: Vec<AbProbeRun>,
    pub events: Vec<DiagnosticEvent>,
}

pub struct CarrierPool {
    config: PoolConfig,
    tls_config: Option<Arc<ClientConfig>>,
    server_name: ServerName<'static>,
    carriers: Arc<RwLock<HashMap<usize, Arc<Carrier>>>>,
    rr: AtomicU64,
    total_streams_opened: AtomicU64,
    blackhole_evictions: Arc<AtomicU64>,
    hedged_failovers: Arc<AtomicU64>,
    edge_requests: AtomicU64,
    edge_cache_hits: AtomicU64,
    zstd_raw_bytes: AtomicU64,
    zstd_wire_bytes: AtomicU64,
    bytes_tx: Arc<AtomicU64>,
    bytes_rx: Arc<AtomicU64>,
    started_at: Instant,
    started_at_unix_ms: u64,
    events: Mutex<VecDeque<DiagnosticEvent>>,
    ab_probes: Mutex<VecDeque<AbProbeRun>>,
}

impl CarrierPool {
    pub fn start(config: PoolConfig, tls_config: Arc<ClientConfig>) -> Result<Arc<Self>> {
        Self::start_inner(config, Some(tls_config))
    }

    /// Start a carrier pool targeting a WebSocket (`ws://` or `wss://`) relay such as a Replit Reserved VM.
    pub fn start_ws(config: PoolConfig) -> Result<Arc<Self>> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let is_wss = config.relay_addr.to_ascii_lowercase().starts_with("wss://");
        let tls_cfg = match config.relay_spki_pin_sha256.as_deref() {
            Some(pin) => {
                if !is_wss {
                    return Err(anyhow!("relay_spki_pin_sha256 requires a wss:// relay URL"));
                }
                Some(spki::build_wss_pinned_tls_config(pin)?)
            }
            None if is_wss => {
                let mut roots = rustls::RootCertStore::empty();
                roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
                let provider = Arc::new(rustls::crypto::ring::default_provider());
                let cfg = ClientConfig::builder_with_provider(provider)
                    .with_safe_default_protocol_versions()
                    .map_err(|e| anyhow!("rustls protocol versions error: {e}"))?
                    .with_root_certificates(roots)
                    .with_no_client_auth();
                Some(Arc::new(cfg))
            }
            None => None,
        };
        Self::start_inner(config, tls_cfg)
    }

    fn start_inner(config: PoolConfig, tls_config: Option<Arc<ClientConfig>>) -> Result<Arc<Self>> {
        validate_ws_transport_security(&config)?;
        let server_name = skymux_proto::parse_server_name(&config.server_name)
            .unwrap_or_else(|_| ServerName::try_from("localhost").unwrap());
        let started_at_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let pool = Arc::new(Self {
            config,
            tls_config,
            server_name,
            carriers: Arc::new(RwLock::new(HashMap::new())),
            rr: AtomicU64::new(0),
            total_streams_opened: AtomicU64::new(0),
            blackhole_evictions: Arc::new(AtomicU64::new(0)),
            hedged_failovers: Arc::new(AtomicU64::new(0)),
            edge_requests: AtomicU64::new(0),
            edge_cache_hits: AtomicU64::new(0),
            zstd_raw_bytes: AtomicU64::new(0),
            zstd_wire_bytes: AtomicU64::new(0),
            bytes_tx: Arc::new(AtomicU64::new(0)),
            bytes_rx: Arc::new(AtomicU64::new(0)),
            started_at: Instant::now(),
            started_at_unix_ms,
            events: Mutex::new(VecDeque::with_capacity(256)),
            ab_probes: Mutex::new(VecDeque::with_capacity(32)),
        });

        for idx in 1..=pool.config.num_carriers {
            let p = pool.clone();
            tokio::spawn(async move {
                p.maintain_carrier(idx).await;
            });
        }

        let p_ka = pool.clone();
        tokio::spawn(async move {
            p_ka.keepalive_and_watchdog_loop().await;
        });

        Ok(pool)
    }

    pub fn config(&self) -> &PoolConfig {
        &self.config
    }

    pub async fn record_event(
        &self,
        kind: impl Into<String>,
        carrier_id: Option<usize>,
        detail: impl Into<String>,
    ) {
        let ts_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let mut evs = self.events.lock().await;
        if evs.len() >= 256 {
            evs.pop_front();
        }
        evs.push_back(DiagnosticEvent {
            ts_unix_ms,
            kind: kind.into(),
            carrier_id,
            detail: scrub_endpoint_identifiers(&detail.into()),
        });
    }

    pub async fn record_ab_probe(&self, mut run: AbProbeRun) {
        run.baseline_direct = scrub_probe_mode_stats(run.baseline_direct);
        run.skymux_socks_e2e = scrub_probe_mode_stats(run.skymux_socks_e2e);
        run.skymux_edge_1rtt = run.skymux_edge_1rtt.map(scrub_probe_mode_stats);
        let mut probes = self.ab_probes.lock().await;
        if probes.len() >= 32 {
            probes.pop_front();
        }
        probes.push_back(run);
    }

    pub async fn diagnostic_bundle(&self) -> DiagnosticBundle {
        let mut metrics = self.metrics().await;
        metrics.relay_addr = scrub_endpoint_identifiers(&metrics.relay_addr);
        let events = self
            .events
            .lock()
            .await
            .iter()
            .cloned()
            .map(|mut ev| {
                ev.detail = scrub_endpoint_identifiers(&ev.detail);
                ev
            })
            .collect();
        let ab_probes = self
            .ab_probes
            .lock()
            .await
            .iter()
            .cloned()
            .map(|mut run| {
                run.baseline_direct = scrub_probe_mode_stats(run.baseline_direct);
                run.skymux_socks_e2e = scrub_probe_mode_stats(run.skymux_socks_e2e);
                run.skymux_edge_1rtt = run.skymux_edge_1rtt.map(scrub_probe_mode_stats);
                run
            })
            .collect();
        DiagnosticBundle {
            schema: "skymux-diagnostics-v1".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            started_at_unix_ms: self.started_at_unix_ms,
            uptime_secs: self.started_at.elapsed().as_secs(),
            metrics,
            ab_probes,
            events,
        }
    }

    pub async fn metrics(&self) -> PoolMetrics {
        let list: Vec<Arc<Carrier>> = self.carriers.read().await.values().cloned().collect();
        let mut snaps = Vec::with_capacity(list.len());
        let mut rtt_sum = 0.0;
        let mut live = 0usize;
        let mut healthy = 0usize;
        for c in list {
            let s = c.snapshot().await;
            if s.alive {
                live += 1;
                rtt_sum += s.ewma_rtt_ms;
            }
            if s.healthy {
                healthy += 1;
            }
            snaps.push(s);
        }
        snaps.sort_by_key(|s| s.id);
        PoolMetrics {
            relay_addr: self.config.relay_addr.clone(),
            target_carriers: self.config.num_carriers,
            live_carriers: live,
            healthy_carriers: healthy,
            total_streams_opened: self.total_streams_opened.load(Ordering::Relaxed),
            blackhole_evictions: self.blackhole_evictions.load(Ordering::Relaxed),
            hedged_failovers: self.hedged_failovers.load(Ordering::Relaxed),
            edge_requests: self.edge_requests.load(Ordering::Relaxed),
            edge_cache_hits: self.edge_cache_hits.load(Ordering::Relaxed),
            zstd_raw_bytes: self.zstd_raw_bytes.load(Ordering::Relaxed),
            zstd_wire_bytes: self.zstd_wire_bytes.load(Ordering::Relaxed),
            bytes_tx: self.bytes_tx.load(Ordering::Relaxed),
            bytes_rx: self.bytes_rx.load(Ordering::Relaxed),
            avg_rtt_ms: if live > 0 {
                (rtt_sum / live as f64 * 10.0).round() / 10.0
            } else {
                0.0
            },
            optimistic_open: self.config.optimistic_open,
            priority_scheduling: self.config.priority_scheduling,
            blackhole_watchdog: self.config.blackhole_watchdog,
            carriers: snaps,
        }
    }

    async fn pick_carrier(&self, exclude_id: Option<usize>) -> Option<Arc<Carrier>> {
        let all: Vec<Arc<Carrier>> = self
            .carriers
            .read()
            .await
            .values()
            .filter(|c| c.is_healthy() && Some(c.id) != exclude_id)
            .cloned()
            .collect();
        if all.is_empty() {
            return None;
        }
        let rr = self.rr.fetch_add(1, Ordering::Relaxed) as usize;
        let mut scored = Vec::with_capacity(all.len());
        for c in all {
            let (ld, rtt) = c.current_load().await;
            let inflight = c.inflight_opens.load(Ordering::Relaxed);
            let q_lo = c.lo_tx.max_capacity().saturating_sub(c.lo_tx.capacity());
            let q_hi = c.hi_tx.max_capacity().saturating_sub(c.hi_tx.capacity());
            // Separate idle carriers (bucket 0) from active bulk carriers (bucket 2)
            let busy_bucket: u8 = if ld < 4096.0 && q_lo == 0 {
                0
            } else if ld < 65536.0 {
                1
            } else {
                2
            };
            let key = (
                busy_bucket,
                q_hi,
                inflight,
                (ld / 4096.0) as u64,
                q_lo,
                (rtt / 50.0) as u64,
                (c.id + rr) % 97,
            );
            scored.push((key, c));
        }
        scored.sort_by_key(|(k, _)| *k);
        scored.into_iter().next().map(|(_, c)| c)
    }

    pub async fn open_stream(&self, host: &str, port: u16) -> Result<MuxStream> {
        let deadline = Instant::now() + Duration::from_secs(8);
        let carrier = loop {
            if let Some(c) = self.pick_carrier(None).await {
                break c;
            }
            if Instant::now() >= deadline {
                return Err(anyhow!("no healthy carriers available"));
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        };

        let sid = carrier.next_sid.fetch_add(1, Ordering::Relaxed);
        let (rx_tx, rx) = mpsc::channel(64);
        let (ok_tx, ok_rx) = oneshot::channel();

        {
            let mut streams = carrier.streams.lock().await;
            streams.insert(
                sid,
                StreamEntry {
                    rx_tx,
                    open_ok: Some(ok_tx),
                    got_first_byte: false,
                },
            );
        }
        carrier.inflight_opens.fetch_add(1, Ordering::Relaxed);
        self.total_streams_opened.fetch_add(1, Ordering::Relaxed);

        if let Err(e) = carrier.send_frame(Frame::open(sid, host, port), true).await {
            carrier.streams.lock().await.remove(&sid);
            carrier.inflight_opens.fetch_sub(1, Ordering::Relaxed);
            return Err(e);
        }

        if !self.config.optimistic_open {
            match tokio::time::timeout(Duration::from_secs(10), ok_rx).await {
                Ok(Ok(true)) => {}
                _ => {
                    carrier.streams.lock().await.remove(&sid);
                    return Err(anyhow!(
                        "relay rejected or timed out OPEN for {host}:{port}"
                    ));
                }
            }
        }

        Ok(MuxStream {
            carrier,
            stream_id: sid,
            rx,
            bytes_sent: 0,
            used_lo: false,
            closed: false,
        })
    }

    pub fn record_hedged_failover(&self) {
        self.hedged_failovers.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_edge_compression(&self, raw_bytes: u64, wire_bytes: u64) {
        self.zstd_raw_bytes.fetch_add(raw_bytes, Ordering::Relaxed);
        self.zstd_wire_bytes
            .fetch_add(wire_bytes, Ordering::Relaxed);
    }

    pub fn record_edge_cache_hit(&self) {
        self.edge_cache_hits.fetch_add(1, Ordering::Relaxed);
    }

    /// Send a 1-RTT Ground-Side Edge HTTP/HTTPS request on a carrier and return (carrier_id, rx).
    pub async fn send_edge_request(
        &self,
        payload: Bytes,
        exclude_carrier: Option<usize>,
    ) -> Result<(usize, mpsc::Receiver<StreamEvent>)> {
        let carrier = self
            .pick_carrier(exclude_carrier)
            .await
            .ok_or_else(|| anyhow!("no healthy carrier available for edge request"))?;
        let sid = carrier.next_sid.fetch_add(1, Ordering::Relaxed);
        let (rx_tx, rx) = mpsc::channel(4);
        {
            let mut streams = carrier.streams.lock().await;
            streams.insert(
                sid,
                StreamEntry {
                    rx_tx,
                    open_ok: None,
                    got_first_byte: false,
                },
            );
        }
        carrier.inflight_opens.fetch_add(1, Ordering::Relaxed);
        if exclude_carrier.is_none() {
            self.edge_requests.fetch_add(1, Ordering::Relaxed);
        }
        if let Err(e) = carrier
            .send_frame(Frame::new(FrameType::EdgeReq, sid, payload), true)
            .await
        {
            carrier.streams.lock().await.remove(&sid);
            carrier.inflight_opens.fetch_sub(1, Ordering::Relaxed);
            return Err(e);
        }
        Ok((carrier.id, rx))
    }

    pub async fn open_stream_excluding(
        &self,
        host: &str,
        port: u16,
        exclude_carrier: usize,
    ) -> Result<MuxStream> {
        let carrier = self
            .pick_carrier(Some(exclude_carrier))
            .await
            .ok_or_else(|| anyhow!("no alternate healthy carrier available"))?;

        let sid = carrier.next_sid.fetch_add(1, Ordering::Relaxed);
        let (rx_tx, rx) = mpsc::channel(64);
        let (ok_tx, _ok_rx) = oneshot::channel();
        {
            let mut streams = carrier.streams.lock().await;
            streams.insert(
                sid,
                StreamEntry {
                    rx_tx,
                    open_ok: Some(ok_tx),
                    got_first_byte: false,
                },
            );
        }
        carrier.inflight_opens.fetch_add(1, Ordering::Relaxed);
        self.total_streams_opened.fetch_add(1, Ordering::Relaxed);
        if let Err(e) = carrier.send_frame(Frame::open(sid, host, port), true).await {
            carrier.streams.lock().await.remove(&sid);
            carrier.inflight_opens.fetch_sub(1, Ordering::Relaxed);
            return Err(e);
        }
        Ok(MuxStream {
            carrier,
            stream_id: sid,
            rx,
            bytes_sent: 0,
            used_lo: false,
            closed: false,
        })
    }

    pub async fn avg_rtt_ms(&self) -> f64 {
        let list: Vec<Arc<Carrier>> = self.carriers.read().await.values().cloned().collect();
        let mut sum = 0.0;
        let mut n = 0;
        for c in list {
            if c.is_healthy() {
                let (_, rtt) = c.current_load().await;
                sum += rtt;
                n += 1;
            }
        }
        if n > 0 {
            sum / n as f64
        } else {
            600.0
        }
    }

    async fn keepalive_and_watchdog_loop(&self) {
        let mut seq: u64 = 0;
        let interval = if self.config.blackhole_watchdog {
            Duration::from_millis(750)
        } else {
            Duration::from_secs(12)
        };
        loop {
            tokio::time::sleep(interval).await;
            seq += 1;
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            let list: Vec<Arc<Carrier>> = self.carriers.read().await.values().cloned().collect();
            for c in list {
                if !c.is_alive() {
                    continue;
                }
                if self.config.blackhole_watchdog {
                    let should_evict = {
                        let mut st = c.load.lock().await;
                        if let Some(sent_at) = st.pending_ping_sent {
                            let stall_limit =
                                Duration::from_millis((st.ewma_rtt_ms * 2.3).max(1600.0) as u64);
                            let now = Instant::now();
                            now.duration_since(sent_at) > stall_limit
                                && now.duration_since(st.last_rx) > stall_limit
                        } else {
                            st.pending_ping_sent = Some(Instant::now());
                            false
                        }
                    };
                    if should_evict {
                        warn!(
                            carrier = c.id,
                            "blackhole watchdog evicting stalled carrier"
                        );
                        self.blackhole_evictions.fetch_add(1, Ordering::Relaxed);
                        self.record_event(
                            "blackhole_evict",
                            Some(c.id),
                            "watchdog evicted stalled carrier",
                        )
                        .await;
                        c.mark_dead().await;
                        self.carriers.write().await.remove(&c.id);
                        continue;
                    }
                }
                let _ = c.send_frame(Frame::ping(seq, now_ms), true).await;
            }
        }
    }

    async fn maintain_carrier(&self, idx: usize) {
        let connector = self
            .tls_config
            .as_ref()
            .map(|c| TlsConnector::from(c.clone()));
        let mut backoff = Duration::from_millis(300);

        loop {
            let res = self.run_single_carrier(idx, connector.as_ref()).await;
            if let Err(ref e) = res {
                debug!(carrier = idx, error = %e, "carrier disconnected");
                self.record_event("carrier_disconnect", Some(idx), format!("{e}"))
                    .await;
            }
            self.carriers.write().await.remove(&idx);
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 3 / 2).min(Duration::from_secs(5));
        }
    }

    async fn run_single_carrier(&self, idx: usize, connector: Option<&TlsConnector>) -> Result<()> {
        let t0 = Instant::now();
        if is_ws_url(&self.config.relay_addr) {
            validate_ws_transport_security(&self.config)?;
            let mut req = self.config.relay_addr.as_str().into_client_request()?;
            if let Some(ref token) = self.config.auth_token {
                let mut bearer = format!("Bearer {token}");
                let hv = HeaderValue::from_str(&bearer);
                bearer.zeroize();
                req.headers_mut().insert("Authorization", hv?);
            }
            let (ws, _) = if let Some(ref pinned_tls) = self.tls_config {
                let ws_connector = tokio_tungstenite::Connector::Rustls(pinned_tls.clone());
                tokio::time::timeout(
                    Duration::from_secs(12),
                    tokio_tungstenite::connect_async_tls_with_config(
                        req,
                        None,
                        false,
                        Some(ws_connector),
                    ),
                )
                .await??
            } else {
                tokio::time::timeout(
                    Duration::from_secs(12),
                    tokio_tungstenite::connect_async(req),
                )
                .await??
            };
            let initial_rtt = (t0.elapsed().as_secs_f64() * 1000.0 / 2.0).clamp(10.0, 2000.0);
            let (mut ws_tx, mut ws_rx) = ws.split();
            let (client_io, bridge_io) = tokio::io::duplex(512 * 1024);
            let (mut b_rd, mut b_wr) = tokio::io::split(bridge_io);
            let pump_out = tokio::spawn(async move {
                let mut buf = vec![0u8; 64 * 1024];
                while let Ok(n) = b_rd.read(&mut buf).await {
                    if n == 0 {
                        let _ = ws_tx.send(Message::Close(None)).await;
                        break;
                    }
                    if ws_tx
                        .send(Message::Binary(buf[..n].to_vec()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            });
            let pump_in = tokio::spawn(async move {
                while let Some(Ok(msg)) = ws_rx.next().await {
                    match msg {
                        Message::Binary(data) => {
                            if b_wr.write_all(&data).await.is_err() {
                                break;
                            }
                        }
                        Message::Close(_) => break,
                        _ => {}
                    }
                }
                let _ = b_wr.shutdown().await;
            });
            let res = self
                .run_carrier_io(idx, client_io, initial_rtt, "wss-tls13".to_string())
                .await;
            pump_out.abort();
            pump_in.abort();
            return res;
        }

        let connector = connector.ok_or_else(|| anyhow!("missing mTLS client config"))?;
        let tcp = tokio::time::timeout(
            Duration::from_secs(10),
            TcpStream::connect(&self.config.relay_addr),
        )
        .await??;
        let tune = tune_tcp_stream(&tcp, self.config.mss);
        let tls = tokio::time::timeout(
            Duration::from_secs(10),
            connector.connect(self.server_name.clone(), tcp),
        )
        .await??;
        // TCP SYN+ACK + TLS 1.3 handshake is ~2 RTTs
        let initial_rtt = (t0.elapsed().as_secs_f64() * 1000.0 / 2.0).clamp(10.0, 2000.0);
        self.run_carrier_io(idx, tls, initial_rtt, tune.congestion_control)
            .await
    }

    async fn run_carrier_io<S>(
        &self,
        idx: usize,
        stream: S,
        initial_rtt: f64,
        congestion_control: String,
    ) -> Result<()>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (rd, wr) = tokio::io::split(stream);
        let mut rd = tokio::io::BufReader::with_capacity(256 * 1024, rd);
        let mut wr = tokio::io::BufWriter::with_capacity(256 * 1024, wr);
        wr.write_all(skymux_proto::PROTO_MAGIC).await?;
        wr.flush().await?;

        let (hi_tx, mut hi_rx) = mpsc::channel::<Frame>(256);
        let (lo_tx, mut lo_rx) = mpsc::channel::<Frame>(256);
        let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();

        let carrier = Arc::new(Carrier {
            id: idx,
            alive: AtomicBool::new(true),
            healthy: AtomicBool::new(true),
            next_sid: AtomicU32::new(1),
            inflight_opens: AtomicU32::new(0),
            hi_tx,
            lo_tx,
            priority_scheduling: self.config.priority_scheduling,
            streams: Mutex::new(HashMap::new()),
            load: Mutex::new(LoadState {
                bytes: 0.0,
                ts: Instant::now(),
                ewma_rtt_ms: initial_rtt,
                last_rx: Instant::now(),
                pending_ping_sent: None,
                congestion_control,
            }),
            bytes_tx: self.bytes_tx.clone(),
            bytes_rx: self.bytes_rx.clone(),
            cancel_tx: Mutex::new(Some(cancel_tx)),
        });

        self.carriers.write().await.insert(idx, carrier.clone());
        info!(carrier = idx, rtt_ms = initial_rtt as u64, "carrier ready");

        let prio = self.config.priority_scheduling;
        let writer_task = tokio::spawn(async move {
            loop {
                let frame = if prio {
                    // Strict biased priority: hi_rx is bounded to control + first 8 KiB per stream,
                    // so draining hi_rx before lo_rx never starves bulk and mathematically guarantees
                    // a one-way hi_tx -> lo_tx transition preserves per-stream FIFO ordering.
                    tokio::select! {
                        biased;
                        Some(f) = hi_rx.recv() => f,
                        Some(f) = lo_rx.recv() => f,
                        else => break,
                    }
                } else {
                    tokio::select! {
                        Some(f) = lo_rx.recv() => f,
                        Some(f) = hi_rx.recv() => f,
                        else => break,
                    }
                };
                if write_frame(&mut wr, &frame).await.is_err() {
                    break;
                }
                // Drain any immediately queued frames into BufWriter before flushing
                let mut coalesced = 0;
                while coalesced < 32 {
                    let next = if prio {
                        hi_rx.try_recv().ok().or_else(|| lo_rx.try_recv().ok())
                    } else {
                        lo_rx.try_recv().ok().or_else(|| hi_rx.try_recv().ok())
                    };
                    match next {
                        Some(nf) => {
                            if write_frame(&mut wr, &nf).await.is_err() {
                                return;
                            }
                            coalesced += 1;
                        }
                        None => break,
                    }
                }
                if wr.flush().await.is_err() {
                    break;
                }
            }
        });

        let c_rd = carrier.clone();
        let reader_fut = async move {
            loop {
                let frame = read_frame(&mut rd).await?;
                let n = frame.payload.len() + skymux_proto::HEADER_LEN;
                c_rd.record_load(n).await;
                c_rd.bytes_rx.fetch_add(n as u64, Ordering::Relaxed);
                {
                    let mut st = c_rd.load.lock().await;
                    st.last_rx = Instant::now();
                }

                match frame.frame_type {
                    FrameType::Pong => {
                        let mut st = c_rd.load.lock().await;
                        st.pending_ping_sent = None;
                        if frame.payload.len() == 16 {
                            let ts_ms =
                                u64::from_be_bytes(frame.payload[8..16].try_into().unwrap());
                            let now_ms = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_millis() as u64;
                            if now_ms >= ts_ms {
                                let sample = (now_ms - ts_ms) as f64;
                                st.ewma_rtt_ms = 0.7 * st.ewma_rtt_ms + 0.3 * sample;
                            }
                        }
                    }
                    FrameType::OpenOk => {
                        let mut streams = c_rd.streams.lock().await;
                        if let Some(entry) = streams.get_mut(&frame.stream_id) {
                            if let Some(ok_tx) = entry.open_ok.take() {
                                let _ = ok_tx.send(true);
                            }
                        }
                    }
                    FrameType::Data => {
                        let rx_tx = {
                            let mut streams = c_rd.streams.lock().await;
                            if let Some(entry) = streams.get_mut(&frame.stream_id) {
                                if !entry.got_first_byte {
                                    entry.got_first_byte = true;
                                    let _ = c_rd.inflight_opens.fetch_update(
                                        Ordering::Relaxed,
                                        Ordering::Relaxed,
                                        |v| Some(v.saturating_sub(1)),
                                    );
                                }
                                Some(entry.rx_tx.clone())
                            } else {
                                None
                            }
                        };
                        if let Some(tx) = rx_tx {
                            let _ = tx.send(StreamEvent::Data(frame.payload)).await;
                        }
                    }
                    FrameType::Fin => {
                        let rx_tx = {
                            let streams = c_rd.streams.lock().await;
                            streams.get(&frame.stream_id).map(|e| e.rx_tx.clone())
                        };
                        if let Some(tx) = rx_tx {
                            let _ = tx.send(StreamEvent::Fin).await;
                        }
                    }
                    FrameType::EdgeResp | FrameType::EdgeRespZstd => {
                        let entry = c_rd.streams.lock().await.remove(&frame.stream_id);
                        if let Some(e) = entry {
                            if !e.got_first_byte {
                                let _ = c_rd.inflight_opens.fetch_update(
                                    Ordering::Relaxed,
                                    Ordering::Relaxed,
                                    |v| Some(v.saturating_sub(1)),
                                );
                            }
                            let ev = if frame.frame_type == FrameType::EdgeRespZstd {
                                StreamEvent::EdgeRespZstd(frame.payload)
                            } else {
                                StreamEvent::EdgeResp(frame.payload)
                            };
                            let _ = e.rx_tx.send(ev).await;
                        }
                    }
                    FrameType::Rst => {
                        let entry = c_rd.streams.lock().await.remove(&frame.stream_id);
                        if let Some(mut e) = entry {
                            if !e.got_first_byte {
                                let _ = c_rd.inflight_opens.fetch_update(
                                    Ordering::Relaxed,
                                    Ordering::Relaxed,
                                    |v| Some(v.saturating_sub(1)),
                                );
                            }
                            if let Some(ok_tx) = e.open_ok.take() {
                                let _ = ok_tx.send(false);
                            }
                            let _ = e.rx_tx.try_send(StreamEvent::Rst);
                        }
                    }
                    _ => {}
                }
            }
            #[allow(unreachable_code)]
            Ok::<(), anyhow::Error>(())
        };

        let result = tokio::select! {
            r = reader_fut => r,
            _ = &mut cancel_rx => Err(anyhow!("carrier evicted by watchdog")),
        };

        writer_task.abort();
        carrier.mark_dead().await;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plaintext_ws_with_bearer_token_is_rejected_by_default() {
        let mut cfg = PoolConfig::default();
        cfg.relay_addr = "ws://relay.example.com/mux".to_string();
        cfg.auth_token = Some("super-secret-token".to_string());
        cfg.allow_insecure_ws = false;
        assert!(validate_ws_transport_security(&cfg).is_err());
        assert!(CarrierPool::start_ws(cfg).is_err());

        // Case-insensitive scheme check
        let mut upper_cfg = PoolConfig::default();
        upper_cfg.relay_addr = "WS://relay.example.com/mux".to_string();
        upper_cfg.auth_token = Some("super-secret-token".to_string());
        upper_cfg.allow_insecure_ws = false;
        assert!(validate_ws_transport_security(&upper_cfg).is_err());
    }

    #[test]
    fn ws_transport_security_allows_wss_or_explicit_insecure_opt_in() {
        let mut wss_cfg = PoolConfig::default();
        wss_cfg.relay_addr = "wss://relay.example.com/mux".to_string();
        wss_cfg.auth_token = Some("super-secret-token".to_string());
        wss_cfg.allow_insecure_ws = false;
        assert!(validate_ws_transport_security(&wss_cfg).is_ok());

        let mut local_opt_in = PoolConfig::default();
        local_opt_in.relay_addr = "ws://127.0.0.1:8080/mux".to_string();
        local_opt_in.auth_token = Some("local-dev-token".to_string());
        local_opt_in.allow_insecure_ws = true;
        assert!(validate_ws_transport_security(&local_opt_in).is_ok());

        let mut no_token_ws = PoolConfig::default();
        no_token_ws.relay_addr = "ws://127.0.0.1:8080/mux".to_string();
        no_token_ws.auth_token = None;
        no_token_ws.allow_insecure_ws = false;
        assert!(validate_ws_transport_security(&no_token_ws).is_ok());
    }

    #[test]
    fn scrub_endpoint_identifiers_redacts_hosts_ips_and_urls() {
        assert_eq!(
            scrub_endpoint_identifiers("failed to connect to 127.0.0.1:8444: connection refused"),
            "failed to connect to <redacted-endpoint>: connection refused"
        );
        assert_eq!(
            scrub_endpoint_identifiers("tls error for relay.prod.example.com:8443 (10.0.0.5)"),
            "tls error for <redacted-endpoint> (<redacted-ip>)"
        );
        assert_eq!(
            scrub_endpoint_identifiers("websocket failed at wss://relay.example.com:8443/ws?a=1"),
            "websocket failed at <redacted-url>"
        );
        assert_eq!(
            scrub_endpoint_identifiers("reset by peer [::ffff:192.168.1.10]:443 on 2001:db8::1"),
            "reset by peer <redacted-endpoint> on <redacted-ip>"
        );
        assert_eq!(
            scrub_endpoint_identifiers("lookup failed for localhost:19840 and localhost"),
            "lookup failed for <redacted-endpoint> and <redacted-host>"
        );
        // Preserves benign operational metrics and messages.
        assert_eq!(
            scrub_endpoint_identifiers("direct=12.5ms socks=4.2ms edge=0.0ms"),
            "direct=12.5ms socks=4.2ms edge=0.0ms"
        );
        assert_eq!(
            scrub_endpoint_identifiers("watchdog evicted stalled carrier"),
            "watchdog evicted stalled carrier"
        );
    }
}
