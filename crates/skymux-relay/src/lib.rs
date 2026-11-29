pub mod billing;

use anyhow::{anyhow, Result};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use rustls_pki_types::{pem::PemObject, CertificateDer};
use skymux_proto::{
    parse_server_name, read_frame, tune_tcp_stream, write_frame, EdgeRequest, EgressPolicy, Frame,
    FrameType, MAX_CHUNK_LEN, MAX_FRAME_LEN, PROTO_MAGIC,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{lookup_host, TcpListener, TcpStream};
use tokio::sync::{mpsc, Mutex, RwLock, Semaphore};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

pub const DEFAULT_MAX_EDGE_RESPONSE_BYTES: usize = MAX_FRAME_LEN;
pub const DEFAULT_MAX_EDGE_REQUESTS_PER_CARRIER: usize = 64;
pub const DEFAULT_DNS_CACHE_MAX_ENTRIES: usize = 1024;
pub const DEFAULT_MAX_CONNECTIONS: usize = 256;
pub const MAX_ALLOWED_EDGE_RESPONSE_BYTES: usize = MAX_FRAME_LEN;
pub const MAX_ALLOWED_EDGE_REQUESTS_PER_CARRIER: usize = 1024;
pub const MAX_ALLOWED_DNS_CACHE_ENTRIES: usize = 65_536;
pub const MAX_ALLOWED_CONNECTIONS: usize = 65_536;
pub const DEFAULT_EDGE_REQUEST_TIMEOUT_SECS: u64 = 15;
pub const MIN_AUTH_TOKEN_LEN: usize = 32;
pub const DEFAULT_AUTH_FAILURE_THRESHOLD: u32 = 5;
pub const DEFAULT_AUTH_BACKOFF_BASE_MS: u64 = 1_000;
pub const DEFAULT_AUTH_BACKOFF_MAX_MS: u64 = 60_000;
pub const DEFAULT_AUTH_RATE_LIMIT_WINDOW_SECS: u64 = 300;
pub const DEFAULT_AUTH_RATE_LIMIT_MAX_ENTRIES: usize = 4096;
pub const DEFAULT_CARRIER_IDLE_TIMEOUT_SECS: u64 = 90;
pub const DEFAULT_MAX_PINGS_PER_SEC: u32 = 20;
pub const DEFAULT_MAX_FRAMES_PER_SEC: u32 = 4096;

#[derive(Debug, Clone)]
pub struct RelayConfig {
    pub listen_addr: String,
    pub egress_policy: EgressPolicy,
    pub mss: Option<u32>,
    pub dns_cache_ttl_secs: u64,
    pub dns_cache_max_entries: usize,
    pub priority_scheduling: bool,
    pub max_streams_per_carrier: usize,
    pub max_edge_requests_per_carrier: usize,
    pub max_edge_response_bytes: usize,
    pub edge_request_timeout_secs: u64,
    pub max_connections: usize,
    pub edge_ca_cert: Option<PathBuf>,
    /// Blind zero-knowledge mode: hard-disables 1-RTT Edge TLS termination,
    /// suppresses all peer-IP / destination-host logs, and avoids DNS hostname caching.
    pub zero_knowledge: bool,
    /// Consecutive auth/handshake failures from one IP before exponential backoff engages.
    pub auth_failure_threshold: u32,
    /// Initial per-IP backoff duration in milliseconds after reaching `auth_failure_threshold`.
    pub auth_backoff_base_ms: u64,
    /// Maximum per-IP backoff duration in milliseconds.
    pub auth_backoff_max_ms: u64,
    /// Rolling window in seconds before an IP's auth failure counter resets.
    pub auth_rate_limit_window_secs: u64,
    /// Maximum number of distinct IPs tracked in the auth rate limiter.
    pub auth_rate_limit_max_entries: usize,
    /// Maximum idle duration waiting for the next carrier frame before evicting the carrier.
    pub carrier_idle_timeout: Duration,
    /// Maximum Ping frames accepted per second per carrier before eviction (0 = unlimited).
    pub max_pings_per_sec: u32,
    /// Maximum total frames accepted per second per carrier before eviction (0 = unlimited).
    pub max_frames_per_sec: u32,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            listen_addr: "0.0.0.0:8444".to_string(),
            egress_policy: EgressPolicy::default(),
            mss: Some(1280),
            dns_cache_ttl_secs: 0,
            dns_cache_max_entries: DEFAULT_DNS_CACHE_MAX_ENTRIES,
            priority_scheduling: true,
            max_streams_per_carrier: 256,
            max_edge_requests_per_carrier: DEFAULT_MAX_EDGE_REQUESTS_PER_CARRIER,
            max_edge_response_bytes: DEFAULT_MAX_EDGE_RESPONSE_BYTES,
            edge_request_timeout_secs: DEFAULT_EDGE_REQUEST_TIMEOUT_SECS,
            max_connections: DEFAULT_MAX_CONNECTIONS,
            edge_ca_cert: None,
            zero_knowledge: true,
            auth_failure_threshold: DEFAULT_AUTH_FAILURE_THRESHOLD,
            auth_backoff_base_ms: DEFAULT_AUTH_BACKOFF_BASE_MS,
            auth_backoff_max_ms: DEFAULT_AUTH_BACKOFF_MAX_MS,
            auth_rate_limit_window_secs: DEFAULT_AUTH_RATE_LIMIT_WINDOW_SECS,
            auth_rate_limit_max_entries: DEFAULT_AUTH_RATE_LIMIT_MAX_ENTRIES,
            carrier_idle_timeout: Duration::from_secs(DEFAULT_CARRIER_IDLE_TIMEOUT_SECS),
            max_pings_per_sec: DEFAULT_MAX_PINGS_PER_SEC,
            max_frames_per_sec: DEFAULT_MAX_FRAMES_PER_SEC,
        }
    }
}

impl RelayConfig {
    pub fn effective_max_connections(&self) -> usize {
        self.max_connections.clamp(1, MAX_ALLOWED_CONNECTIONS)
    }

    pub fn effective_max_edge_requests_per_carrier(&self) -> usize {
        self.max_edge_requests_per_carrier
            .clamp(1, MAX_ALLOWED_EDGE_REQUESTS_PER_CARRIER)
    }

    pub fn effective_max_edge_response_bytes(&self) -> usize {
        self.max_edge_response_bytes
            .clamp(1, MAX_ALLOWED_EDGE_RESPONSE_BYTES)
    }

    pub fn effective_dns_cache_max_entries(&self) -> usize {
        self.dns_cache_max_entries
            .min(MAX_ALLOWED_DNS_CACHE_ENTRIES)
    }
}

/// Validate that a WebSocket relay bearer token is non-trivial and at least 32 characters long.
/// Relay startup must fail closed when this returns an error.
pub fn validate_auth_token(token: &str) -> Result<()> {
    if token.len() < MIN_AUTH_TOKEN_LEN {
        return Err(anyhow!(
            "relay auth token is too short ({} chars); must be at least {} characters of high-entropy random data",
            token.len(),
            MIN_AUTH_TOKEN_LEN
        ));
    }
    if !token.chars().all(|c| c.is_ascii_graphic()) {
        return Err(anyhow!(
            "relay auth token must contain only printable ASCII non-whitespace characters"
        ));
    }
    let distinct: HashSet<u8> = token.bytes().collect();
    if distinct.len() < 8 {
        return Err(anyhow!(
            "relay auth token has insufficient entropy (only {} distinct characters); generate a random 32+ character token",
            distinct.len()
        ));
    }
    let lower = token.to_ascii_lowercase();
    const TRIVIAL_PATTERNS: &[&str] = &[
        "changeme",
        "password",
        "replace-me",
        "replace_me",
        "your-token",
        "your_token",
        "test-token",
        "test_token",
        "default-token",
        "default_token",
        "example-token",
        "example_token",
        "secret-token",
        "secret_token",
        "placeholder",
    ];
    for pat in TRIVIAL_PATTERNS {
        if lower.contains(pat) {
            return Err(anyhow!(
                "relay auth token appears to be a trivial placeholder; generate a random 32+ character token"
            ));
        }
    }
    let bytes = token.as_bytes();
    let monotonic_pairs = bytes
        .windows(2)
        .filter(|w| {
            let diff = w[1] as i16 - w[0] as i16;
            diff == 0 || diff == 1 || diff == -1
        })
        .count();
    if bytes.len() > 1 && monotonic_pairs * 4 >= (bytes.len() - 1) * 3 {
        return Err(anyhow!(
            "relay auth token is too sequential or repetitive; generate a random 32+ character token"
        ));
    }
    Ok(())
}

struct FailureRecord {
    failures: u32,
    last_failure: Instant,
    blocked_until: Option<Instant>,
}

struct IpAuthRateLimiter {
    failure_threshold: u32,
    backoff_base_ms: u64,
    backoff_max_ms: u64,
    window: Duration,
    max_entries: usize,
    entries: Mutex<HashMap<IpAddr, FailureRecord>>,
}

impl IpAuthRateLimiter {
    fn from_config(config: &RelayConfig) -> Self {
        Self {
            failure_threshold: config.auth_failure_threshold.max(1),
            backoff_base_ms: config.auth_backoff_base_ms.max(1),
            backoff_max_ms: config
                .auth_backoff_max_ms
                .max(config.auth_backoff_base_ms.max(1)),
            window: Duration::from_secs(config.auth_rate_limit_window_secs.max(1)),
            max_entries: config.auth_rate_limit_max_entries.max(1),
            entries: Mutex::new(HashMap::new()),
        }
    }

    async fn check(&self, ip: IpAddr) -> std::result::Result<(), Duration> {
        let now = Instant::now();
        let map = self.entries.lock().await;
        if let Some(rec) = map.get(&ip) {
            if let Some(until) = rec.blocked_until {
                if now < until {
                    return Err(until.saturating_duration_since(now));
                }
            }
        }
        Ok(())
    }

    async fn record_failure(&self, ip: IpAddr) -> Option<Duration> {
        let now = Instant::now();
        let mut map = self.entries.lock().await;
        if !map.contains_key(&ip) && map.len() >= self.max_entries {
            map.retain(|_, rec| {
                now.duration_since(rec.last_failure) <= self.window
                    || rec.blocked_until.is_some_and(|u| u > now)
            });
            while map.len() >= self.max_entries {
                if let Some(oldest_ip) = map
                    .iter()
                    .min_by_key(|(_, rec)| rec.last_failure)
                    .map(|(k, _)| *k)
                {
                    map.remove(&oldest_ip);
                } else {
                    break;
                }
            }
        }
        let rec = map.entry(ip).or_insert(FailureRecord {
            failures: 0,
            last_failure: now,
            blocked_until: None,
        });
        if now.duration_since(rec.last_failure) > self.window {
            rec.failures = 0;
            rec.blocked_until = None;
        }
        rec.failures = rec.failures.saturating_add(1);
        rec.last_failure = now;
        if rec.failures >= self.failure_threshold {
            let shift = (rec.failures - self.failure_threshold).min(10);
            let backoff_ms = self
                .backoff_base_ms
                .saturating_mul(1u64 << shift)
                .min(self.backoff_max_ms);
            let dur = Duration::from_millis(backoff_ms.max(1));
            rec.blocked_until = Some(now + dur);
            Some(dur)
        } else {
            None
        }
    }

    async fn record_success(&self, ip: IpAddr) {
        self.entries.lock().await.remove(&ip);
    }
}

struct WindowCounter {
    window_start: Instant,
    count: u32,
    limit: u32,
}

impl WindowCounter {
    fn new(limit: u32) -> Self {
        Self {
            window_start: Instant::now(),
            count: 0,
            limit,
        }
    }

    fn check_and_increment(&mut self) -> bool {
        if self.limit == 0 {
            return true;
        }
        let now = Instant::now();
        if now.duration_since(self.window_start) >= Duration::from_secs(1) {
            self.window_start = now;
            self.count = 0;
        }
        self.count = self.count.saturating_add(1);
        self.count <= self.limit
    }
}

fn build_edge_tls_config(extra_ca: Option<&PathBuf>) -> Result<Arc<ClientConfig>> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(path) = extra_ca {
        let data = std::fs::read(path)?;
        let mut rd = std::io::BufReader::new(data.as_slice());
        for cert in CertificateDer::pem_reader_iter(&mut rd) {
            roots.add(cert?)?;
        }
    }
    let cfg =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth();
    Ok(Arc::new(cfg))
}

type DnsCacheMap = HashMap<(String, u16), (Vec<SocketAddr>, Instant)>;

struct DnsCache {
    ttl: Duration,
    max_entries: usize,
    entries: RwLock<DnsCacheMap>,
}

impl DnsCache {
    fn new(ttl_secs: u64, max_entries: usize) -> Self {
        Self {
            ttl: Duration::from_secs(ttl_secs),
            max_entries: max_entries.min(MAX_ALLOWED_DNS_CACHE_ENTRIES),
            entries: RwLock::new(HashMap::new()),
        }
    }

    async fn insert(&self, key: (String, u16), addrs: Vec<SocketAddr>) {
        if self.ttl == Duration::ZERO || self.max_entries == 0 {
            return;
        }
        let now = Instant::now();
        let mut map = self.entries.write().await;
        if !map.contains_key(&key) && map.len() >= self.max_entries {
            map.retain(|_, (_, exp)| *exp > now);
            while map.len() >= self.max_entries {
                if let Some(oldest_key) = map
                    .iter()
                    .min_by_key(|(_, (_, exp))| *exp)
                    .map(|(k, _)| k.clone())
                {
                    map.remove(&oldest_key);
                } else {
                    break;
                }
            }
        }
        map.insert(key, (addrs, now + self.ttl));
    }

    async fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>> {
        let key = (host.to_string(), port);
        if self.ttl > Duration::ZERO && self.max_entries > 0 {
            if let Some((addrs, exp)) = self.entries.read().await.get(&key) {
                if Instant::now() < *exp {
                    return Ok(addrs.clone());
                }
            }
        }
        let addrs: Vec<SocketAddr> = lookup_host((host, port)).await?.collect();
        if addrs.is_empty() {
            return Err(anyhow!(
                "DNS lookup returned no addresses for {host}:{port}"
            ));
        }
        self.insert(key, addrs.clone()).await;
        Ok(addrs)
    }
}

enum UpstreamMsg {
    Data(Bytes),
    Fin,
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct StreamHandle {
    tx: mpsc::Sender<UpstreamMsg>,
    abort: tokio::task::AbortHandle,
}

async fn send_frame_bounded(
    tx: &mpsc::Sender<Frame>,
    frame: Frame,
    timeout: Duration,
) -> Result<()> {
    if timeout.is_zero() {
        tx.send(frame)
            .await
            .map_err(|_| anyhow!("carrier writer closed"))
    } else {
        match tokio::time::timeout(timeout, tx.send(frame)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(anyhow!("carrier writer closed")),
            Err(_) => Err(anyhow!("carrier evicted: write backpressure timeout")),
        }
    }
}

async fn send_upstream_bounded(
    tx: &mpsc::Sender<UpstreamMsg>,
    msg: UpstreamMsg,
    timeout: Duration,
) -> bool {
    if timeout.is_zero() {
        tx.send(msg).await.is_ok()
    } else {
        matches!(
            tokio::time::timeout(timeout, tx.send(msg)).await,
            Ok(Ok(()))
        )
    }
}

pub async fn run_relay(config: RelayConfig, tls_config: Arc<ServerConfig>) -> Result<()> {
    let listener = TcpListener::bind(&config.listen_addr).await?;
    let acceptor = TlsAcceptor::from(tls_config);
    let edge_tls = build_edge_tls_config(if config.zero_knowledge {
        None
    } else {
        config.edge_ca_cert.as_ref()
    })?;
    let dns_ttl = if config.zero_knowledge {
        0
    } else {
        config.dns_cache_ttl_secs
    };
    let dns_cache = Arc::new(DnsCache::new(
        dns_ttl,
        config.effective_dns_cache_max_entries(),
    ));
    let max_connections = config.effective_max_connections();
    let conn_sem = Arc::new(Semaphore::new(max_connections));
    let auth_limiter = Arc::new(IpAuthRateLimiter::from_config(&config));
    let active_interactive = Arc::new(AtomicUsize::new(0));
    let config = Arc::new(config);

    info!(
        listen = %config.listen_addr,
        zero_knowledge = config.zero_knowledge,
        "skymux relay listening"
    );

    loop {
        let (tcp, peer) = listener.accept().await?;
        let peer_ip = peer.ip();
        if let Err(retry_after) = auth_limiter.check(peer_ip).await {
            if !config.zero_knowledge {
                warn!(
                    %peer,
                    retry_after_ms = retry_after.as_millis() as u64,
                    "mTLS carrier dropped: IP in auth failure backoff"
                );
            }
            drop(tcp);
            continue;
        }
        let Ok(conn_permit) = conn_sem.clone().try_acquire_owned() else {
            if !config.zero_knowledge {
                warn!(
                    %peer,
                    max_connections,
                    "mTLS carrier rejected: connection cap reached"
                );
            }
            drop(tcp);
            continue;
        };
        let acceptor = acceptor.clone();
        let edge_tls = edge_tls.clone();
        let config = config.clone();
        let dns_cache = dns_cache.clone();
        let auth_limiter = auth_limiter.clone();
        let active_interactive = active_interactive.clone();

        tokio::spawn(async move {
            let _conn_permit = conn_permit;
            let tune = tune_tcp_stream(&tcp, config.mss);
            if !config.zero_knowledge {
                debug!(%peer, cc = %tune.congestion_control, mss = tune.mss_applied, "carrier TCP accepted");
            }
            match tokio::time::timeout(Duration::from_secs(12), acceptor.accept(tcp)).await {
                Ok(Ok(tls)) => {
                    auth_limiter.record_success(peer_ip).await;
                    if let Err(e) =
                        handle_carrier(tls, edge_tls, config.clone(), dns_cache, active_interactive)
                            .await
                    {
                        if !config.zero_knowledge {
                            debug!(%peer, error = %e, "carrier ended");
                        }
                    }
                }
                Ok(Err(e)) => {
                    let backoff = auth_limiter.record_failure(peer_ip).await;
                    if !config.zero_knowledge {
                        warn!(
                            %peer,
                            error = %e,
                            backoff_ms = backoff.map(|d| d.as_millis() as u64),
                            "mTLS handshake rejected"
                        );
                    }
                }
                Err(_) => {
                    let backoff = auth_limiter.record_failure(peer_ip).await;
                    if !config.zero_knowledge {
                        warn!(
                            %peer,
                            backoff_ms = backoff.map(|d| d.as_millis() as u64),
                            "mTLS handshake timed out"
                        );
                    }
                }
            }
        });
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

const PAIR_CODE_TTL_SECS: u64 = 300;
const PAIR_CODE_MAX_ACTIVE: usize = 16;
const PAIR_CODE_MAX_FAILED_ATTEMPTS: u32 = 5;
const MAX_PAIR_HTTP_REQUEST_BYTES: usize = 128 * 1024;
const DEBUG_REPORT_MAX_STORED: usize = 50;
const DEBUG_REPORT_RATE_WINDOW_SECS: u64 = 60;
const DEBUG_REPORT_MAX_PER_IP_PER_WINDOW: usize = 12;

#[derive(Debug, Clone)]
struct StoredDebugReport {
    report_id: String,
    received_unix_secs: u64,
    payload: serde_json::Value,
}

impl StoredDebugReport {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "report_id": self.report_id,
            "received_unix_secs": self.received_unix_secs,
            "payload": self.payload,
        })
    }
}

#[derive(Debug, Default)]
struct DebugReportState {
    reports: VecDeque<StoredDebugReport>,
    per_ip_hits: HashMap<IpAddr, Vec<Instant>>,
}

#[derive(Debug)]
struct DebugReportStore {
    rng: ring::rand::SystemRandom,
    state: Mutex<DebugReportState>,
}

impl DebugReportStore {
    fn new() -> Self {
        Self {
            rng: ring::rand::SystemRandom::new(),
            state: Mutex::new(DebugReportState::default()),
        }
    }

    fn random_report_id(&self) -> String {
        use ring::rand::SecureRandom;
        let mut buf = [0u8; 2];
        if self.rng.fill(&mut buf).is_ok() {
            format!("BUG-{:02X}{:02X}", buf[0], buf[1])
        } else {
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.subsec_millis())
                .unwrap_or(0);
            format!("BUG-{:04X}", ts & 0xFFFF)
        }
    }

    async fn submit(&self, peer_ip: IpAddr, payload: serde_json::Value) -> Option<String> {
        let now = Instant::now();
        let window = Duration::from_secs(DEBUG_REPORT_RATE_WINDOW_SECS);
        let mut state = self.state.lock().await;

        if state.per_ip_hits.len() > 1024 {
            state
                .per_ip_hits
                .retain(|_, hits| hits.iter().any(|t| now.duration_since(*t) <= window));
        }
        let hits = state.per_ip_hits.entry(peer_ip).or_default();
        hits.retain(|t| now.duration_since(*t) <= window);
        if hits.len() >= DEBUG_REPORT_MAX_PER_IP_PER_WINDOW {
            return None;
        }
        hits.push(now);

        let report_id = self.random_report_id();
        let received_unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        while state.reports.len() >= DEBUG_REPORT_MAX_STORED {
            state.reports.pop_back();
        }
        state.reports.push_front(StoredDebugReport {
            report_id: report_id.clone(),
            received_unix_secs,
            payload,
        });
        Some(report_id)
    }

    async fn list(&self) -> Vec<StoredDebugReport> {
        let state = self.state.lock().await;
        state.reports.iter().cloned().collect()
    }

    async fn latest(&self) -> Option<StoredDebugReport> {
        let state = self.state.lock().await;
        state.reports.front().cloned()
    }
}

fn scrub_debug_json(val: &mut serde_json::Value) {
    match val {
        serde_json::Value::String(s) => {
            if s.to_ascii_lowercase().contains("bearer ") {
                *s = "[REDACTED-BEARER]".to_string();
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr.iter_mut() {
                scrub_debug_json(item);
            }
        }
        serde_json::Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                let kl = k.to_ascii_lowercase();
                if kl.contains("token")
                    || kl.contains("secret")
                    || kl.contains("password")
                    || kl.contains("authorization")
                    || kl.contains("private_key")
                {
                    *v = serde_json::Value::String("[REDACTED]".to_string());
                } else {
                    scrub_debug_json(v);
                }
            }
        }
        _ => {}
    }
}

#[derive(Debug, Clone)]
struct IssuedPairCode {
    raw_digits: String,
    expires_at: Instant,
}

#[derive(Debug)]
struct PairingCodeStore {
    rng: ring::rand::SystemRandom,
    codes: Mutex<PairingCodeState>,
}

#[derive(Debug, Default)]
struct PairingCodeState {
    active: Vec<IssuedPairCode>,
    failed_attempts: u32,
}

impl PairingCodeStore {
    fn new() -> Self {
        Self {
            rng: ring::rand::SystemRandom::new(),
            codes: Mutex::new(PairingCodeState::default()),
        }
    }

    fn random_six_digits(&self) -> Result<String> {
        use ring::rand::SecureRandom;
        let mut buf = [0u8; 4];
        // Rejection-sample to eliminate modulo bias across 0..1_000_000.
        const LIMIT: u32 = 4_294_000_000;
        loop {
            self.rng
                .fill(&mut buf)
                .map_err(|_| anyhow!("CSPRNG failed while generating pairing code"))?;
            let val = u32::from_be_bytes(buf);
            if val < LIMIT {
                return Ok(format!("{:06}", val % 1_000_000));
            }
        }
    }

    async fn issue(&self) -> Result<(String, String, u64)> {
        let now = Instant::now();
        let raw = self.random_six_digits()?;
        let formatted = format!("{}-{}", &raw[..3], &raw[3..]);
        let mut state = self.codes.lock().await;
        state.active.retain(|c| c.expires_at > now);
        while state.active.len() >= PAIR_CODE_MAX_ACTIVE {
            state.active.remove(0);
        }
        state.failed_attempts = 0;
        state.active.push(IssuedPairCode {
            raw_digits: raw.clone(),
            expires_at: now + Duration::from_secs(PAIR_CODE_TTL_SECS),
        });
        Ok((raw, formatted, PAIR_CODE_TTL_SECS))
    }

    async fn claim(&self, candidate: &str) -> bool {
        let normalized: String = candidate
            .chars()
            .filter(|c| !c.is_ascii_whitespace() && *c != '-')
            .collect();
        if normalized.len() != 6 || !normalized.bytes().all(|b| b.is_ascii_digit()) {
            let mut state = self.codes.lock().await;
            state.failed_attempts = state.failed_attempts.saturating_add(1);
            if state.failed_attempts >= PAIR_CODE_MAX_FAILED_ATTEMPTS {
                state.active.clear();
            }
            return false;
        }

        let now = Instant::now();
        let mut state = self.codes.lock().await;
        state.active.retain(|c| c.expires_at > now);

        let mut matched_idx = None;
        for (idx, entry) in state.active.iter().enumerate() {
            if constant_time_eq(entry.raw_digits.as_bytes(), normalized.as_bytes()) {
                matched_idx = Some(idx);
            }
        }
        if let Some(idx) = matched_idx {
            state.active.remove(idx);
            state.failed_attempts = 0;
            true
        } else {
            state.failed_attempts = state.failed_attempts.saturating_add(1);
            if state.failed_attempts >= PAIR_CODE_MAX_FAILED_ATTEMPTS {
                state.active.clear();
            }
            false
        }
    }
}

async fn write_http_json(tcp: &mut TcpStream, status: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = tcp.write_all(resp.as_bytes()).await;
}

async fn write_http_bytes(
    tcp: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) {
    let csp = if content_type.starts_with("text/html") {
        "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"
    } else {
        "default-src 'none'; frame-ancestors 'none'"
    };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: {csp}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = tcp.write_all(head.as_bytes()).await;
    if !body.is_empty() {
        let _ = tcp.write_all(body).await;
    }
}

/// Loop-peek until `\r\n\r\n` arrives (or buffer full / timeout) so fragmented TCP upgrade headers
/// over small-MSS airplane Wi-Fi links are never misclassified or truncated before `Authorization`.
async fn peek_http_head(tcp: &TcpStream, timeout: Duration) -> Option<Vec<u8>> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut buf = vec![0u8; 4096];
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let n = tokio::time::timeout(remaining, tcp.peek(&mut buf))
            .await
            .ok()?
            .ok()?;
        if n == 0 {
            return None;
        }
        if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") || n >= buf.len() {
            buf.truncate(n);
            return Some(buf);
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn read_bounded_http_request(
    tcp: &mut TcpStream,
) -> Option<(String, String, String, Vec<(String, String)>, Vec<u8>)> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    let header_end = loop {
        let Ok(Ok(n)) = tokio::time::timeout(Duration::from_secs(5), tcp.read(&mut tmp)).await
        else {
            return None;
        };
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > MAX_PAIR_HTTP_REQUEST_BYTES {
            return None;
        }
    };

    let head_str = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = head_str.split("\r\n");
    let req_line = lines.next()?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_ascii_uppercase();
    let raw_target = parts.next()?;
    let (path, query) = match raw_target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (raw_target.to_string(), String::new()),
    };

    let mut headers = Vec::new();
    let mut content_len: usize = 0;
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                content_len = val.parse::<usize>().ok()?;
                if content_len > MAX_PAIR_HTTP_REQUEST_BYTES {
                    return None;
                }
            }
            headers.push((key, val));
        }
    }

    while buf.len() < header_end + content_len {
        let Ok(Ok(n)) = tokio::time::timeout(Duration::from_secs(5), tcp.read(&mut tmp)).await
        else {
            return None;
        };
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > header_end + MAX_PAIR_HTTP_REQUEST_BYTES {
            return None;
        }
    }
    let body_end = (header_end + content_len).min(buf.len());
    Some((
        method,
        path,
        query,
        headers,
        buf[header_end..body_end].to_vec(),
    ))
}

async fn handle_ws_relay_http(
    tcp: &mut TcpStream,
    peer_ip: IpAddr,
    config: &RelayConfig,
    auth_token: &str,
    auth_limiter: &IpAuthRateLimiter,
    pair_store: &PairingCodeStore,
    debug_store: &DebugReportStore,
    billing: &billing::BillingService,
) {
    let Some((method, path, query, headers, body)) = read_bounded_http_request(tcp).await else {
        write_http_json(
            tcp,
            "400 Bad Request",
            "{\"ok\":false,\"error\":\"Malformed HTTP request\"}\n",
        )
        .await;
        return;
    };

    if billing::is_billing_path(&path) {
        let (status, content_type, resp_body) = billing::handle_billing_request(
            billing, peer_ip, &method, &path, &query, &headers, &body,
        )
        .await;
        write_http_bytes(tcp, status, content_type, &resp_body).await;
        return;
    }

    if (method == "GET" || method == "HEAD") && path == "/" {
        let accepts_html = headers
            .iter()
            .find(|(k, _)| k == "accept")
            .map(|(_, v)| v.to_ascii_lowercase().contains("text/html"))
            .unwrap_or(false);
        if accepts_html {
            let (status, content_type, resp_body) = billing::handle_billing_request(
                billing, peer_ip, &method, "/pricing", &query, &headers, &[],
            )
            .await;
            write_http_bytes(tcp, status, content_type, &resp_body).await;
            return;
        }
    }

    if method == "POST" && path == "/debug/report" {
        let mut parsed: serde_json::Value = match serde_json::from_slice::<serde_json::Value>(&body)
        {
            Ok(v) if v.is_object() => v,
            _ => {
                write_http_json(
                    tcp,
                    "400 Bad Request",
                    "{\"ok\":false,\"error\":\"Invalid JSON report body\"}\n",
                )
                .await;
                return;
            }
        };
        scrub_debug_json(&mut parsed);
        let Some(report_id) = debug_store.submit(peer_ip, parsed.clone()).await else {
            write_http_json(
                tcp,
                "429 Too Many Requests",
                "{\"ok\":false,\"error\":\"Too many bug reports; try again shortly\"}\n",
            )
            .await;
            return;
        };
        let app_ver = parsed
            .get("app_version")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let mode = parsed
            .get("mode")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        info!(
            report_id = %report_id,
            app_version = %app_ver,
            mode = %mode,
            "received anonymized debug report"
        );
        let resp = serde_json::json!({
            "ok": true,
            "report_id": report_id,
            "stored": true,
        })
        .to_string();
        write_http_json(tcp, "200 OK", &format!("{resp}\n")).await;
        return;
    }

    if method == "GET" && (path == "/debug/reports" || path == "/debug/latest") {
        let expected = format!("Bearer {auth_token}");
        let provided = headers
            .iter()
            .find(|(k, _)| k == "authorization")
            .map(|(_, v)| v.as_str())
            .unwrap_or("");
        if !constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
            auth_limiter.record_failure(peer_ip).await;
            write_http_json(
                tcp,
                "401 Unauthorized",
                "{\"ok\":false,\"error\":\"Unauthorized\"}\n",
            )
            .await;
            return;
        }
        auth_limiter.record_success(peer_ip).await;
        let payload = if path == "/debug/latest" {
            let latest = debug_store.latest().await.map(|r| r.to_json());
            serde_json::json!({ "ok": true, "report": latest }).to_string()
        } else {
            let reports: Vec<serde_json::Value> = debug_store
                .list()
                .await
                .into_iter()
                .map(|r| r.to_json())
                .collect();
            serde_json::json!({ "ok": true, "count": reports.len(), "reports": reports }).to_string()
        };
        write_http_json(tcp, "200 OK", &format!("{payload}\n")).await;
        return;
    }

    if method == "POST" && path == "/pair/issue" {
        let expected = format!("Bearer {auth_token}");
        let provided = headers
            .iter()
            .find(|(k, _)| k == "authorization")
            .map(|(_, v)| v.as_str())
            .unwrap_or("");
        if !constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
            auth_limiter.record_failure(peer_ip).await;
            write_http_json(
                tcp,
                "401 Unauthorized",
                "{\"ok\":false,\"error\":\"Unauthorized\"}\n",
            )
            .await;
            return;
        }
        auth_limiter.record_success(peer_ip).await;
        match pair_store.issue().await {
            Ok((raw_code, formatted, expires_in_secs)) => {
                let payload = serde_json::json!({
                    "ok": true,
                    "code": formatted,
                    "raw_code": raw_code,
                    "expires_in_secs": expires_in_secs,
                    "ws_path": "/mux",
                })
                .to_string();
                write_http_json(tcp, "200 OK", &format!("{payload}\n")).await;
            }
            Err(_) => {
                write_http_json(
                    tcp,
                    "500 Internal Server Error",
                    "{\"ok\":false,\"error\":\"Failed to issue pairing code\"}\n",
                )
                .await;
            }
        }
        return;
    }

    if method == "POST" && path == "/pair/claim" {
        let parsed: serde_json::Value = match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(_) => {
                auth_limiter.record_failure(peer_ip).await;
                write_http_json(
                    tcp,
                    "400 Bad Request",
                    "{\"ok\":false,\"error\":\"Invalid JSON body\"}\n",
                )
                .await;
                return;
            }
        };
        let code = parsed.get("code").and_then(|v| v.as_str()).unwrap_or("");
        if !pair_store.claim(code).await {
            auth_limiter.record_failure(peer_ip).await;
            write_http_json(
                tcp,
                "401 Unauthorized",
                "{\"ok\":false,\"error\":\"Invalid or expired pairing code\"}\n",
            )
            .await;
            return;
        }
        auth_limiter.record_success(peer_ip).await;
        let payload = serde_json::json!({
            "ok": true,
            "ws_path": "/mux",
            "auth_token": auth_token,
            "carriers": 8,
        })
        .to_string();
        write_http_json(tcp, "200 OK", &format!("{payload}\n")).await;
        return;
    }

    let body = format!(
        "{{\"ok\":true,\"service\":\"skymux-ws-relay\",\"ws_path\":\"/mux\",\"zero_knowledge\":{}}}\n",
        config.zero_knowledge
    );
    write_http_json(tcp, "200 OK", &body).await;
}

/// Run a WebSocket (`ws://` behind TLS edge proxy like Replit Reserved VM or Cloudflare) relay.
/// Plain HTTP `GET /health` or `GET /` returns 200 OK JSON for deployment health checks;
/// `POST /pair/issue` (authenticated) and `POST /pair/claim` handle 6-digit one-time device pairing;
/// WebSocket upgrades require `Authorization: Bearer <auth_token>`.
pub async fn run_ws_relay(config: RelayConfig, auth_token: String) -> Result<()> {
    validate_auth_token(&auth_token)?;
    let listener = TcpListener::bind(&config.listen_addr).await?;
    let edge_tls = build_edge_tls_config(if config.zero_knowledge {
        None
    } else {
        config.edge_ca_cert.as_ref()
    })?;
    let dns_ttl = if config.zero_knowledge {
        0
    } else {
        config.dns_cache_ttl_secs
    };
    let dns_cache = Arc::new(DnsCache::new(
        dns_ttl,
        config.effective_dns_cache_max_entries(),
    ));
    let max_connections = config.effective_max_connections();
    let conn_sem = Arc::new(Semaphore::new(max_connections));
    let auth_limiter = Arc::new(IpAuthRateLimiter::from_config(&config));
    let pair_store = Arc::new(PairingCodeStore::new());
    let debug_store = Arc::new(DebugReportStore::new());
    let billing = billing::BillingService::new_from_env();
    if let Err(e) = billing.ensure_schema().await {
        warn!(error = %e, "could not initialize anon_accounts PostgreSQL schema (using fallback)");
    }
    let config = Arc::new(config);
    let auth_token = Arc::new(auth_token);
    let active_interactive = Arc::new(AtomicUsize::new(0));
    info!(
        listen = %config.listen_addr,
        zero_knowledge = config.zero_knowledge,
        "SkyMux WebSocket relay listening"
    );

    loop {
        let (mut tcp, peer) = listener.accept().await?;
        let peer_ip = peer.ip();
        if let Err(retry_after) = auth_limiter.check(peer_ip).await {
            if !config.zero_knowledge {
                warn!(
                    %peer,
                    retry_after_ms = retry_after.as_millis() as u64,
                    "ws carrier dropped: IP in auth failure backoff"
                );
            }
            drop(tcp);
            continue;
        }
        let Ok(conn_permit) = conn_sem.clone().try_acquire_owned() else {
            if !config.zero_knowledge {
                warn!(
                    %peer,
                    max_connections,
                    "ws carrier rejected: connection cap reached"
                );
            }
            drop(tcp);
            continue;
        };
        let edge_tls = edge_tls.clone();
        let config = config.clone();
        let auth_token = auth_token.clone();
        let dns_cache = dns_cache.clone();
        let auth_limiter = auth_limiter.clone();
        let pair_store = pair_store.clone();
        let debug_store = debug_store.clone();
        let billing = billing.clone();
        let active_interactive = active_interactive.clone();

        tokio::spawn(async move {
            let _conn_permit = conn_permit;
            let _ = tune_tcp_stream(&tcp, config.mss);
            let Some(peek_buf) = peek_http_head(&tcp, Duration::from_secs(5)).await else {
                return;
            };
            let head_raw = String::from_utf8_lossy(&peek_buf);
            let head = head_raw.to_ascii_lowercase();
            if !head.contains("upgrade: websocket") {
                handle_ws_relay_http(
                    &mut tcp,
                    peer_ip,
                    &config,
                    &auth_token,
                    &auth_limiter,
                    &pair_store,
                    &debug_store,
                    &billing,
                )
                .await;
                return;
            }

            // Pre-validate optional anonymous paid account code (SKYMUX-...) from peeked upgrade headers
            let mut anon_paid_ok = false;
            for line in head_raw.split("\r\n").skip(1) {
                if let Some((k, v)) = line.split_once(':') {
                    let kl = k.trim().to_ascii_lowercase();
                    let val = v.trim();
                    if kl == "x-skymux-account" && billing.is_active_anon_token(val).await {
                        anon_paid_ok = true;
                        break;
                    }
                    if kl == "authorization" {
                        if let Some(tok) = val.strip_prefix("Bearer ").or_else(|| val.strip_prefix("bearer ")) {
                            if billing.is_active_anon_token(tok).await {
                                anon_paid_ok = true;
                                break;
                            }
                        }
                    }
                }
            }

            let expected = format!("Bearer {}", auth_token);
            #[allow(clippy::result_large_err)]
            let auth_cb = move |req: &Request,
                                resp: Response|
                  -> std::result::Result<Response, ErrorResponse> {
                if anon_paid_ok {
                    return Ok(resp);
                }
                let provided = req
                    .headers()
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
                    Ok(resp)
                } else {
                    let mut err = ErrorResponse::new(Some(
                        "Unauthorized — provide operator token or active SKYMUX anonymous plan code (/pricing)".to_string(),
                    ));
                    *err.status_mut() = StatusCode::UNAUTHORIZED;
                    Err(err)
                }
            };
            let ws_res = tokio::time::timeout(
                Duration::from_secs(12),
                tokio_tungstenite::accept_hdr_async(tcp, auth_cb),
            )
            .await;

            match ws_res {
                Ok(Ok(ws)) => {
                    auth_limiter.record_success(peer_ip).await;
                    let (mut ws_tx, mut ws_rx) = ws.split();
                    let (relay_io, bridge_io) = tokio::io::duplex(512 * 1024);
                    let (mut b_rd, mut b_wr) = tokio::io::split(bridge_io);
                    let max_ctrl_per_sec = config.max_pings_per_sec;
                    let _pump_out = AbortOnDrop(tokio::spawn(async move {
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
                    }));
                    let _pump_in = AbortOnDrop(tokio::spawn(async move {
                        let mut ctrl_limiter = WindowCounter::new(max_ctrl_per_sec);
                        while let Some(Ok(msg)) = ws_rx.next().await {
                            match msg {
                                Message::Binary(data) => {
                                    if b_wr.write_all(&data).await.is_err() {
                                        break;
                                    }
                                }
                                Message::Close(_) => break,
                                Message::Ping(_) | Message::Pong(_) => {
                                    if !ctrl_limiter.check_and_increment() {
                                        break;
                                    }
                                }
                                _ => {
                                    // Reject unexpected Text/Frame messages to prevent WS control floods.
                                    break;
                                }
                            }
                        }
                        let _ = b_wr.shutdown().await;
                    }));

                    if let Err(e) = handle_carrier(
                        relay_io,
                        edge_tls,
                        config.clone(),
                        dns_cache,
                        active_interactive,
                    )
                    .await
                    {
                        if !config.zero_knowledge {
                            debug!(%peer, error = %e, "ws carrier ended");
                        }
                    }
                }
                Ok(Err(e)) => {
                    let backoff = auth_limiter.record_failure(peer_ip).await;
                    if !config.zero_knowledge {
                        warn!(
                            %peer,
                            error = %e,
                            backoff_ms = backoff.map(|d| d.as_millis() as u64),
                            "ws carrier rejected"
                        );
                    }
                }
                Err(_) => {
                    let backoff = auth_limiter.record_failure(peer_ip).await;
                    if !config.zero_knowledge {
                        warn!(
                            %peer,
                            backoff_ms = backoff.map(|d| d.as_millis() as u64),
                            "ws handshake timed out"
                        );
                    }
                }
            }
        });
    }
}

async fn handle_carrier<S>(
    stream: S,
    edge_tls: Arc<ClientConfig>,
    config: Arc<RelayConfig>,
    dns_cache: Arc<DnsCache>,
    active_interactive: Arc<AtomicUsize>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (rd, wr) = tokio::io::split(stream);
    let mut rd = tokio::io::BufReader::with_capacity(256 * 1024, rd);
    let mut wr = tokio::io::BufWriter::with_capacity(256 * 1024, wr);
    let mut magic = [0u8; 4];
    tokio::time::timeout(Duration::from_secs(10), rd.read_exact(&mut magic)).await??;
    if &magic != PROTO_MAGIC {
        return Err(anyhow!("invalid protocol magic"));
    }

    let (hi_tx, mut hi_rx) = mpsc::channel::<Frame>(256);
    let (lo_tx, mut lo_rx) = mpsc::channel::<Frame>(256);
    let prio = config.priority_scheduling;
    let io_timeout = config.carrier_idle_timeout;

    let writer_task = tokio::spawn(async move {
        loop {
            let frame = if prio {
                // Strict biased priority: hi_rx is bounded to control + first 16 KiB per stream,
                // guaranteeing one-way hi_tx -> lo_tx transitions preserve strict per-stream FIFO.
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
            let write_batch = async {
                write_frame(&mut wr, &frame).await?;
                let mut coalesced = 0;
                while coalesced < 32 {
                    let next = if prio {
                        hi_rx.try_recv().ok().or_else(|| lo_rx.try_recv().ok())
                    } else {
                        lo_rx.try_recv().ok().or_else(|| hi_rx.try_recv().ok())
                    };
                    match next {
                        Some(nf) => {
                            write_frame(&mut wr, &nf).await?;
                            coalesced += 1;
                        }
                        None => break,
                    }
                }
                wr.flush().await?;
                Ok::<(), anyhow::Error>(())
            };
            let write_ok = if io_timeout.is_zero() {
                write_batch.await.is_ok()
            } else {
                matches!(
                    tokio::time::timeout(io_timeout, write_batch).await,
                    Ok(Ok(()))
                )
            };
            if !write_ok {
                break;
            }
        }
    });

    let streams: Arc<Mutex<HashMap<u32, StreamHandle>>> = Arc::new(Mutex::new(HashMap::new()));
    let edge_sem = Arc::new(Semaphore::new(
        config.effective_max_edge_requests_per_carrier(),
    ));
    let mut edge_tasks = tokio::task::JoinSet::new();
    let mut stream_tasks = tokio::task::JoinSet::new();
    let mut ping_limiter = WindowCounter::new(config.max_pings_per_sec);
    let mut frame_limiter = WindowCounter::new(config.max_frames_per_sec);

    let res = async {
        loop {
            let frame = if io_timeout.is_zero() {
                read_frame(&mut rd).await?
            } else {
                match tokio::time::timeout(io_timeout, read_frame(&mut rd)).await {
                    Ok(res) => res?,
                    Err(_) => return Err(anyhow!("carrier evicted: idle read timeout")),
                }
            };
            if !frame_limiter.check_and_increment() {
                return Err(anyhow!("carrier evicted: frame rate limit exceeded"));
            }
            match frame.frame_type {
                FrameType::Ping => {
                    if !ping_limiter.check_and_increment() {
                        return Err(anyhow!("carrier evicted: ping flood limit exceeded"));
                    }
                    send_frame_bounded(&hi_tx, Frame::pong(frame.payload), io_timeout).await?;
                }
                FrameType::Open => {
                    let sid = frame.stream_id;
                    let (host, port) = match Frame::parse_open(&frame.payload) {
                        Ok(hp) => hp,
                        Err(_) => {
                            send_frame_bounded(
                                &hi_tx,
                                Frame::new(FrameType::Rst, sid, Bytes::new()),
                                io_timeout,
                            )
                            .await?;
                            continue;
                        }
                    };
                    while stream_tasks.try_join_next().is_some() {}
                    let mut map = streams.lock().await;
                    if map.len() >= config.max_streams_per_carrier {
                        drop(map);
                        send_frame_bounded(
                            &hi_tx,
                            Frame::new(FrameType::Rst, sid, Bytes::new()),
                            io_timeout,
                        )
                        .await?;
                        continue;
                    }
                    // Pre-register bounded channel synchronously so pipelined 0-RTT ClientHello frames queue safely
                    let (up_tx, up_rx) = mpsc::channel::<UpstreamMsg>(64);

                    let cfg = config.clone();
                    let dns = dns_cache.clone();
                    let hi = hi_tx.clone();
                    let lo = lo_tx.clone();
                    let map_ref = streams.clone();
                    let inter_ref = active_interactive.clone();

                    let abort = stream_tasks.spawn(async move {
                        run_target_stream(
                            sid, host, port, up_rx, cfg, dns, hi, lo, map_ref, inter_ref,
                        )
                        .await;
                    });
                    if let Some(prev) = map.insert(sid, StreamHandle { tx: up_tx, abort }) {
                        prev.abort.abort();
                    }
                    drop(map);
                }
                FrameType::Data => {
                    let tx = streams
                        .lock()
                        .await
                        .get(&frame.stream_id)
                        .map(|h| h.tx.clone());
                    if let Some(tx) = tx {
                        if !send_upstream_bounded(&tx, UpstreamMsg::Data(frame.payload), io_timeout)
                            .await
                        {
                            if let Some(h) = streams.lock().await.remove(&frame.stream_id) {
                                h.abort.abort();
                            }
                            send_frame_bounded(
                                &hi_tx,
                                Frame::new(FrameType::Rst, frame.stream_id, Bytes::new()),
                                io_timeout,
                            )
                            .await?;
                        }
                    }
                }
                FrameType::Fin => {
                    let tx = streams
                        .lock()
                        .await
                        .get(&frame.stream_id)
                        .map(|h| h.tx.clone());
                    if let Some(tx) = tx {
                        if !send_upstream_bounded(&tx, UpstreamMsg::Fin, io_timeout).await {
                            if let Some(h) = streams.lock().await.remove(&frame.stream_id) {
                                h.abort.abort();
                            }
                            send_frame_bounded(
                                &hi_tx,
                                Frame::new(FrameType::Rst, frame.stream_id, Bytes::new()),
                                io_timeout,
                            )
                            .await?;
                        }
                    }
                }
                FrameType::Rst => {
                    if let Some(h) = streams.lock().await.remove(&frame.stream_id) {
                        h.abort.abort();
                    }
                }
                FrameType::EdgeReq => {
                    let sid = frame.stream_id;
                    if config.zero_knowledge {
                        send_frame_bounded(
                            &hi_tx,
                            Frame::new(FrameType::Rst, sid, Bytes::new()),
                            io_timeout,
                        )
                        .await?;
                        continue;
                    }
                    // Reap completed Edge workers so JoinSet never accumulates finished handles.
                    while edge_tasks.try_join_next().is_some() {}
                    let Ok(edge_permit) = edge_sem.clone().try_acquire_owned() else {
                        send_frame_bounded(
                            &hi_tx,
                            edge_error_frame(sid, 503, "too many concurrent edge requests"),
                            io_timeout,
                        )
                        .await?;
                        continue;
                    };
                    let payload = frame.payload;
                    let cfg = config.clone();
                    let dns = dns_cache.clone();
                    let etls = edge_tls.clone();
                    let hi = hi_tx.clone();
                    edge_tasks.spawn(async move {
                        let _edge_permit = edge_permit;
                        run_edge_request(sid, payload, cfg, dns, etls, hi).await;
                    });
                }
                _ => {}
            }
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    }
    .await;

    streams.lock().await.clear();
    // Cancel and join all in-flight stream & Edge workers before returning so sockets,
    // buffers, and permits are reclaimed before the carrier connection permit is released.
    stream_tasks.abort_all();
    while stream_tasks.join_next().await.is_some() {}
    edge_tasks.abort_all();
    while edge_tasks.join_next().await.is_some() {}
    writer_task.abort();
    let _ = writer_task.await;
    res
}

fn edge_error_frame(sid: u32, status: u16, msg: &str) -> Frame {
    let body = format!(
        "HTTP/1.1 {status} Error\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{msg}",
        msg.len()
    );
    Frame::new(FrameType::EdgeResp, sid, Bytes::from(body))
}

fn is_http_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

fn is_valid_header_value(s: &str) -> bool {
    s.bytes().all(|b| b == b'\t' || (b >= 0x20 && b != 0x7f))
}

fn parse_edge_url(url: &str) -> Result<(bool, String, u16, String)> {
    if url.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(anyhow!(
            "invalid control or whitespace character in edge URL"
        ));
    }
    let (https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(anyhow!("unsupported URL scheme in edge request"));
    };
    let (hostport, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_string()),
        None => (rest, "/".to_string()),
    };
    if hostport.is_empty() || hostport.contains('@') {
        return Err(anyhow!("invalid host authority in edge URL"));
    }
    let default_port = if https { 443 } else { 80 };
    let (host, port) = if hostport.starts_with('[') {
        if let Some(end) = hostport.find(']') {
            let h = &hostport[1..end];
            let tail = &hostport[end + 1..];
            if tail.is_empty() {
                (h.to_string(), default_port)
            } else if let Some(p_str) = tail.strip_prefix(':') {
                let port = p_str
                    .parse::<u16>()
                    .map_err(|_| anyhow!("invalid port in edge URL"))?;
                (h.to_string(), port)
            } else {
                return Err(anyhow!("malformed IPv6 host authority in edge URL"));
            }
        } else {
            return Err(anyhow!("unterminated IPv6 literal in edge URL"));
        }
    } else if let Some((h, p)) = hostport.rsplit_once(':') {
        let port = p
            .parse::<u16>()
            .map_err(|_| anyhow!("invalid port in edge URL"))?;
        (h.to_string(), port)
    } else {
        (hostport.to_string(), default_port)
    };
    if host.is_empty()
        || host.len() > 255
        || host
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || matches!(b, b'/' | b'\\' | b'?' | b'#' | b'@'))
    {
        return Err(anyhow!("invalid host in edge URL"));
    }
    if !path.starts_with('/') || path.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(anyhow!("invalid path in edge URL"));
    }
    Ok((https, host, port, path))
}

fn build_edge_http_request(req: &EdgeRequest) -> Result<(bool, String, u16, Vec<u8>)> {
    if req.method.len() > 32 || !is_http_token(&req.method) {
        return Err(anyhow!("invalid HTTP method in edge request"));
    }
    let (https, host, port, path) = parse_edge_url(&req.url)?;
    // Preserve an explicit X-SkyMux-Origin-Host override (used when the client pins a validated
    // destination IP to prevent DNS rebinding) without forwarding the internal header to origin.
    let origin_host_header = req
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("x-skymux-origin-host"))
        .map(|(_, v)| v.trim())
        .filter(|v| !v.is_empty() && !v.bytes().any(|b| b <= 0x20 || b == 0x7f))
        .map(str::to_string)
        .unwrap_or_else(|| {
            if host.contains(':') {
                format!("[{host}]")
            } else {
                host.clone()
            }
        });
    let mut raw_req = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n",
        req.method, path, origin_host_header
    );
    for (k, v) in &req.headers {
        if !is_http_token(k) {
            return Err(anyhow!("invalid HTTP header name in edge request"));
        }
        if !is_valid_header_value(v) {
            return Err(anyhow!("invalid HTTP header value in edge request"));
        }
        let lk = k.to_ascii_lowercase();
        if matches!(
            lk.as_str(),
            "host"
                | "x-skymux-origin-host"
                | "connection"
                | "proxy-connection"
                | "accept-encoding"
                | "content-length"
                | "transfer-encoding"
                | "te"
                | "trailer"
                | "upgrade"
                | "keep-alive"
        ) {
            continue;
        }
        raw_req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !req.body.is_empty() {
        raw_req.push_str(&format!("Content-Length: {}\r\n", req.body.len()));
    }
    raw_req.push_str("\r\n");
    let mut req_bytes = raw_req.into_bytes();
    req_bytes.extend_from_slice(&req.body);
    Ok((https, host, port, req_bytes))
}

/// Every resolved IP address for a target host must satisfy the egress policy.
fn select_allowed_addr(addrs: &[SocketAddr], policy: &EgressPolicy) -> Result<SocketAddr> {
    if addrs.is_empty() {
        return Err(anyhow!("no resolved addresses"));
    }
    for addr in addrs {
        policy.check_addr(*addr)?;
    }
    Ok(addrs[0])
}

async fn read_bounded<R: AsyncRead + Unpin>(reader: &mut R, max_bytes: usize) -> Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(max_bytes.min(16 * 1024));
    let limit = (max_bytes as u64).saturating_add(1);
    reader.take(limit).read_to_end(&mut buf).await?;
    if buf.len() > max_bytes {
        return Err(anyhow!(
            "origin response exceeded maximum allowed size of {max_bytes} bytes"
        ));
    }
    Ok(buf)
}

async fn run_edge_request(
    sid: u32,
    payload: Bytes,
    config: Arc<RelayConfig>,
    dns_cache: Arc<DnsCache>,
    edge_tls: Arc<ClientConfig>,
    hi_tx: mpsc::Sender<Frame>,
) {
    let deadline = Duration::from_secs(config.edge_request_timeout_secs.max(1));
    if tokio::time::timeout(
        deadline,
        run_edge_request_inner(sid, payload, config, dns_cache, edge_tls, hi_tx.clone()),
    )
    .await
    .is_err()
    {
        let _ = hi_tx.try_send(edge_error_frame(sid, 504, "edge request timed out"));
    }
}

async fn run_edge_request_inner(
    sid: u32,
    payload: Bytes,
    config: Arc<RelayConfig>,
    dns_cache: Arc<DnsCache>,
    edge_tls: Arc<ClientConfig>,
    hi_tx: mpsc::Sender<Frame>,
) {
    let req: EdgeRequest = match serde_json::from_slice(&payload) {
        Ok(r) => r,
        Err(e) => {
            let _ = hi_tx
                .send(edge_error_frame(
                    sid,
                    400,
                    &format!("bad edge request: {e}"),
                ))
                .await;
            return;
        }
    };
    let (https, host, port, req_bytes) = match build_edge_http_request(&req) {
        Ok(v) => v,
        Err(e) => {
            let _ = hi_tx.send(edge_error_frame(sid, 400, &e.to_string())).await;
            return;
        }
    };
    let addrs =
        match tokio::time::timeout(Duration::from_secs(6), dns_cache.resolve(&host, port)).await {
            Ok(Ok(a)) => a,
            Ok(Err(e)) => {
                let _ = hi_tx
                    .send(edge_error_frame(sid, 502, &format!("DNS failed: {e}")))
                    .await;
                return;
            }
            Err(_) => {
                let _ = hi_tx
                    .send(edge_error_frame(sid, 504, "DNS lookup timed out"))
                    .await;
                return;
            }
        };
    let target_addr = match select_allowed_addr(&addrs, &config.egress_policy) {
        Ok(addr) => addr,
        Err(_) => {
            let _ = hi_tx
                .send(edge_error_frame(
                    sid,
                    403,
                    "blocked by relay SSRF egress policy",
                ))
                .await;
            return;
        }
    };

    let tcp =
        match tokio::time::timeout(Duration::from_secs(8), TcpStream::connect(target_addr)).await {
            Ok(Ok(s)) => s,
            _ => {
                let _ = hi_tx
                    .send(edge_error_frame(sid, 502, "origin connect failed"))
                    .await;
                return;
            }
        };
    let _ = tcp.set_nodelay(true);

    let max_resp = config.effective_max_edge_response_bytes();
    let fetch_res: Result<Vec<u8>> = if https {
        let sn = match parse_server_name(&host) {
            Ok(s) => s,
            Err(e) => {
                let _ = hi_tx.send(edge_error_frame(sid, 400, &e.to_string())).await;
                return;
            }
        };
        let connector = TlsConnector::from(edge_tls);
        match tokio::time::timeout(Duration::from_secs(8), connector.connect(sn, tcp)).await {
            Ok(Ok(mut tls)) => {
                let write_res = tokio::time::timeout(Duration::from_secs(8), async {
                    tls.write_all(&req_bytes).await?;
                    tls.flush().await
                })
                .await;
                match write_res {
                    Ok(Ok(())) => match tokio::time::timeout(
                        Duration::from_secs(10),
                        read_bounded(&mut tls, max_resp),
                    )
                    .await
                    {
                        Ok(res) => res,
                        Err(_) => Err(anyhow!("origin TLS read timed out")),
                    },
                    Ok(Err(_)) => Err(anyhow!("origin TLS write failed")),
                    Err(_) => Err(anyhow!("origin TLS write timed out")),
                }
            }
            _ => Err(anyhow!("origin TLS handshake failed")),
        }
    } else {
        let mut tcp = tcp;
        let write_res = tokio::time::timeout(Duration::from_secs(8), async {
            tcp.write_all(&req_bytes).await?;
            tcp.flush().await
        })
        .await;
        match write_res {
            Ok(Ok(())) => match tokio::time::timeout(
                Duration::from_secs(10),
                read_bounded(&mut tcp, max_resp),
            )
            .await
            {
                Ok(res) => res,
                Err(_) => Err(anyhow!("origin TCP read timed out")),
            },
            Ok(Err(_)) => Err(anyhow!("origin TCP write failed")),
            Err(_) => Err(anyhow!("origin TCP write timed out")),
        }
    };

    let resp_bytes = match fetch_res {
        Ok(b) => b,
        Err(e) => {
            let _ = hi_tx.send(edge_error_frame(sid, 502, &e.to_string())).await;
            return;
        }
    };

    // Wire-speed Zstd compression over the satellite pipe when payload shrinks!
    let frame = if resp_bytes.len() >= 256 {
        match zstd::bulk::compress(&resp_bytes, 3) {
            Ok(compressed) if compressed.len() + 16 < resp_bytes.len() => {
                Frame::new(FrameType::EdgeRespZstd, sid, Bytes::from(compressed))
            }
            _ => Frame::new(FrameType::EdgeResp, sid, Bytes::from(resp_bytes)),
        }
    } else {
        Frame::new(FrameType::EdgeResp, sid, Bytes::from(resp_bytes))
    };
    let _ = hi_tx.send(frame).await;
}

struct InteractiveGuard {
    counter: Arc<AtomicUsize>,
    active: bool,
}

impl InteractiveGuard {
    fn new(counter: Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        Self {
            counter,
            active: true,
        }
    }
    fn release(&mut self) {
        if self.active {
            self.active = false;
            self.counter.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

impl Drop for InteractiveGuard {
    fn drop(&mut self) {
        self.release();
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_target_stream(
    sid: u32,
    host: String,
    port: u16,
    mut up_rx: mpsc::Receiver<UpstreamMsg>,
    config: Arc<RelayConfig>,
    dns_cache: Arc<DnsCache>,
    hi_tx: mpsc::Sender<Frame>,
    lo_tx: mpsc::Sender<Frame>,
    streams: Arc<Mutex<HashMap<u32, StreamHandle>>>,
    active_interactive: Arc<AtomicUsize>,
) {
    let mut inter_guard = InteractiveGuard::new(active_interactive.clone());
    let addrs =
        match tokio::time::timeout(Duration::from_secs(6), dns_cache.resolve(&host, port)).await {
            Ok(Ok(a)) => a,
            _ => {
                streams.lock().await.remove(&sid);
                let _ = hi_tx
                    .send(Frame::new(FrameType::Rst, sid, Bytes::new()))
                    .await;
                return;
            }
        };

    // Enforce egress policy on every resolved address before dialing
    let target_addr = match select_allowed_addr(&addrs, &config.egress_policy) {
        Ok(addr) => addr,
        Err(_) => {
            if !config.zero_knowledge {
                warn!(%host, port, "destination blocked by egress policy");
            }
            streams.lock().await.remove(&sid);
            let _ = hi_tx
                .send(Frame::new(FrameType::Rst, sid, Bytes::new()))
                .await;
            return;
        }
    };

    let target =
        match tokio::time::timeout(Duration::from_secs(8), TcpStream::connect(target_addr)).await {
            Ok(Ok(s)) => s,
            _ => {
                streams.lock().await.remove(&sid);
                let _ = hi_tx
                    .send(Frame::new(FrameType::Rst, sid, Bytes::new()))
                    .await;
                return;
            }
        };

    let _ = tune_tcp_stream(&target, None);
    if hi_tx
        .send(Frame::new(FrameType::OpenOk, sid, Bytes::new()))
        .await
        .is_err()
    {
        streams.lock().await.remove(&sid);
        return;
    }

    let (mut t_rd, mut t_wr) = target.into_split();

    // RAII guard ensures the nested c2t pump is aborted even if run_target_stream itself is aborted.
    let _c2t_guard = AbortOnDrop(tokio::spawn(async move {
        while let Some(msg) = up_rx.recv().await {
            match msg {
                UpstreamMsg::Data(b) => {
                    if t_wr.write_all(&b).await.is_err() {
                        break;
                    }
                }
                UpstreamMsg::Fin => {
                    let _ = t_wr.shutdown().await;
                    break;
                }
            }
        }
    }));

    // Pump target -> carrier with interactive-first priority on the first 16 KiB (ServerHello + HTTP headers)
    // and cross-carrier bulk yielding while interactive streams are active so bulk transfers do not
    // bloat the aircraft's shared per-seat downlink shaper.
    let mut buf = vec![0u8; MAX_CHUNK_LEN];
    let mut sent_bytes: usize = 0;
    let mut used_lo = false;
    loop {
        if config.priority_scheduling && sent_bytes >= 32768 {
            inter_guard.release();
            if active_interactive.load(Ordering::Relaxed) > 0 {
                tokio::time::sleep(Duration::from_millis(35)).await;
            }
        }
        match t_rd.read(&mut buf).await {
            Ok(0) => {
                let fin_tx = if config.priority_scheduling && !used_lo {
                    &hi_tx
                } else {
                    &lo_tx
                };
                let _ = fin_tx
                    .send(Frame::new(FrameType::Fin, sid, Bytes::new()))
                    .await;
                break;
            }
            Ok(n) => {
                let frame = Frame::new(FrameType::Data, sid, Bytes::copy_from_slice(&buf[..n]));
                let use_hi = config.priority_scheduling && !used_lo && sent_bytes < 16384;
                if !use_hi {
                    used_lo = true;
                }
                let tx = if use_hi { &hi_tx } else { &lo_tx };
                sent_bytes += n;
                if tx.send(frame).await.is_err() {
                    break;
                }
            }
            Err(_) => {
                let _ = hi_tx
                    .send(Frame::new(FrameType::Rst, sid, Bytes::new()))
                    .await;
                break;
            }
        }
    }

    drop(_c2t_guard);
    streams.lock().await.remove(&sid);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edge_request_rejects_crlf_and_control_chars_and_strips_framing_headers() {
        // Valid request with caller-supplied framing headers stripped
        let valid = EdgeRequest {
            method: "POST".to_string(),
            url: "http://example.com/submit?a=1".to_string(),
            headers: vec![
                ("X-Custom".to_string(), "ok-value".to_string()),
                ("Transfer-Encoding".to_string(), "chunked".to_string()),
                ("Content-Length".to_string(), "99999".to_string()),
                ("Host".to_string(), "evil.example".to_string()),
                ("Connection".to_string(), "keep-alive".to_string()),
            ],
            body: b"hello".to_vec(),
        };
        let (https, host, port, raw) = build_edge_http_request(&valid).unwrap();
        assert!(!https);
        assert_eq!(host, "example.com");
        assert_eq!(port, 80);
        let raw_str = String::from_utf8(raw).unwrap();
        assert!(raw_str.starts_with("POST /submit?a=1 HTTP/1.1\r\nHost: example.com\r\n"));
        assert!(raw_str.contains("X-Custom: ok-value\r\n"));
        assert!(raw_str.contains("Content-Length: 5\r\n"));
        assert!(!raw_str.contains("99999"));
        assert!(!raw_str.to_ascii_lowercase().contains("transfer-encoding"));
        assert!(!raw_str.contains("evil.example"));

        // CRLF in method
        let bad_method = EdgeRequest {
            method: "GET /admin HTTP/1.1\r\nX-Injected: 1".to_string(),
            url: "http://example.com/".to_string(),
            headers: vec![],
            body: vec![],
        };
        assert!(build_edge_http_request(&bad_method).is_err());

        // CRLF / space in path
        let bad_path = EdgeRequest {
            method: "GET".to_string(),
            url: "http://example.com/ok\r\nX-Smuggle: yes".to_string(),
            headers: vec![],
            body: vec![],
        };
        assert!(build_edge_http_request(&bad_path).is_err());

        // CRLF in host
        let bad_host = EdgeRequest {
            method: "GET".to_string(),
            url: "http://example.com\r\nX-Host: bad/path".to_string(),
            headers: vec![],
            body: vec![],
        };
        assert!(build_edge_http_request(&bad_host).is_err());

        // CRLF in header name
        let bad_hdr_name = EdgeRequest {
            method: "GET".to_string(),
            url: "http://example.com/".to_string(),
            headers: vec![("X-Bad\r\nInjected".to_string(), "v".to_string())],
            body: vec![],
        };
        assert!(build_edge_http_request(&bad_hdr_name).is_err());

        // CRLF / NUL in header value
        let bad_hdr_val = EdgeRequest {
            method: "GET".to_string(),
            url: "http://example.com/".to_string(),
            headers: vec![(
                "X-Test".to_string(),
                "ok\r\nTransfer-Encoding: chunked".to_string(),
            )],
            body: vec![],
        };
        assert!(build_edge_http_request(&bad_hdr_val).is_err());

        let nul_hdr_val = EdgeRequest {
            method: "GET".to_string(),
            url: "http://example.com/".to_string(),
            headers: vec![("X-Test".to_string(), "ok\0bad".to_string())],
            body: vec![],
        };
        assert!(build_edge_http_request(&nul_hdr_val).is_err());
    }

    #[test]
    fn select_allowed_addr_blocks_mixed_dns_and_special_ranges() {
        let policy = EgressPolicy::default();

        // All public -> allowed
        let public = vec![
            "93.184.216.34:443".parse().unwrap(),
            "1.1.1.1:443".parse().unwrap(),
        ];
        assert_eq!(
            select_allowed_addr(&public, &policy).unwrap(),
            "93.184.216.34:443".parse().unwrap()
        );

        // Mixed public + loopback -> blocked
        let mixed_loopback = vec![
            "93.184.216.34:443".parse().unwrap(),
            "127.0.0.1:443".parse().unwrap(),
        ];
        assert!(select_allowed_addr(&mixed_loopback, &policy).is_err());

        // Mixed public + metadata -> blocked
        let mixed_metadata = vec![
            "1.1.1.1:80".parse().unwrap(),
            "169.254.169.254:80".parse().unwrap(),
        ];
        assert!(select_allowed_addr(&mixed_metadata, &policy).is_err());

        // Mixed public + NAT64 -> blocked
        let mixed_nat64 = vec![
            "1.1.1.1:443".parse().unwrap(),
            "[64:ff9b::10.0.0.1]:443".parse().unwrap(),
        ];
        assert!(select_allowed_addr(&mixed_nat64, &policy).is_err());

        // Mixed public + benchmark range -> blocked
        let mixed_bench = vec![
            "1.1.1.1:443".parse().unwrap(),
            "198.18.0.1:443".parse().unwrap(),
        ];
        assert!(select_allowed_addr(&mixed_bench, &policy).is_err());
    }

    #[tokio::test]
    async fn dns_cache_enforces_max_entries_with_eviction() {
        let cache = DnsCache::new(60, 2);
        let addr: SocketAddr = "93.184.216.34:443".parse().unwrap();
        cache
            .insert(("a.example".to_string(), 443), vec![addr])
            .await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        cache
            .insert(("b.example".to_string(), 443), vec![addr])
            .await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        cache
            .insert(("c.example".to_string(), 443), vec![addr])
            .await;

        let map = cache.entries.read().await;
        assert_eq!(map.len(), 2);
        assert!(
            !map.contains_key(&("a.example".to_string(), 443)),
            "earliest-expiring entry should be evicted"
        );
        assert!(map.contains_key(&("b.example".to_string(), 443)));
        assert!(map.contains_key(&("c.example".to_string(), 443)));
    }

    #[tokio::test]
    async fn read_bounded_rejects_oversized_responses() {
        let exact = vec![b'x'; 128];
        let mut cur = std::io::Cursor::new(exact.clone());
        let got = read_bounded(&mut cur, 128).await.unwrap();
        assert_eq!(got.len(), 128);

        let oversized = vec![b'y'; 129];
        let mut cur_big = std::io::Cursor::new(oversized);
        assert!(read_bounded(&mut cur_big, 128).await.is_err());
    }

    #[tokio::test]
    async fn edge_request_caps_oversized_origin_response_and_rejects_smuggling() {
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin.local_addr().unwrap();
        let origin_hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = origin_hits.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = origin.accept().await {
                hits_bg.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let body = vec![b'A'; 4096];
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                    let _ = sock.shutdown().await;
                });
            }
        });

        let cfg = Arc::new(RelayConfig {
            egress_policy: EgressPolicy {
                allow_loopback: true,
                allow_private: false,
                allowed_ports: None,
            },
            max_edge_response_bytes: 512,
            ..RelayConfig::default()
        });
        let dns = Arc::new(DnsCache::new(60, 16));
        let edge_tls = build_edge_tls_config(None).unwrap();

        // 1) Smuggled CRLF header must be rejected with 400 before touching origin
        let (hi_tx, mut hi_rx) = mpsc::channel(8);
        let bad_req = EdgeRequest {
            method: "GET".to_string(),
            url: format!("http://{origin_addr}/test"),
            headers: vec![("X-Evil".to_string(), "1\r\nX-Injected: 2".to_string())],
            body: vec![],
        };
        run_edge_request(
            1,
            Bytes::from(serde_json::to_vec(&bad_req).unwrap()),
            cfg.clone(),
            dns.clone(),
            edge_tls.clone(),
            hi_tx.clone(),
        )
        .await;
        let f1 = hi_rx.recv().await.unwrap();
        assert_eq!(f1.frame_type, FrameType::EdgeResp);
        assert!(String::from_utf8_lossy(&f1.payload).starts_with("HTTP/1.1 400 "));
        assert_eq!(origin_hits.load(Ordering::Relaxed), 0);

        // 2) Oversized origin response must be capped and return 502
        let ok_req = EdgeRequest {
            method: "GET".to_string(),
            url: format!("http://{origin_addr}/big"),
            headers: vec![],
            body: vec![],
        };
        run_edge_request(
            2,
            Bytes::from(serde_json::to_vec(&ok_req).unwrap()),
            cfg,
            dns,
            edge_tls,
            hi_tx,
        )
        .await;
        let f2 = hi_rx.recv().await.unwrap();
        assert_eq!(f2.frame_type, FrameType::EdgeResp);
        let resp_str = String::from_utf8_lossy(&f2.payload);
        assert!(resp_str.starts_with("HTTP/1.1 502 "), "got: {resp_str}");
        assert!(resp_str.contains("exceeded maximum allowed size"));
    }

    #[tokio::test]
    async fn carrier_enforces_per_carrier_edge_concurrency_limit() {
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = origin.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                        .await;
                    let _ = sock.shutdown().await;
                });
            }
        });

        let (mut client_io, server_io) = tokio::io::duplex(64 * 1024);
        let cfg = Arc::new(RelayConfig {
            egress_policy: EgressPolicy {
                allow_loopback: true,
                allow_private: false,
                allowed_ports: None,
            },
            max_edge_requests_per_carrier: 1,
            zero_knowledge: false,
            ..RelayConfig::default()
        });
        let dns = Arc::new(DnsCache::new(60, 16));
        let edge_tls = build_edge_tls_config(None).unwrap();
        let active_interactive = Arc::new(AtomicUsize::new(0));

        let carrier_task = tokio::spawn(async move {
            let _ = handle_carrier(server_io, edge_tls, cfg, dns, active_interactive).await;
        });

        client_io.write_all(PROTO_MAGIC).await.unwrap();
        let req = EdgeRequest {
            method: "GET".to_string(),
            url: format!("http://{origin_addr}/slow"),
            headers: vec![],
            body: vec![],
        };
        let payload = Bytes::from(serde_json::to_vec(&req).unwrap());
        write_frame(
            &mut client_io,
            &Frame::new(FrameType::EdgeReq, 10, payload.clone()),
        )
        .await
        .unwrap();
        write_frame(&mut client_io, &Frame::new(FrameType::EdgeReq, 11, payload))
            .await
            .unwrap();
        client_io.flush().await.unwrap();

        let first = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut client_io))
            .await
            .unwrap()
            .unwrap();
        let second = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut client_io))
            .await
            .unwrap()
            .unwrap();

        let resps = [
            (
                first.stream_id,
                String::from_utf8_lossy(&first.payload).to_string(),
            ),
            (
                second.stream_id,
                String::from_utf8_lossy(&second.payload).to_string(),
            ),
        ];
        assert!(
            resps
                .iter()
                .any(|(_, body)| body.starts_with("HTTP/1.1 503 ")),
            "expected one 503 concurrency rejection, got: {resps:?}"
        );
        assert!(
            resps
                .iter()
                .any(|(_, body)| body.starts_with("HTTP/1.1 200 ")),
            "expected one 200 response, got: {resps:?}"
        );

        drop(client_io);
        carrier_task.abort();
    }

    #[tokio::test]
    async fn ws_relay_enforces_max_connections_cap() {
        let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = probe.local_addr().unwrap();
        drop(probe);

        let cfg = RelayConfig {
            listen_addr: addr.to_string(),
            max_connections: 1,
            ..RelayConfig::default()
        };
        let srv = tokio::spawn(async move {
            let _ = run_ws_relay(cfg, "9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e".to_string()).await;
        });
        tokio::time::sleep(Duration::from_millis(80)).await;

        // First connection holds the single permit (doesn't send anything yet, stays in peek timeout)
        let _conn1 = TcpStream::connect(addr).await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;

        // Second connection should be dropped immediately because max_connections == 1
        let mut conn2 = TcpStream::connect(addr).await.unwrap();
        let mut buf = [0u8; 64];
        let n = tokio::time::timeout(Duration::from_millis(500), conn2.read(&mut buf))
            .await
            .expect("excess connection should close promptly")
            .unwrap();
        assert_eq!(n, 0, "excess connection must be closed immediately");

        srv.abort();
    }

    #[tokio::test]
    async fn mtls_relay_enforces_max_connections_cap_and_recovers() {
        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let tmp = std::env::temp_dir().join(format!(
            "skymux-relay-mtls-cap-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let _guard = TempDirGuard(tmp.clone());

        let sans = vec!["127.0.0.1".to_string(), "localhost".to_string()];
        skymux_proto::generate_mtls_pki(&tmp, &sans).unwrap();
        let srv_tls = skymux_proto::build_server_tls_config(
            &tmp.join("ca.crt"),
            &tmp.join("relay.crt"),
            &tmp.join("relay.key"),
        )
        .unwrap();
        let cli_tls = skymux_proto::build_client_tls_config(
            &tmp.join("ca.crt"),
            &tmp.join("client.crt"),
            &tmp.join("client.key"),
        )
        .unwrap();
        let connector = TlsConnector::from(cli_tls);

        let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = probe.local_addr().unwrap();
        drop(probe);

        let cfg = RelayConfig {
            listen_addr: addr.to_string(),
            max_connections: 1,
            ..RelayConfig::default()
        };
        let srv = tokio::spawn(async move {
            let _ = run_relay(cfg, srv_tls).await;
        });

        // Wait for the relay listener to bind, then establish a full mTLS carrier.
        let deadline = Instant::now() + Duration::from_secs(3);
        let tcp1 = loop {
            match TcpStream::connect(addr).await {
                Ok(s) => break s,
                Err(e) if Instant::now() < deadline => {
                    let _ = e;
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
                Err(e) => panic!("mTLS relay failed to start listening: {e}"),
            }
        };
        let mut conn1 = tokio::time::timeout(
            Duration::from_secs(2),
            connector.connect(parse_server_name("127.0.0.1").unwrap(), tcp1),
        )
        .await
        .expect("first mTLS handshake should complete promptly")
        .unwrap();
        conn1.write_all(PROTO_MAGIC).await.unwrap();
        write_frame(&mut conn1, &Frame::ping(1, 100)).await.unwrap();
        conn1.flush().await.unwrap();
        let pong1 = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut conn1))
            .await
            .expect("first mTLS carrier should answer ping")
            .unwrap();
        assert_eq!(pong1.frame_type, FrameType::Pong);

        // Second concurrent connection must be dropped immediately because max_connections == 1.
        let mut conn2 = TcpStream::connect(addr).await.unwrap();
        let mut buf = [0u8; 64];
        let n = tokio::time::timeout(Duration::from_millis(500), conn2.read(&mut buf))
            .await
            .expect("excess mTLS connection should close promptly")
            .unwrap();
        assert_eq!(n, 0, "excess mTLS connection must be closed immediately");

        // Disconnect the first carrier so its semaphore permit is released.
        drop(conn1);

        // Confirm a failed handshake also releases its permit rather than leaking it.
        let failed_deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_tls_alert = false;
        while Instant::now() < failed_deadline {
            let mut bad = TcpStream::connect(addr).await.unwrap();
            let _ = bad.write_all(b"NOT_A_TLS_CLIENT_HELLO\r\n").await;
            let mut sink = Vec::new();
            let _ =
                tokio::time::timeout(Duration::from_millis(500), bad.read_to_end(&mut sink)).await;
            if !sink.is_empty() {
                saw_tls_alert = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            saw_tls_alert,
            "malformed handshake must acquire the released permit and receive a TLS alert"
        );

        // A fresh mTLS carrier must now succeed and answer Ping/Pong.
        let recover_deadline = Instant::now() + Duration::from_secs(3);
        let mut conn3 = loop {
            let tcp3 = TcpStream::connect(addr).await.unwrap();
            match tokio::time::timeout(
                Duration::from_secs(2),
                connector.connect(parse_server_name("127.0.0.1").unwrap(), tcp3),
            )
            .await
            {
                Ok(Ok(tls)) => break tls,
                _ if Instant::now() < recover_deadline => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Ok(Err(e)) => panic!("replacement mTLS handshake failed after permit release: {e}"),
                Err(_) => panic!("replacement mTLS handshake timed out after permit release"),
            }
        };
        conn3.write_all(PROTO_MAGIC).await.unwrap();
        write_frame(&mut conn3, &Frame::ping(2, 200)).await.unwrap();
        conn3.flush().await.unwrap();
        let pong3 = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut conn3))
            .await
            .expect("replacement mTLS carrier should answer ping")
            .unwrap();
        assert_eq!(pong3.frame_type, FrameType::Pong);

        drop(conn3);
        srv.abort();
    }

    #[tokio::test]
    async fn edge_workers_respect_end_to_end_deadline_and_reclaim_on_carrier_disconnect() {
        // Non-reading origin: accepts connections and holds sockets without reading,
        // causing large Edge writes to stall unless deadlines and carrier cancellation work.
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin.local_addr().unwrap();
        let held_sockets: Arc<Mutex<Vec<TcpStream>>> = Arc::new(Mutex::new(Vec::new()));
        let held_bg = held_sockets.clone();
        let origin_task = tokio::spawn(async move {
            while let Ok((sock, _)) = origin.accept().await {
                held_bg.lock().await.push(sock);
            }
        });

        let dns = Arc::new(DnsCache::new(60, 16));
        let edge_tls = build_edge_tls_config(None).unwrap();
        let active_interactive = Arc::new(AtomicUsize::new(0));

        // 1) End-to-end deadline must abort a write/read stalled on a non-reading origin.
        let deadline_cfg = Arc::new(RelayConfig {
            egress_policy: EgressPolicy {
                allow_loopback: true,
                allow_private: false,
                allowed_ports: None,
            },
            edge_request_timeout_secs: 1,
            ..RelayConfig::default()
        });
        let (hi_tx, mut hi_rx) = mpsc::channel(4);
        let big_req = EdgeRequest {
            method: "POST".to_string(),
            url: format!("http://{origin_addr}/stall"),
            headers: vec![],
            body: vec![b'Z'; 512 * 1024],
        };
        let payload = Bytes::from(serde_json::to_vec(&big_req).unwrap());
        tokio::time::timeout(
            Duration::from_secs(3),
            run_edge_request(
                1,
                payload.clone(),
                deadline_cfg,
                dns.clone(),
                edge_tls.clone(),
                hi_tx,
            ),
        )
        .await
        .expect("edge request must finish within end-to-end deadline");
        let timeout_frame = hi_rx.recv().await.unwrap();
        let timeout_body = String::from_utf8_lossy(&timeout_frame.payload);
        assert!(
            timeout_body.starts_with("HTTP/1.1 504 "),
            "expected 504 timeout from stalled origin, got: {timeout_body}"
        );
        held_sockets.lock().await.clear();

        // 2) Repeated disconnect/reconnect cycles must cancel & join Edge workers and close origin sockets.
        let cfg = Arc::new(RelayConfig {
            egress_policy: EgressPolicy {
                allow_loopback: true,
                allow_private: false,
                allowed_ports: None,
            },
            max_edge_requests_per_carrier: 2,
            edge_request_timeout_secs: 15,
            zero_knowledge: false,
            ..RelayConfig::default()
        });

        for round in 0..4u32 {
            let (mut client_io, server_io) = tokio::io::duplex(2 * 1024 * 1024);
            let carrier_task = tokio::spawn(handle_carrier(
                server_io,
                edge_tls.clone(),
                cfg.clone(),
                dns.clone(),
                active_interactive.clone(),
            ));

            client_io.write_all(PROTO_MAGIC).await.unwrap();
            write_frame(
                &mut client_io,
                &Frame::new(FrameType::EdgeReq, round * 10 + 1, payload.clone()),
            )
            .await
            .unwrap();
            write_frame(
                &mut client_io,
                &Frame::new(FrameType::EdgeReq, round * 10 + 2, payload.clone()),
            )
            .await
            .unwrap();
            client_io.flush().await.unwrap();

            // Wait until the non-reading origin has accepted both connections from this carrier.
            let wait_start = Instant::now();
            while held_sockets.lock().await.len() < 2 {
                assert!(
                    wait_start.elapsed() < Duration::from_secs(3),
                    "origin did not receive both Edge connections in round {round}"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }

            // Disconnect carrier; handle_carrier must abort & join both Edge workers promptly.
            drop(client_io);
            tokio::time::timeout(Duration::from_secs(2), carrier_task)
                .await
                .expect("carrier must cancel and join Edge workers promptly on disconnect")
                .unwrap()
                .ok();

            // Drain accepted origin sockets and confirm the relay closed every one of them (EOF).
            let sockets: Vec<TcpStream> = held_sockets.lock().await.drain(..).collect();
            assert_eq!(sockets.len(), 2);
            for mut sock in sockets {
                let mut sink = Vec::new();
                tokio::time::timeout(Duration::from_secs(2), sock.read_to_end(&mut sink))
                    .await
                    .expect("relay must close origin socket when Edge worker is cancelled")
                    .unwrap();
            }
        }

        origin_task.abort();
    }

    const STRONG_TEST_TOKEN: &str = "9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e7b0d5a3f";

    #[test]
    fn validate_auth_token_rejects_weak_tokens_and_accepts_strong_random_tokens() {
        // Too short
        assert!(validate_auth_token("").is_err());
        assert!(validate_auth_token("short-token").is_err());
        assert!(validate_auth_token("9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1").is_err()); // 31 chars

        // Trivial / low-entropy / sequential / placeholder
        assert!(validate_auth_token(&"a".repeat(40)).is_err());
        assert!(validate_auth_token(&"ab".repeat(20)).is_err());
        assert!(validate_auth_token("0123456789abcdefghijklmnopqrstuvwxyz").is_err());
        assert!(validate_auth_token("changeme-9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e").is_err());
        assert!(validate_auth_token("my-password-9f4c2a8b7e1d6f0a3c5e8b2d4a7f").is_err());
        assert!(validate_auth_token("9f4c2a8b7e1d6f0a 3c5e8b2d4a7f9c1e").is_err());
        assert!(validate_auth_token("9f4c2a8b7e1d6f0a\r\n3c5e8b2d4a7f9c1e").is_err());

        // Strong random tokens (hex & base64url)
        assert!(validate_auth_token(STRONG_TEST_TOKEN).is_ok());
        assert!(validate_auth_token("K7mN2pQ9xR4vW8zL3jF6hT1cB5yD0sA2gH9kM4nP").is_ok());
    }

    #[tokio::test]
    async fn ws_relay_fails_closed_on_weak_auth_token() {
        let cfg = RelayConfig {
            listen_addr: "127.0.0.1:0".to_string(),
            ..RelayConfig::default()
        };
        let err = run_ws_relay(cfg.clone(), "too-short".to_string())
            .await
            .expect_err("short token must fail closed");
        assert!(err.to_string().contains("too short"));

        let err2 = run_ws_relay(cfg, "a".repeat(48))
            .await
            .expect_err("trivial repeated token must fail closed");
        assert!(err2.to_string().contains("entropy"));
    }

    #[tokio::test]
    async fn zero_knowledge_default_blocks_edge_requests() {
        let cfg = Arc::new(RelayConfig::default());
        assert!(
            cfg.zero_knowledge,
            "RelayConfig::default must enable zero_knowledge"
        );
        assert_eq!(cfg.dns_cache_ttl_secs, 0);

        let (mut client_io, server_io) = tokio::io::duplex(64 * 1024);
        let dns = Arc::new(DnsCache::new(0, 16));
        let edge_tls = build_edge_tls_config(None).unwrap();
        let active_interactive = Arc::new(AtomicUsize::new(0));

        let carrier_task = tokio::spawn(async move {
            let _ = handle_carrier(server_io, edge_tls, cfg, dns, active_interactive).await;
        });

        client_io.write_all(PROTO_MAGIC).await.unwrap();
        let req = EdgeRequest {
            method: "GET".to_string(),
            url: "https://example.com/".to_string(),
            headers: vec![],
            body: vec![],
        };
        write_frame(
            &mut client_io,
            &Frame::new(
                FrameType::EdgeReq,
                42,
                Bytes::from(serde_json::to_vec(&req).unwrap()),
            ),
        )
        .await
        .unwrap();
        client_io.flush().await.unwrap();

        let resp = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut client_io))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resp.frame_type, FrameType::Rst);
        assert_eq!(resp.stream_id, 42);

        drop(client_io);
        carrier_task.abort();
    }

    #[tokio::test]
    async fn ws_relay_rate_limits_repeated_failed_auth_with_backoff() {
        let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = probe.local_addr().unwrap();
        drop(probe);

        let cfg = RelayConfig {
            listen_addr: addr.to_string(),
            auth_failure_threshold: 2,
            auth_backoff_base_ms: 400,
            auth_backoff_max_ms: 2_000,
            ..RelayConfig::default()
        };
        let srv = tokio::spawn(async move {
            let _ = run_ws_relay(cfg, STRONG_TEST_TOKEN.to_string()).await;
        });
        tokio::time::sleep(Duration::from_millis(80)).await;

        let bad_upgrade = format!(
            "GET /mux HTTP/1.1\r\n\
             Host: {addr}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\
             Authorization: Bearer wrong-token\r\n\r\n"
        );

        // First two failed handshakes receive HTTP 401 and trip the backoff threshold.
        for attempt in 0..2 {
            let mut s = TcpStream::connect(addr).await.unwrap();
            s.write_all(bad_upgrade.as_bytes()).await.unwrap();
            let mut resp = Vec::new();
            let _ = tokio::time::timeout(Duration::from_secs(2), s.read_to_end(&mut resp))
                .await
                .unwrap();
            let text = String::from_utf8_lossy(&resp);
            assert!(
                text.starts_with("HTTP/1.1 401"),
                "attempt {attempt} expected 401, got: {text}"
            );
        }

        // Third connection from the same IP during backoff must be dropped immediately (0 bytes / EOF).
        tokio::time::sleep(Duration::from_millis(30)).await;
        let mut blocked = TcpStream::connect(addr).await.unwrap();
        let _ = blocked.write_all(bad_upgrade.as_bytes()).await;
        let mut buf = Vec::new();
        let _ = tokio::time::timeout(Duration::from_millis(300), blocked.read_to_end(&mut buf))
            .await
            .expect("rate-limited IP must be dropped promptly");
        assert!(
            buf.is_empty(),
            "rate-limited IP should be dropped before HTTP response, got: {:?}",
            String::from_utf8_lossy(&buf)
        );

        // After the backoff window expires, the IP is allowed to attempt handshake again.
        tokio::time::sleep(Duration::from_millis(450)).await;
        let mut after_backoff = TcpStream::connect(addr).await.unwrap();
        after_backoff
            .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut health = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(2),
            after_backoff.read_to_end(&mut health),
        )
        .await
        .unwrap()
        .unwrap();
        let health_text = String::from_utf8_lossy(&health);
        assert!(
            health_text.starts_with("HTTP/1.1 200 OK"),
            "expected health response after backoff expiry, got: {health_text}"
        );
        assert!(health_text.contains("\"zero_knowledge\":true"));

        srv.abort();
    }

    #[tokio::test]
    async fn mtls_relay_rate_limits_repeated_failed_handshakes_with_backoff() {
        let tmp = std::env::temp_dir().join(format!(
            "skymux-relay-mtls-rl-{}",
            std::process::id() ^ 0x5a5a
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let sans = vec!["127.0.0.1".to_string(), "localhost".to_string()];
        skymux_proto::generate_mtls_pki(&tmp, &sans).unwrap();
        let srv_tls = skymux_proto::build_server_tls_config(
            &tmp.join("ca.crt"),
            &tmp.join("relay.crt"),
            &tmp.join("relay.key"),
        )
        .unwrap();

        let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = probe.local_addr().unwrap();
        drop(probe);

        let cfg = RelayConfig {
            listen_addr: addr.to_string(),
            auth_failure_threshold: 2,
            auth_backoff_base_ms: 500,
            auth_backoff_max_ms: 2_000,
            ..RelayConfig::default()
        };
        let srv = tokio::spawn(async move {
            let _ = run_relay(cfg, srv_tls).await;
        });
        tokio::time::sleep(Duration::from_millis(80)).await;

        // Send two bogus non-TLS payloads to trigger mTLS handshake failures.
        for _ in 0..2 {
            let mut s = TcpStream::connect(addr).await.unwrap();
            let _ = s.write_all(b"NOT_A_TLS_CLIENT_HELLO\r\n").await;
            let mut sink = Vec::new();
            let _ = tokio::time::timeout(Duration::from_secs(2), s.read_to_end(&mut sink)).await;
        }

        // Next connection during backoff is dropped immediately at accept (no TLS alert bytes).
        tokio::time::sleep(Duration::from_millis(30)).await;
        let mut blocked = TcpStream::connect(addr).await.unwrap();
        let mut buf = [0u8; 64];
        let n = tokio::time::timeout(Duration::from_millis(300), blocked.read(&mut buf))
            .await
            .expect("backoff-blocked mTLS peer must be closed promptly")
            .unwrap();
        assert_eq!(
            n, 0,
            "blocked peer must see immediate EOF without TLS alert"
        );

        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn carrier_evicts_idle_connection_and_reclaims_stream_tasks() {
        // Non-responding origin holds accepted stream sockets open until carrier eviction cancels them.
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin.local_addr().unwrap();
        let accepted = Arc::new(Mutex::new(Vec::<TcpStream>::new()));
        let accepted_bg = accepted.clone();
        let origin_task = tokio::spawn(async move {
            while let Ok((sock, _)) = origin.accept().await {
                accepted_bg.lock().await.push(sock);
            }
        });

        let (mut client_io, server_io) = tokio::io::duplex(64 * 1024);
        let cfg = Arc::new(RelayConfig {
            egress_policy: EgressPolicy {
                allow_loopback: true,
                allow_private: false,
                allowed_ports: None,
            },
            carrier_idle_timeout: Duration::from_millis(180),
            ..RelayConfig::default()
        });
        let dns = Arc::new(DnsCache::new(0, 16));
        let edge_tls = build_edge_tls_config(None).unwrap();
        let active_interactive = Arc::new(AtomicUsize::new(0));

        let carrier_task = tokio::spawn(handle_carrier(
            server_io,
            edge_tls,
            cfg,
            dns,
            active_interactive,
        ));

        client_io.write_all(PROTO_MAGIC).await.unwrap();
        write_frame(
            &mut client_io,
            &Frame::open(7, &origin_addr.ip().to_string(), origin_addr.port()),
        )
        .await
        .unwrap();
        client_io.flush().await.unwrap();

        let open_ok = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut client_io))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(open_ok.frame_type, FrameType::OpenOk);

        // Go completely silent; carrier must evict after carrier_idle_timeout.
        let res = tokio::time::timeout(Duration::from_secs(2), carrier_task)
            .await
            .expect("idle carrier must be evicted promptly")
            .unwrap();
        let err = res.expect_err("idle carrier should return eviction error");
        assert!(
            err.to_string().contains("idle read timeout"),
            "unexpected error: {err}"
        );

        // Origin socket opened by the stream task must be closed (EOF) once carrier is evicted.
        let mut socks: Vec<TcpStream> = accepted.lock().await.drain(..).collect();
        assert_eq!(socks.len(), 1);
        let mut sink = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), socks[0].read_to_end(&mut sink))
            .await
            .expect("stream task must close origin socket on carrier eviction")
            .unwrap();

        origin_task.abort();
    }

    #[tokio::test]
    async fn carrier_evicts_ping_and_frame_flooding_client() {
        // 1) Ping flood eviction
        let (mut client_io, server_io) = tokio::io::duplex(64 * 1024);
        let cfg = Arc::new(RelayConfig {
            max_pings_per_sec: 5,
            max_frames_per_sec: 100,
            carrier_idle_timeout: Duration::from_secs(5),
            ..RelayConfig::default()
        });
        let dns = Arc::new(DnsCache::new(0, 16));
        let edge_tls = build_edge_tls_config(None).unwrap();
        let active_interactive = Arc::new(AtomicUsize::new(0));

        let carrier_task = tokio::spawn(handle_carrier(
            server_io,
            edge_tls.clone(),
            cfg,
            dns.clone(),
            active_interactive.clone(),
        ));

        client_io.write_all(PROTO_MAGIC).await.unwrap();
        for seq in 0..10u64 {
            let _ = write_frame(&mut client_io, &Frame::ping(seq, seq)).await;
        }
        let _ = client_io.flush().await;

        let res = tokio::time::timeout(Duration::from_secs(2), carrier_task)
            .await
            .expect("ping-flooding carrier must be evicted promptly")
            .unwrap();
        let err = res.expect_err("ping flood should return eviction error");
        assert!(
            err.to_string().contains("ping flood"),
            "unexpected error: {err}"
        );

        // 2) Generic frame flood eviction
        let (mut client_io2, server_io2) = tokio::io::duplex(64 * 1024);
        let cfg2 = Arc::new(RelayConfig {
            max_pings_per_sec: 100,
            max_frames_per_sec: 8,
            carrier_idle_timeout: Duration::from_secs(5),
            ..RelayConfig::default()
        });
        let carrier_task2 = tokio::spawn(handle_carrier(
            server_io2,
            edge_tls,
            cfg2,
            dns,
            active_interactive,
        ));

        client_io2.write_all(PROTO_MAGIC).await.unwrap();
        for sid in 1..=15u32 {
            let _ = write_frame(
                &mut client_io2,
                &Frame::new(FrameType::Rst, sid, Bytes::new()),
            )
            .await;
        }
        let _ = client_io2.flush().await;

        let res2 = tokio::time::timeout(Duration::from_secs(2), carrier_task2)
            .await
            .expect("frame-flooding carrier must be evicted promptly")
            .unwrap();
        let err2 = res2.expect_err("frame flood should return eviction error");
        assert!(
            err2.to_string().contains("frame rate limit"),
            "unexpected error: {err2}"
        );
    }

    #[tokio::test]
    async fn carrier_evicts_stalled_non_reading_client_under_backpressure() {
        // Tiny duplex pipe so responses back up quickly when client stops reading.
        let (mut client_io, server_io) = tokio::io::duplex(4 * 1024);
        let cfg = Arc::new(RelayConfig {
            carrier_idle_timeout: Duration::from_millis(200),
            max_pings_per_sec: 0,
            max_frames_per_sec: 0,
            ..RelayConfig::default()
        });
        let dns = Arc::new(DnsCache::new(0, 16));
        let edge_tls = build_edge_tls_config(None).unwrap();
        let active_interactive = Arc::new(AtomicUsize::new(0));

        let carrier_task = tokio::spawn(handle_carrier(
            server_io,
            edge_tls,
            cfg,
            dns,
            active_interactive,
        ));

        // Client writes many large Ping payloads without ever reading Pong responses,
        // filling the writer's BufWriter, the duplex buffer, and hi_tx.
        let writer = tokio::spawn(async move {
            let _ = client_io.write_all(PROTO_MAGIC).await;
            let big_payload = Bytes::from(vec![0xAB; 4096]);
            for _ in 0..400 {
                if write_frame(
                    &mut client_io,
                    &Frame::new(FrameType::Ping, 0, big_payload.clone()),
                )
                .await
                .is_err()
                {
                    break;
                }
            }
            let _ = client_io.flush().await;
            // Hold client_io open without reading so carrier must evict via backpressure timeout.
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let res = tokio::time::timeout(Duration::from_secs(3), carrier_task)
            .await
            .expect("stalled non-reading client must be evicted under write backpressure")
            .unwrap();
        assert!(
            res.is_err(),
            "carrier should return an eviction error under write backpressure"
        );
        writer.abort();
    }

    #[tokio::test]
    async fn carrier_evicts_stalled_stream_when_origin_stops_reading() {
        // Origin accepts a TCP connection and never reads a byte.
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin.local_addr().unwrap();
        let accepted = Arc::new(Mutex::new(Vec::<TcpStream>::new()));
        let accepted_bg = accepted.clone();
        let origin_task = tokio::spawn(async move {
            while let Ok((sock, _)) = origin.accept().await {
                accepted_bg.lock().await.push(sock);
            }
        });

        let (mut client_io, server_io) = tokio::io::duplex(256 * 1024);
        let cfg = Arc::new(RelayConfig {
            egress_policy: EgressPolicy {
                allow_loopback: true,
                allow_private: false,
                allowed_ports: None,
            },
            carrier_idle_timeout: Duration::from_millis(250),
            max_frames_per_sec: 0,
            ..RelayConfig::default()
        });
        let dns = Arc::new(DnsCache::new(0, 16));
        let edge_tls = build_edge_tls_config(None).unwrap();
        let active_interactive = Arc::new(AtomicUsize::new(0));

        let carrier_task = tokio::spawn(handle_carrier(
            server_io,
            edge_tls,
            cfg,
            dns,
            active_interactive,
        ));

        client_io.write_all(PROTO_MAGIC).await.unwrap();
        write_frame(
            &mut client_io,
            &Frame::open(9, &origin_addr.ip().to_string(), origin_addr.port()),
        )
        .await
        .unwrap();
        client_io.flush().await.unwrap();

        let open_ok = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut client_io))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(open_ok.frame_type, FrameType::OpenOk);

        // Flood upstream Data frames until the origin's socket receive buffer and the
        // 64-slot upstream channel fill up; relay must evict the stalled stream with Rst
        // and abort the nested c2t pump without wedging the carrier.
        let (mut c_rd, mut c_wr) = tokio::io::split(client_io);
        let flood = tokio::spawn(async move {
            let chunk = Bytes::from(vec![0x5A; MAX_CHUNK_LEN]);
            for _ in 0..1024 {
                if write_frame(&mut c_wr, &Frame::new(FrameType::Data, 9, chunk.clone()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            let _ = c_wr.flush().await;
            c_wr
        });

        let rst = tokio::time::timeout(Duration::from_secs(4), read_frame(&mut c_rd))
            .await
            .expect("stalled upstream stream must produce Rst without wedging carrier")
            .unwrap();
        assert_eq!(rst.frame_type, FrameType::Rst);
        assert_eq!(rst.stream_id, 9);

        // Origin socket must see EOF promptly because nested c2t pump was aborted on stream eviction.
        let mut socks: Vec<TcpStream> = accepted.lock().await.drain(..).collect();
        assert_eq!(socks.len(), 1);
        let mut sink = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), socks[0].read_to_end(&mut sink))
            .await
            .expect("nested c2t pump must be aborted and close origin socket")
            .unwrap();

        flood.abort();
        drop(c_rd);
        let _ = tokio::time::timeout(Duration::from_secs(2), carrier_task).await;
        origin_task.abort();
    }

    #[test]
    fn relay_config_effective_limits_clamp_zero_and_oversized_values() {
        let defaults = RelayConfig::default();
        assert_eq!(
            defaults.effective_max_connections(),
            DEFAULT_MAX_CONNECTIONS
        );
        assert_eq!(
            defaults.effective_max_edge_requests_per_carrier(),
            DEFAULT_MAX_EDGE_REQUESTS_PER_CARRIER
        );
        assert_eq!(
            defaults.effective_max_edge_response_bytes(),
            DEFAULT_MAX_EDGE_RESPONSE_BYTES
        );
        assert_eq!(
            defaults.effective_dns_cache_max_entries(),
            DEFAULT_DNS_CACHE_MAX_ENTRIES
        );

        let zeroed = RelayConfig {
            max_connections: 0,
            max_edge_requests_per_carrier: 0,
            max_edge_response_bytes: 0,
            dns_cache_max_entries: 0,
            ..RelayConfig::default()
        };
        assert_eq!(zeroed.effective_max_connections(), 1);
        assert_eq!(zeroed.effective_max_edge_requests_per_carrier(), 1);
        assert_eq!(zeroed.effective_max_edge_response_bytes(), 1);
        assert_eq!(zeroed.effective_dns_cache_max_entries(), 0);

        let oversized = RelayConfig {
            max_connections: usize::MAX,
            max_edge_requests_per_carrier: usize::MAX,
            max_edge_response_bytes: usize::MAX,
            dns_cache_max_entries: usize::MAX,
            ..RelayConfig::default()
        };
        assert_eq!(
            oversized.effective_max_connections(),
            MAX_ALLOWED_CONNECTIONS
        );
        assert_eq!(
            oversized.effective_max_edge_requests_per_carrier(),
            MAX_ALLOWED_EDGE_REQUESTS_PER_CARRIER
        );
        assert_eq!(
            oversized.effective_max_edge_response_bytes(),
            MAX_ALLOWED_EDGE_RESPONSE_BYTES
        );
        assert_eq!(
            oversized.effective_dns_cache_max_entries(),
            MAX_ALLOWED_DNS_CACHE_ENTRIES
        );
    }

    #[tokio::test]
    async fn pairing_code_store_enforces_one_time_use_and_attempt_cap() {
        let store = PairingCodeStore::new();
        let (raw, formatted, ttl) = store.issue().await.unwrap();
        assert_eq!(raw.len(), 6);
        assert_eq!(formatted.len(), 7);
        assert_eq!(ttl, PAIR_CODE_TTL_SECS);

        // Wrong code fails without consuming valid code (under cap).
        assert!(!store.claim("000000").await);
        // Valid formatted code succeeds once.
        assert!(store.claim(&formatted).await);
        // Second claim with same code is rejected (one-time use).
        assert!(!store.claim(&raw).await);

        // Exceeding max failed attempts invalidates active codes.
        let (raw2, _, _) = store.issue().await.unwrap();
        for _ in 0..PAIR_CODE_MAX_FAILED_ATTEMPTS {
            assert!(!store.claim("invalid").await);
        }
        assert!(!store.claim(&raw2).await);
    }

    #[tokio::test]
    async fn debug_report_store_scrubs_secrets_and_stores_latest() {
        let store = DebugReportStore::new();
        let peer: IpAddr = "127.0.0.1".parse().unwrap();
        let mut payload = serde_json::json!({
            "app_version": "0.6.3",
            "mode": "direct",
            "auth_token": "should-never-survive",
            "note": "Authorization: Bearer supersecret123456"
        });
        scrub_debug_json(&mut payload);
        assert_eq!(payload["auth_token"], "[REDACTED]");
        assert_eq!(payload["note"], "[REDACTED-BEARER]");

        let id = store.submit(peer, payload).await.expect("first submit");
        assert!(id.starts_with("BUG-"));
        let latest = store.latest().await.expect("latest report");
        assert_eq!(latest.report_id, id);
        assert_eq!(latest.payload["app_version"], "0.6.3");
        assert_eq!(store.list().await.len(), 1);
    }
}
