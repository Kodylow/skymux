pub mod direct;

use anyhow::{anyhow, Result};
use base64::engine::general_purpose::{STANDARD as B64_STANDARD, URL_SAFE_NO_PAD as B64_URL};
use base64::Engine as _;
use bytes::Bytes;
use ring::rand::{SecureRandom, SystemRandom};
use rustls::ServerConfig;
use serde::Serialize;
use skymux_core::{
    scrub_endpoint_identifiers, AbProbeModeStats, AbProbeRun, CarrierPool, MuxStream, StreamEvent,
};
use skymux_proto::{EdgeRequest, EgressPolicy, MAX_CHUNK_LEN};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{RwLock, Semaphore};
use tokio_rustls::TlsAcceptor;
use tracing::{debug, info, warn};
use zeroize::Zeroize;

const FLIGHT_DECK_HTML: &str = include_str!("flight_deck.html");
pub const DEFAULT_PROBE_URL: &str = "http://1.1.1.1/cdn-cgi/trace";
pub const MAX_PROBE_ROUNDS: usize = 5;
pub const MAX_PROBE_REDIRECTS: usize = 5;
pub const MAX_PROBE_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
pub const DEFAULT_MAX_CONCURRENT_PROBES: usize = 1;
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_CONTROL_MAX_CONCURRENT_CONNS: usize = 64;
pub const DEFAULT_CONTROL_RATE_LIMIT_MAX_REQUESTS: usize = 60;
pub const DEFAULT_CONTROL_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(10);
pub const DEFAULT_CONTROL_HEADER_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_CONTROL_HEADER_BYTES: usize = 8192;
const MAX_CONTROL_RATE_LIMIT_TRACKED_IPS: usize = 4096;
const MAX_PROXY_HEADER_LINE_BYTES: usize = 8 * 1024;
const MAX_PROXY_HEADER_COUNT: usize = 100;
const PROXY_HEADER_LINE_TIMEOUT: Duration = Duration::from_secs(10);

struct CachedResponse {
    raw_http: Bytes,
    fresh_until: Instant,
    stale_until: Instant,
}

struct EdgeCache {
    entries: RwLock<HashMap<String, CachedResponse>>,
    max_entries: usize,
}

impl EdgeCache {
    fn new(max_entries: usize) -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
            max_entries,
        }
    }

    async fn get(&self, key: &str) -> Option<(Bytes, bool)> {
        let now = Instant::now();
        let map = self.entries.read().await;
        let entry = map.get(key)?;
        if now <= entry.fresh_until {
            Some((entry.raw_http.clone(), false)) // fresh hit
        } else if now <= entry.stale_until {
            Some((entry.raw_http.clone(), true)) // stale-while-revalidate hit
        } else {
            None
        }
    }

    async fn insert(&self, key: String, raw_http: Bytes, max_age_secs: u64) {
        let now = Instant::now();
        let fresh = Duration::from_secs(max_age_secs);
        let stale = Duration::from_secs(max_age_secs.saturating_mul(2).max(30));
        let mut map = self.entries.write().await;
        if map.len() >= self.max_entries {
            map.retain(|_, v| now <= v.stale_until);
            if map.len() >= self.max_entries {
                if let Some(first_key) = map.keys().next().cloned() {
                    map.remove(&first_key);
                }
            }
        }
        map.insert(
            key,
            CachedResponse {
                raw_http,
                fresh_until: now + fresh,
                stale_until: now + stale,
            },
        );
    }
}

/// Parse RFC 9111 Cache-Control from raw HTTP/1.1 response bytes.
/// Returns Some(max_age_secs) only for cacheable 200 OK responses without no-store/private.
fn parse_cacheable_max_age(raw_http: &[u8]) -> Option<u64> {
    let header_end = raw_http
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(raw_http.len().min(4096));
    let head = std::str::from_utf8(&raw_http[..header_end]).ok()?;
    let mut lines = head.lines();
    let status_line = lines.next()?;
    if !status_line.contains(" 200 ") {
        return None;
    }
    let mut max_age: Option<u64> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("cache-control") {
                let lower = v.to_ascii_lowercase();
                if lower.contains("no-store")
                    || lower.contains("private")
                    || lower.contains("no-cache")
                {
                    return None;
                }
                for part in lower.split(',') {
                    let p = part.trim();
                    if let Some(secs_str) = p.strip_prefix("max-age=") {
                        if let Ok(secs) = secs_str.trim().parse::<u64>() {
                            if secs > 0 {
                                max_age = Some(secs.min(86400));
                            }
                        }
                    }
                }
            }
        }
    }
    max_age
}

/// Username/password credentials protecting SOCKS5 (RFC 1929), HTTP CONNECT (`Proxy-Authorization: Basic`),
/// and 1-RTT Edge proxy listeners. Required whenever any proxy listener binds to a non-loopback address.
#[derive(Clone, PartialEq, Eq)]
pub struct ProxyAuth {
    pub username: String,
    pub password: String,
}

impl std::fmt::Debug for ProxyAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyAuth")
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .finish()
    }
}

impl Drop for ProxyAuth {
    fn drop(&mut self) {
        self.password.zeroize();
    }
}

impl ProxyAuth {
    /// Construct and validate proxy credentials.
    ///
    /// Both username and password must be 1..=255 bytes (RFC 1929 length limit) and free of
    /// ASCII control characters. Username must not contain `:` (HTTP Basic separator).
    pub fn new(username: impl Into<String>, password: impl Into<String>) -> Result<Self> {
        let auth = Self {
            username: username.into(),
            password: password.into(),
        };
        auth.validate()?;
        Ok(auth)
    }

    /// Parse a `username:password` credential string.
    pub fn parse_colon_pair(raw: &str) -> Result<Self> {
        let trimmed = raw.trim_end_matches(['\r', '\n']);
        let (user, pass) = trimmed
            .split_once(':')
            .ok_or_else(|| anyhow!("proxy auth must be formatted as username:password"))?;
        Self::new(user, pass)
    }

    /// Generate a high-entropy per-session credential (192 bits of OS CSPRNG randomness).
    pub fn generate_session() -> Result<Self> {
        let rng = SystemRandom::new();
        let mut bytes = [0u8; 24];
        rng.fill(&mut bytes)
            .map_err(|_| anyhow!("OS CSPRNG failed generating session proxy password"))?;
        let password = B64_URL.encode(bytes);
        bytes.zeroize();
        Self::new("skymux", password)
    }

    /// Validate credential invariants (RFC 1929 & HTTP Basic compatibility).
    pub fn validate(&self) -> Result<()> {
        if self.username.is_empty() || self.username.len() > 255 {
            return Err(anyhow!(
                "proxy auth username must be between 1 and 255 bytes"
            ));
        }
        if self.username.contains(':') {
            return Err(anyhow!("proxy auth username must not contain ':'"));
        }
        if self.username.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(anyhow!(
                "proxy auth username must not contain control characters"
            ));
        }
        if self.password.is_empty() || self.password.len() > 255 {
            return Err(anyhow!(
                "proxy auth password must be between 1 and 255 bytes"
            ));
        }
        if self.password.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(anyhow!(
                "proxy auth password must not contain control characters"
            ));
        }
        Ok(())
    }

    /// Constant-time check against raw username and password bytes.
    pub fn verify_bytes(&self, username: &[u8], password: &[u8]) -> bool {
        let user_ok = constant_time_eq(username, self.username.as_bytes());
        let pass_ok = constant_time_eq(password, self.password.as_bytes());
        user_ok & pass_ok
    }

    /// Verify HTTP `Proxy-Authorization: Basic <base64(user:pass)>` from raw header lines.
    /// Rejects missing, malformed, non-Basic, or duplicate `Proxy-Authorization` headers.
    pub fn verify_http_proxy_authorization(&self, raw_headers: &[String]) -> bool {
        let mut found: Option<&str> = None;
        for line in raw_headers {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("proxy-authorization") {
                    if found.is_some() {
                        // Reject duplicate Proxy-Authorization headers to avoid smuggling ambiguity.
                        return false;
                    }
                    found = Some(v.trim());
                }
            }
        }
        let Some(val) = found else {
            return false;
        };
        let Some((scheme, encoded)) = val.split_once(|c: char| c.is_ascii_whitespace()) else {
            return false;
        };
        if !scheme.eq_ignore_ascii_case("basic") {
            return false;
        }
        let encoded = encoded.trim();
        if encoded.is_empty() || encoded.len() > 1024 {
            return false;
        }
        let Ok(mut decoded) = B64_STANDARD.decode(encoded.as_bytes()) else {
            return false;
        };
        let valid = match decoded.iter().position(|&b| b == b':') {
            Some(idx) => self.verify_bytes(&decoded[..idx], &decoded[idx + 1..]),
            None => false,
        };
        decoded.zeroize();
        valid
    }

    /// Encode an HTTP `Basic <base64>` header value for internal loopback probes.
    fn basic_auth_header_value(&self) -> String {
        let mut raw = format!("{}:{}", self.username, self.password);
        let encoded = B64_STANDARD.encode(raw.as_bytes());
        raw.zeroize();
        format!("Basic {encoded}")
    }
}

#[derive(Debug, Clone)]
pub struct ClientListenConfig {
    pub socks_listen: String,
    pub http_listen: String,
    pub accel_listen: Option<String>,
    pub control_listen: Option<String>,
    /// Optional username/password credentials protecting SOCKS5 (RFC 1929), HTTP CONNECT,
    /// and 1-RTT Edge proxy listeners. Required whenever any proxy listener binds to a
    /// non-loopback address.
    pub proxy_auth: Option<ProxyAuth>,
    /// Cabin Hub LAN sharing mode (`--lan-share`). When enabled (or when any proxy listener
    /// binds to a non-loopback address), authenticated `/status` responses advertise LAN
    /// sharing metadata and the Flight Deck displays peer setup instructions and credentials.
    pub lan_share: bool,
    /// Optional explicit LAN IPv4 candidate list for Flight Deck sharing metadata.
    /// When `None` (default), SkyMux auto-detects active non-loopback LAN IPv4 addresses
    /// when LAN sharing is enabled. When `Some(ips)`, only usable non-loopback IPv4
    /// addresses from the list are advertised (`Some(vec![])` disables auto-detection).
    pub lan_share_ips_override: Option<Vec<Ipv4Addr>>,
    /// Optional bearer token protecting sensitive control routes (`/status`, `/metrics`,
    /// `/diagnostics/bundle`, `/diagnostics/probe`, `/lan-share/credentials`). Required whenever
    /// `control_listen` binds to a non-loopback address.
    pub control_auth_token: Option<String>,
    /// Optional TLS server configuration for HTTPS on the control listener.
    /// Required whenever `control_listen` binds to a non-loopback address unless
    /// `allow_insecure_control_http` is explicitly enabled (e.g. behind a TLS reverse proxy).
    pub control_tls: Option<Arc<ServerConfig>>,
    /// Explicitly allow serving plaintext HTTP on a non-loopback `control_listen` address
    /// (for example when fronted by a TLS-terminating reverse proxy). Defaults to `false`.
    pub allow_insecure_control_http: bool,
    /// Egress policy applied to both direct and tunneled diagnostic probe destinations
    /// (including DNS-resolved addresses and HTTP redirects). Defaults to default-deny
    /// for loopback, private IPv4/IPv6, CGNAT, and link-local/metadata ranges.
    pub probe_egress_policy: EgressPolicy,
    /// Maximum number of concurrent `/diagnostics/probe` executions allowed.
    pub max_concurrent_probes: usize,
    /// Total end-to-end deadline for a single `/diagnostics/probe` execution (covering DNS,
    /// connects, handshakes, redirects, and response reads).
    pub probe_timeout: Duration,
    /// Maximum number of concurrent connections accepted by the control server (enforced before TLS).
    pub control_max_concurrent_connections: usize,
    /// Maximum number of control HTTP requests allowed per client IP within `control_rate_limit_window`.
    pub control_rate_limit_max_requests: usize,
    /// Window length for per-IP control server rate limiting.
    pub control_rate_limit_window: Duration,
    /// Total deadline for reading all control HTTP request headers (protects against trickling Slowloris).
    pub control_header_timeout: Duration,
}

impl Default for ClientListenConfig {
    fn default() -> Self {
        Self {
            socks_listen: "127.0.0.1:1080".to_string(),
            http_listen: "127.0.0.1:8080".to_string(),
            accel_listen: Some("127.0.0.1:8081".to_string()),
            control_listen: Some("127.0.0.1:19840".to_string()),
            proxy_auth: None,
            lan_share: false,
            lan_share_ips_override: None,
            control_auth_token: None,
            control_tls: None,
            allow_insecure_control_http: false,
            probe_egress_policy: EgressPolicy::default(),
            max_concurrent_probes: DEFAULT_MAX_CONCURRENT_PROBES,
            probe_timeout: DEFAULT_PROBE_TIMEOUT,
            control_max_concurrent_connections: DEFAULT_CONTROL_MAX_CONCURRENT_CONNS,
            control_rate_limit_max_requests: DEFAULT_CONTROL_RATE_LIMIT_MAX_REQUESTS,
            control_rate_limit_window: DEFAULT_CONTROL_RATE_LIMIT_WINDOW,
            control_header_timeout: DEFAULT_CONTROL_HEADER_TIMEOUT,
        }
    }
}

fn normalize_peer_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        IpAddr::V4(v4) => IpAddr::V4(v4),
    }
}

struct ControlRateLimiter {
    max_requests: usize,
    window: Duration,
    buckets: Mutex<HashMap<IpAddr, (Instant, usize)>>,
}

impl ControlRateLimiter {
    fn new(max_requests: usize, window: Duration) -> Self {
        Self {
            max_requests: max_requests.max(1),
            window: if window.is_zero() {
                Duration::from_secs(1)
            } else {
                window
            },
            buckets: Mutex::new(HashMap::new()),
        }
    }

    /// Checks whether `peer_ip` is currently over its rate limit without consuming a token.
    fn is_currently_limited(&self, peer_ip: IpAddr) -> bool {
        let key = normalize_peer_ip(peer_ip);
        let now = Instant::now();
        let map = match self.buckets.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some((start, count)) = map.get(&key) {
            now.saturating_duration_since(*start) < self.window && *count >= self.max_requests
        } else {
            false
        }
    }

    /// Records a request from `peer_ip`, returning `Err(retry_after_secs)` if rate-limited.
    fn check_and_record(&self, peer_ip: IpAddr) -> std::result::Result<(), u64> {
        let key = normalize_peer_ip(peer_ip);
        let now = Instant::now();
        let mut map = match self.buckets.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };

        if map.len() >= MAX_CONTROL_RATE_LIMIT_TRACKED_IPS && !map.contains_key(&key) {
            map.retain(|_, (start, _)| now.saturating_duration_since(*start) < self.window);
            if map.len() >= MAX_CONTROL_RATE_LIMIT_TRACKED_IPS {
                return Err(self.window.as_secs().max(1));
            }
        }

        let entry = map.entry(key).or_insert((now, 0));
        let elapsed = now.saturating_duration_since(entry.0);
        if elapsed >= self.window {
            entry.0 = now;
            entry.1 = 1;
            return Ok(());
        }
        if entry.1 >= self.max_requests {
            let remaining = self.window.saturating_sub(elapsed);
            return Err(remaining.as_secs().max(1));
        }
        entry.1 += 1;
        Ok(())
    }
}

#[derive(Clone)]
struct ControlServerState {
    pool: Arc<CarrierPool>,
    bound_addr: SocketAddr,
    socks_proxy_port: u16,
    http_proxy_port: u16,
    accel_proxy_port: Option<u16>,
    socks_addr: String,
    accel_addr: Option<String>,
    proxy_bound_ips: Vec<IpAddr>,
    lan_share_enabled: bool,
    lan_share_ips_override: Option<Vec<Ipv4Addr>>,
    proxy_auth: Option<Arc<ProxyAuth>>,
    auth_token: Option<Arc<String>>,
    probe_egress_policy: Arc<EgressPolicy>,
    probe_semaphore: Arc<Semaphore>,
    probe_timeout: Duration,
    rate_limiter: Arc<ControlRateLimiter>,
    header_timeout: Duration,
}

#[derive(Debug, Clone, Serialize)]
struct LanShareStatus {
    enabled: bool,
    proxy_auth_enabled: bool,
    socks_port: u16,
    http_port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    accel_port: Option<u16>,
    lan_ips: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct StatusResponse {
    #[serde(flatten)]
    metrics: skymux_core::PoolMetrics,
    lan_share: LanShareStatus,
}

#[derive(Serialize)]
struct LanShareCredentialsResponse<'a> {
    enabled: bool,
    proxy_auth_enabled: bool,
    socks_port: u16,
    http_port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    accel_port: Option<u16>,
    lan_ips: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    username: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    password: Option<&'a str>,
}

/// Returns `true` if `ip` is a usable non-loopback LAN IPv4 candidate for peer proxy sharing.
fn is_usable_lan_ipv4(ip: Ipv4Addr) -> bool {
    !ip.is_loopback()
        && !ip.is_unspecified()
        && !ip.is_broadcast()
        && !ip.is_multicast()
        && !ip.is_link_local()
}

/// Priority bucket for ordering LAN IPv4 candidates (lower = preferred):
/// 0: RFC 1918 private LAN (`192.168.0.0/16`, `10.0.0.0/8`, `172.16.0.0/12`)
/// 1: CGNAT / shared address space (`100.64.0.0/10`)
/// 2: Other routable unicast IPv4 addresses
fn lan_ipv4_priority(ip: Ipv4Addr) -> u8 {
    let octets = ip.octets();
    if ip.is_private() {
        0
    } else if octets[0] == 100 && (octets[1] & 0b1100_0000) == 64 {
        1
    } else {
        2
    }
}

/// Filter, rank, and deduplicate LAN IPv4 candidates.
///
/// Order of preference:
/// 1. Explicitly bound non-loopback IPv4 listener addresses (in order)
/// 2. Active outbound route source IPv4 addresses (in order)
/// 3. Remaining UP non-loopback IPv4 interface addresses sorted by RFC 1918 > CGNAT > other unicast
fn select_lan_ipv4_candidates(
    bound_ips: &[IpAddr],
    route_ips: &[Ipv4Addr],
    interface_ips: &[Ipv4Addr],
) -> Vec<String> {
    let mut selected: Vec<Ipv4Addr> = Vec::new();
    let mut push_unique = |ip: Ipv4Addr| {
        if is_usable_lan_ipv4(ip) && !selected.contains(&ip) {
            selected.push(ip);
        }
    };

    for &ip in bound_ips {
        match ip {
            IpAddr::V4(v4) => push_unique(v4),
            IpAddr::V6(v6) => {
                if let Some(v4) = v6.to_ipv4_mapped() {
                    push_unique(v4);
                }
            }
        }
    }

    for &ip in route_ips {
        push_unique(ip);
    }

    let mut ranked_ifaces: Vec<Ipv4Addr> = interface_ips
        .iter()
        .copied()
        .filter(|&ip| is_usable_lan_ipv4(ip))
        .collect();
    ranked_ifaces.sort_by_key(|&ip| (lan_ipv4_priority(ip), ip));
    for ip in ranked_ifaces {
        push_unique(ip);
    }

    selected.into_iter().map(|ip| ip.to_string()).collect()
}

fn probe_outbound_ipv4_routes() -> Vec<Ipv4Addr> {
    // UDP connect() queries the OS routing table without sending any packet on the wire.
    const PROBE_TARGETS: &[&str] = &[
        "1.1.1.1:80",
        "192.0.2.1:80",
        "10.255.255.254:80",
        "192.168.255.254:80",
    ];
    let mut found = Vec::new();
    for target in PROBE_TARGETS {
        if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0") {
            if sock.connect(target).is_ok() {
                if let Ok(SocketAddr::V4(local)) = sock.local_addr() {
                    let ip = *local.ip();
                    if is_usable_lan_ipv4(ip) && !found.contains(&ip) {
                        found.push(ip);
                    }
                }
            }
        }
    }
    found
}

#[cfg(unix)]
fn enumerate_host_ipv4_interfaces() -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `getifaddrs` writes a valid linked-list head pointer to `ifap` on
    // success (return value 0), which we free via `freeifaddrs` before returning.
    if unsafe { libc::getifaddrs(&mut ifap) } != 0 || ifap.is_null() {
        return out;
    }
    let mut cur = ifap;
    while !cur.is_null() {
        // SAFETY: `cur` is a non-null node in the linked list allocated by `getifaddrs`.
        let ifa = unsafe { &*cur };
        let flags = ifa.ifa_flags;
        let is_up = (flags & (libc::IFF_UP as libc::c_uint)) != 0;
        let is_loopback = (flags & (libc::IFF_LOOPBACK as libc::c_uint)) != 0;
        if is_up && !is_loopback && !ifa.ifa_addr.is_null() {
            // SAFETY: `ifa_addr` is non-null and its `sa_family` field is valid to inspect.
            let family = unsafe { libc::c_int::from((*ifa.ifa_addr).sa_family) };
            if family == libc::AF_INET {
                // SAFETY: `sa_family == AF_INET` guarantees `ifa_addr` points to a `sockaddr_in`.
                let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
                let ip = Ipv4Addr::from(sin.sin_addr.s_addr.to_ne_bytes());
                out.push(ip);
            }
        }
        cur = ifa.ifa_next;
    }
    // SAFETY: `ifap` was returned by `getifaddrs` and has not been freed yet.
    unsafe { libc::freeifaddrs(ifap) };
    out
}

#[cfg(not(unix))]
fn enumerate_host_ipv4_interfaces() -> Vec<Ipv4Addr> {
    Vec::new()
}

/// Detect active non-loopback LAN IPv4 address candidates for peer proxy sharing.
pub fn detect_lan_ipv4_candidates(bound_ips: &[IpAddr]) -> Vec<String> {
    let route_ips = probe_outbound_ipv4_routes();
    let iface_ips = enumerate_host_ipv4_interfaces();
    select_lan_ipv4_candidates(bound_ips, &route_ips, &iface_ips)
}

fn resolve_lan_share_ips(state: &ControlServerState) -> Vec<String> {
    if !state.lan_share_enabled {
        return Vec::new();
    }
    match &state.lan_share_ips_override {
        Some(override_ips) => select_lan_ipv4_candidates(&[], override_ips, &[]),
        None => detect_lan_ipv4_candidates(&state.proxy_bound_ips),
    }
}

pub async fn run_client_listeners(pool: Arc<CarrierPool>, cfg: ClientListenConfig) -> Result<()> {
    if cfg.max_concurrent_probes == 0 {
        return Err(anyhow!("max_concurrent_probes must be at least 1"));
    }
    if cfg.probe_timeout.is_zero() {
        return Err(anyhow!("probe_timeout must be greater than zero"));
    }
    if cfg.control_max_concurrent_connections == 0 {
        return Err(anyhow!(
            "control_max_concurrent_connections must be at least 1"
        ));
    }
    if cfg.control_rate_limit_max_requests == 0 {
        return Err(anyhow!(
            "control_rate_limit_max_requests must be at least 1"
        ));
    }
    if cfg.control_rate_limit_window.is_zero() {
        return Err(anyhow!(
            "control_rate_limit_window must be greater than zero"
        ));
    }
    if cfg.control_header_timeout.is_zero() {
        return Err(anyhow!("control_header_timeout must be greater than zero"));
    }
    let proxy_auth = match cfg.proxy_auth {
        Some(auth) => {
            auth.validate()?;
            Some(Arc::new(auth))
        }
        None => None,
    };
    let auth_token = match cfg.control_auth_token {
        Some(tok) => {
            if tok.trim().is_empty() {
                return Err(anyhow!("control_auth_token must not be empty"));
            }
            Some(Arc::new(tok))
        }
        None => None,
    };

    // Validate control listener security before binding proxy ports so misconfigured
    // public control binds fail fast without opening any sockets.
    let ctrl_tls_enabled = cfg.control_tls.is_some();
    let ctrl_tls_acceptor = cfg.control_tls.map(TlsAcceptor::from);
    let ctrl_listener = if let Some(ref ctrl_addr) = cfg.control_listen {
        let listener = TcpListener::bind(ctrl_addr).await?;
        let bound_addr = listener.local_addr()?;
        if !is_loopback_ip(bound_addr.ip()) {
            if auth_token.is_none() {
                return Err(anyhow!(
                    "refusing to bind control server on non-loopback address {bound_addr} without control_auth_token"
                ));
            }
            if !ctrl_tls_enabled {
                if !cfg.allow_insecure_control_http {
                    return Err(anyhow!(
                        "refusing to bind plaintext HTTP control server on non-loopback address {bound_addr} without control_tls (configure --control-tls-cert/--control-tls-key, or pass --allow-insecure-control-http when behind a TLS reverse proxy)"
                    ));
                }
                warn!(
                    control = %bound_addr,
                    "binding plaintext HTTP control server on non-loopback address with allow_insecure_control_http=true; ensure a TLS reverse proxy protects Bearer tokens in transit"
                );
            }
        }
        Some((listener, bound_addr))
    } else {
        None
    };
    let socks_listener = TcpListener::bind(&cfg.socks_listen).await?;
    let socks_bound = socks_listener.local_addr()?;
    if !is_loopback_ip(socks_bound.ip()) && proxy_auth.is_none() {
        return Err(anyhow!(
            "refusing to bind SOCKS5 proxy on non-loopback address {socks_bound} without proxy_auth"
        ));
    }
    let http_listener = TcpListener::bind(&cfg.http_listen).await?;
    let http_bound = http_listener.local_addr()?;
    if !is_loopback_ip(http_bound.ip()) && proxy_auth.is_none() {
        return Err(anyhow!(
            "refusing to bind HTTP CONNECT proxy on non-loopback address {http_bound} without proxy_auth"
        ));
    }
    let accel_listener = if let Some(ref accel_addr) = cfg.accel_listen {
        let listener = TcpListener::bind(accel_addr).await?;
        let bound = listener.local_addr()?;
        if !is_loopback_ip(bound.ip()) && proxy_auth.is_none() {
            return Err(anyhow!(
                "refusing to bind 1-RTT Edge proxy on non-loopback address {bound} without proxy_auth"
            ));
        }
        Some((listener, bound))
    } else {
        None
    };

    let socks_bound_addr = socks_bound.to_string();
    let socks_proxy_port = socks_bound.port();
    let http_proxy_port = http_bound.port();
    let accel_bound_ip = accel_listener.as_ref().map(|(_, b)| b.ip());
    let accel_proxy_port = accel_listener.as_ref().map(|(_, b)| b.port());
    let mut proxy_bound_ips = vec![socks_bound.ip(), http_bound.ip()];
    if let Some(ip) = accel_bound_ip {
        proxy_bound_ips.push(ip);
    }
    let lan_share_enabled = cfg.lan_share
        || !is_loopback_ip(socks_bound.ip())
        || !is_loopback_ip(http_bound.ip())
        || accel_bound_ip.is_some_and(|ip| !is_loopback_ip(ip));
    let edge_cache = Arc::new(EdgeCache::new(512));

    info!(
        socks = %cfg.socks_listen,
        http = %cfg.http_listen,
        accel = ?cfg.accel_listen,
        control = ?cfg.control_listen,
        proxy_auth = proxy_auth.is_some(),
        control_auth = auth_token.is_some(),
        control_tls = ctrl_tls_enabled,
        "skymux client listeners ready"
    );

    let p_socks = pool.clone();
    let auth_socks = proxy_auth.clone();
    let socks_task = tokio::spawn(async move {
        loop {
            match socks_listener.accept().await {
                Ok((stream, _)) => {
                    let _ = stream.set_nodelay(true);
                    let p = p_socks.clone();
                    let a = auth_socks.clone();
                    tokio::spawn(async move {
                        if let Err(e) = handle_socks5(stream, p, a).await {
                            debug!(error = %e, "socks5 session ended");
                        }
                    });
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
    });

    let p_http = pool.clone();
    let auth_http = proxy_auth.clone();
    let http_task = tokio::spawn(async move {
        loop {
            match http_listener.accept().await {
                Ok((stream, _)) => {
                    let _ = stream.set_nodelay(true);
                    let p = p_http.clone();
                    let a = auth_http.clone();
                    tokio::spawn(async move {
                        if let Err(e) = handle_http(stream, p, a).await {
                            debug!(error = %e, "http proxy session ended");
                        }
                    });
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
    });

    let (accel_bound_addr, _accel_task) = if let Some((accel_listener, bound)) = accel_listener {
        let p_accel = pool.clone();
        let c_accel = edge_cache.clone();
        let auth_accel = proxy_auth.clone();
        let task = tokio::spawn(async move {
            loop {
                match accel_listener.accept().await {
                    Ok((stream, _)) => {
                        let _ = stream.set_nodelay(true);
                        let p = p_accel.clone();
                        let c = c_accel.clone();
                        let a = auth_accel.clone();
                        tokio::spawn(async move {
                            if let Err(e) = handle_accel_edge(stream, p, c, a).await {
                                debug!(error = %e, "1-RTT edge session ended");
                            }
                        });
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                }
            }
        });
        (Some(bound.to_string()), Some(task))
    } else {
        (None, None)
    };

    let control_task = if let Some((ctrl_listener, ctrl_bound_addr)) = ctrl_listener {
        let ctrl_rate_limiter = Arc::new(ControlRateLimiter::new(
            cfg.control_rate_limit_max_requests,
            cfg.control_rate_limit_window,
        ));
        let ctrl_conn_sem = Arc::new(Semaphore::new(cfg.control_max_concurrent_connections));
        let ctrl_reject_sem = Arc::new(Semaphore::new(16));
        let ctrl_state = Arc::new(ControlServerState {
            pool: pool.clone(),
            bound_addr: ctrl_bound_addr,
            socks_proxy_port,
            http_proxy_port,
            accel_proxy_port,
            socks_addr: socks_bound_addr,
            accel_addr: accel_bound_addr,
            proxy_bound_ips,
            lan_share_enabled,
            lan_share_ips_override: cfg.lan_share_ips_override,
            proxy_auth: proxy_auth.clone(),
            auth_token,
            probe_egress_policy: Arc::new(cfg.probe_egress_policy),
            probe_semaphore: Arc::new(Semaphore::new(cfg.max_concurrent_probes)),
            probe_timeout: cfg.probe_timeout,
            rate_limiter: ctrl_rate_limiter,
            header_timeout: cfg.control_header_timeout,
        });
        Some(tokio::spawn(async move {
            loop {
                match ctrl_listener.accept().await {
                    Ok((mut stream, peer_addr)) => {
                        let _ = stream.set_nodelay(true);
                        match ctrl_conn_sem.clone().try_acquire_owned() {
                            Ok(permit) => {
                                let state = ctrl_state.clone();
                                let acceptor = ctrl_tls_acceptor.clone();
                                tokio::spawn(async move {
                                    let _permit = permit;
                                    if let Some(acceptor) = acceptor {
                                        // Avoid spending TLS handshake CPU on peers already over rate limit.
                                        if state.rate_limiter.is_currently_limited(peer_addr.ip()) {
                                            debug!(peer = %peer_addr, "dropping rate-limited control TLS peer before handshake");
                                            return;
                                        }
                                        match tokio::time::timeout(
                                            Duration::from_secs(5),
                                            acceptor.accept(stream),
                                        )
                                        .await
                                        {
                                            Ok(Ok(tls_stream)) => {
                                                let _ = handle_control_http(
                                                    tls_stream,
                                                    peer_addr.ip(),
                                                    state,
                                                )
                                                .await;
                                            }
                                            Ok(Err(e)) => {
                                                debug!(error = %e, "control TLS handshake failed");
                                            }
                                            Err(_) => {
                                                debug!("control TLS handshake timed out");
                                            }
                                        }
                                    } else {
                                        let _ = handle_control_http(stream, peer_addr.ip(), state)
                                            .await;
                                    }
                                });
                            }
                            Err(_) => {
                                if ctrl_tls_acceptor.is_none() {
                                    if let Ok(rpermit) = ctrl_reject_sem.clone().try_acquire_owned()
                                    {
                                        tokio::spawn(async move {
                                            let _permit = rpermit;
                                            let _ = tokio::time::timeout(
                                                Duration::from_millis(250),
                                                write_control_response(
                                                    &mut stream,
                                                    "503 Service Unavailable",
                                                    "application/json",
                                                    &[("Retry-After", "1")],
                                                    "{\"error\":\"too many concurrent connections\"}\n",
                                                ),
                                            )
                                            .await;
                                        });
                                    } else {
                                        drop(stream);
                                    }
                                } else {
                                    drop(stream);
                                }
                            }
                        }
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                }
            }
        }))
    } else {
        None
    };

    if let Some(ct) = control_task {
        tokio::select! {
            _ = socks_task => {},
            _ = http_task => {},
            _ = ct => {},
        }
    } else {
        tokio::select! {
            _ = socks_task => {},
            _ = http_task => {},
        }
    }
    Ok(())
}

const HTTP_407_PROXY_AUTH_REQUIRED: &[u8] = b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"SkyMux Proxy\"\r\nContent-Length: 30\r\nConnection: close\r\n\r\nProxy authentication required\n";

async fn handle_socks5(
    mut local: TcpStream,
    pool: Arc<CarrierPool>,
    proxy_auth: Option<Arc<ProxyAuth>>,
) -> Result<()> {
    let mut hdr = [0u8; 2];
    tokio::time::timeout(PROXY_HEADER_LINE_TIMEOUT, local.read_exact(&mut hdr))
        .await
        .map_err(|_| anyhow!("socks5 greeting timed out"))??;
    if hdr[0] != 5 {
        return Err(anyhow!("unsupported socks version {}", hdr[0]));
    }
    let mut methods = vec![0u8; hdr[1] as usize];
    tokio::time::timeout(PROXY_HEADER_LINE_TIMEOUT, local.read_exact(&mut methods))
        .await
        .map_err(|_| anyhow!("socks5 method list timed out"))??;

    if let Some(auth) = proxy_auth {
        // RFC 1929 Username/Password authentication (method 0x02).
        if !methods.contains(&0x02) {
            let _ = local.write_all(&[5, 0xFF]).await;
            return Err(anyhow!(
                "socks5 client did not offer username/password auth (method 0x02)"
            ));
        }
        local.write_all(&[5, 0x02]).await?;

        let mut sub_hdr = [0u8; 2];
        tokio::time::timeout(PROXY_HEADER_LINE_TIMEOUT, local.read_exact(&mut sub_hdr))
            .await
            .map_err(|_| anyhow!("socks5 RFC 1929 auth header timed out"))??;
        if sub_hdr[0] != 0x01 {
            let _ = local.write_all(&[0x01, 0x01]).await;
            return Err(anyhow!(
                "unsupported socks5 RFC 1929 auth version {}",
                sub_hdr[0]
            ));
        }
        let mut user_buf = vec![0u8; sub_hdr[1] as usize];
        tokio::time::timeout(PROXY_HEADER_LINE_TIMEOUT, local.read_exact(&mut user_buf))
            .await
            .map_err(|_| anyhow!("socks5 RFC 1929 username read timed out"))??;
        let mut plen_buf = [0u8; 1];
        tokio::time::timeout(PROXY_HEADER_LINE_TIMEOUT, local.read_exact(&mut plen_buf))
            .await
            .map_err(|_| anyhow!("socks5 RFC 1929 password length read timed out"))??;
        let mut pass_buf = vec![0u8; plen_buf[0] as usize];
        tokio::time::timeout(PROXY_HEADER_LINE_TIMEOUT, local.read_exact(&mut pass_buf))
            .await
            .map_err(|_| anyhow!("socks5 RFC 1929 password read timed out"))??;

        let ok = auth.verify_bytes(&user_buf, &pass_buf);
        pass_buf.zeroize();
        if !ok {
            let _ = local.write_all(&[0x01, 0x01]).await;
            return Err(anyhow!("socks5 RFC 1929 authentication failed"));
        }
        local.write_all(&[0x01, 0x00]).await?;
    } else {
        if !methods.contains(&0x00) {
            let _ = local.write_all(&[5, 0xFF]).await;
            return Err(anyhow!("socks5 client did not offer no-auth method"));
        }
        local.write_all(&[5, 0]).await?;
    }

    let mut req = [0u8; 4];
    tokio::time::timeout(PROXY_HEADER_LINE_TIMEOUT, local.read_exact(&mut req))
        .await
        .map_err(|_| anyhow!("socks5 request header timed out"))??;
    if req[0] != 5 || req[1] != 1 {
        local.write_all(&[5, 7, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
        return Err(anyhow!("unsupported socks command {}", req[1]));
    }

    let host = match req[3] {
        1 => {
            let mut b = [0u8; 4];
            local.read_exact(&mut b).await?;
            Ipv4Addr::from(b).to_string()
        }
        3 => {
            let mut l = [0u8; 1];
            local.read_exact(&mut l).await?;
            let mut d = vec![0u8; l[0] as usize];
            local.read_exact(&mut d).await?;
            String::from_utf8(d)?
        }
        4 => {
            let mut b = [0u8; 16];
            local.read_exact(&mut b).await?;
            Ipv6Addr::from(b).to_string()
        }
        other => return Err(anyhow!("invalid socks atyp {other}")),
    };
    let mut pbuf = [0u8; 2];
    local.read_exact(&mut pbuf).await?;
    let port = u16::from_be_bytes(pbuf);

    let stream = match pool.open_stream(&host, port).await {
        Ok(s) => s,
        Err(e) => {
            let _ = local.write_all(&[5, 4, 0, 1, 0, 0, 0, 0, 0, 0]).await;
            return Err(e);
        }
    };

    local.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
    bridge_stream(local, stream, pool, &host, port, None).await
}

#[derive(Debug)]
enum HeaderReadError {
    Timeout,
    LineTooLong(usize),
    TooManyHeaders(usize),
    InvalidUtf8,
    Io(std::io::Error),
}

impl std::fmt::Display for HeaderReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HeaderReadError::Timeout => f.write_str("timed out reading HTTP header line"),
            HeaderReadError::LineTooLong(max) => {
                write!(f, "HTTP header line exceeded maximum length ({max} bytes)")
            }
            HeaderReadError::TooManyHeaders(max) => {
                write!(f, "HTTP request exceeded maximum header count ({max})")
            }
            HeaderReadError::InvalidUtf8 => f.write_str("invalid UTF-8 in HTTP header line"),
            HeaderReadError::Io(e) => write!(f, "I/O error reading HTTP headers: {e}"),
        }
    }
}

impl std::error::Error for HeaderReadError {}

impl From<std::io::Error> for HeaderReadError {
    fn from(e: std::io::Error) -> Self {
        HeaderReadError::Io(e)
    }
}

impl HeaderReadError {
    fn http_error_response(&self) -> Option<&'static [u8]> {
        match self {
            HeaderReadError::Timeout => {
                Some(b"HTTP/1.1 408 Request Timeout\r\nConnection: close\r\n\r\n")
            }
            HeaderReadError::LineTooLong(_) | HeaderReadError::TooManyHeaders(_) => {
                Some(b"HTTP/1.1 431 Request Header Fields Too Large\r\nConnection: close\r\n\r\n")
            }
            HeaderReadError::InvalidUtf8 => {
                Some(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n")
            }
            HeaderReadError::Io(_) => None,
        }
    }
}

async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
    timeout: Duration,
) -> std::result::Result<Option<String>, HeaderReadError> {
    let mut buf = Vec::with_capacity(256);
    tokio::time::timeout(timeout, async {
        loop {
            let available = reader.fill_buf().await?;
            if available.is_empty() {
                if buf.is_empty() {
                    return Ok(None);
                }
                let s = String::from_utf8(buf).map_err(|_| HeaderReadError::InvalidUtf8)?;
                return Ok(Some(s));
            }
            if let Some(pos) = available.iter().position(|&b| b == b'\n') {
                let take = pos + 1;
                if buf.len() + take > max_bytes {
                    return Err(HeaderReadError::LineTooLong(max_bytes));
                }
                buf.extend_from_slice(&available[..take]);
                reader.consume(take);
                let s = String::from_utf8(buf).map_err(|_| HeaderReadError::InvalidUtf8)?;
                return Ok(Some(s));
            }
            let len = available.len();
            if buf.len() + len > max_bytes {
                return Err(HeaderReadError::LineTooLong(max_bytes));
            }
            buf.extend_from_slice(available);
            reader.consume(len);
        }
    })
    .await
    .map_err(|_| HeaderReadError::Timeout)?
}

async fn read_bounded_http_head<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_line_bytes: usize,
    max_headers: usize,
    line_timeout: Duration,
) -> std::result::Result<Option<(String, Vec<String>)>, HeaderReadError> {
    let Some(req_line) = read_bounded_line(reader, max_line_bytes, line_timeout).await? else {
        return Ok(None);
    };
    let mut headers = Vec::new();
    loop {
        let Some(hl) = read_bounded_line(reader, max_line_bytes, line_timeout).await? else {
            break;
        };
        if hl == "\r\n" || hl == "\n" {
            break;
        }
        if headers.len() >= max_headers {
            return Err(HeaderReadError::TooManyHeaders(max_headers));
        }
        headers.push(hl);
    }
    Ok(Some((req_line, headers)))
}

async fn handle_http(
    local: TcpStream,
    pool: Arc<CarrierPool>,
    proxy_auth: Option<Arc<ProxyAuth>>,
) -> Result<()> {
    let mut br = BufReader::new(local);
    let Some((req_line, headers)) = (match read_bounded_http_head(
        &mut br,
        MAX_PROXY_HEADER_LINE_BYTES,
        MAX_PROXY_HEADER_COUNT,
        PROXY_HEADER_LINE_TIMEOUT,
    )
    .await
    {
        Ok(head) => head,
        Err(e) => {
            let mut local = br.into_inner();
            if let Some(resp) = e.http_error_response() {
                let _ = local.write_all(resp).await;
            }
            return Err(e.into());
        }
    }) else {
        return Ok(());
    };
    let parts: Vec<&str> = req_line.split_whitespace().collect();
    if parts.len() < 3 {
        return Err(anyhow!("malformed HTTP proxy request line"));
    }
    let (method, target, proto) = (parts[0], parts[1], parts[2]);

    let mut local = br.into_inner();
    if let Some(ref auth) = proxy_auth {
        if !auth.verify_http_proxy_authorization(&headers) {
            let _ = local.write_all(HTTP_407_PROXY_AUTH_REQUIRED).await;
            return Err(anyhow!("http proxy authentication failed"));
        }
    }
    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = split_host_port(target, 443)?;
        let stream = match pool.open_stream(&host, port).await {
            Ok(s) => s,
            Err(e) => {
                let _ = local.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
                return Err(e);
            }
        };
        local
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await?;
        bridge_stream(local, stream, pool, &host, port, None).await
    } else {
        let (hostport, path) = if let Some(rest) = target.strip_prefix("http://") {
            match rest.find('/') {
                Some(idx) => (rest[..idx].to_string(), rest[idx..].to_string()),
                None => (rest.to_string(), "/".to_string()),
            }
        } else {
            let hp = headers
                .iter()
                .find(|h| h.to_ascii_lowercase().starts_with("host:"))
                .and_then(|h| h.split_once(':'))
                .map(|(_, v)| v.trim().to_string())
                .unwrap_or_default();
            (hp, target.to_string())
        };
        let (host, port) = split_host_port(&hostport, 80)?;
        let stream = match pool.open_stream(&host, port).await {
            Ok(s) => s,
            Err(e) => {
                let _ = local.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
                return Err(e);
            }
        };
        let mut rebuilt = format!("{method} {path} {proto}\r\n");
        for h in &headers {
            if !h.trim_start().to_ascii_lowercase().starts_with("proxy-") {
                rebuilt.push_str(h);
            }
        }
        rebuilt.push_str("\r\n");
        bridge_stream(local, stream, pool, &host, port, Some(rebuilt.into_bytes())).await
    }
}

fn split_host_port(s: &str, default_port: u16) -> Result<(String, u16)> {
    if let Some(rest) = s.strip_prefix('[') {
        let end = rest.find(']').ok_or_else(|| anyhow!("invalid IPv6 host"))?;
        let host = rest[..end].to_string();
        let port = rest[end + 1..]
            .strip_prefix(':')
            .map(|p| p.parse::<u16>())
            .transpose()?
            .unwrap_or(default_port);
        return Ok((host, port));
    }
    if let Some((h, p)) = s.rsplit_once(':') {
        if let Ok(port) = p.parse::<u16>() {
            return Ok((h.to_string(), port));
        }
    }
    Ok((s.to_string(), default_port))
}

fn looks_like_tls_client_hello(buf: &[u8]) -> bool {
    // TLS record header: ContentType=0x16 (Handshake), LegacyVersion=0x03 0x01..0x04, HandshakeType=0x01 (ClientHello)
    buf.len() >= 6 && buf[0] == 0x16 && buf[1] == 0x03 && buf[5] == 0x01
}

async fn bridge_stream(
    local: TcpStream,
    mut mux: MuxStream,
    pool: Arc<CarrierPool>,
    host: &str,
    port: u16,
    initial_payload: Option<Vec<u8>>,
) -> Result<()> {
    let (mut l_rd, mut l_wr) = local.into_split();

    // Pre-first-byte hedged failover for idempotent TLS ClientHello when watchdog is enabled:
    // If the first carrier silently blackholes before returning ServerHello, race a backup carrier!
    if pool.config().blackhole_watchdog && initial_payload.is_none() {
        let mut first_buf = vec![0u8; 4096];
        let first_n =
            match tokio::time::timeout(Duration::from_secs(5), l_rd.read(&mut first_buf)).await {
                Ok(Ok(0)) => {
                    mux.send_fin().await;
                    return Ok(());
                }
                Ok(Ok(n)) => n,
                _ => {
                    mux.send_rst().await;
                    return Ok(());
                }
            };
        let first_slice = &first_buf[..first_n];
        let can_hedge = looks_like_tls_client_hello(first_slice);
        if mux.send_data(first_slice).await.is_err() {
            if can_hedge {
                if let Ok(mut backup) = pool
                    .open_stream_excluding(host, port, mux.carrier_id())
                    .await
                {
                    pool.record_hedged_failover();
                    if backup.send_data(first_slice).await.is_ok() {
                        mux = backup;
                    } else {
                        return Ok(());
                    }
                } else {
                    return Ok(());
                }
            } else {
                return Ok(());
            }
        }

        if can_hedge {
            // Move 37: Proactive Dual-Carrier ClientHello Racing!
            // A TLS ClientHello is ~300-512 bytes and strictly idempotent before ServerHello.
            // Racing it across 2 independent carriers costs <0.2% bandwidth, preserves 100% E2E TLS,
            // cuts p95 jitter via min(carrier_A, carrier_B), and makes single-carrier blackholes
            // completely invisible (0 ms failover penalty) by cancelling the slower leg the instant
            // the first ServerHello arrives.
            if let Ok(mut backup) = pool
                .open_stream_excluding(host, port, mux.carrier_id())
                .await
            {
                if backup.send_data(first_slice).await.is_ok() {
                    enum Winner {
                        Primary(Option<StreamEvent>),
                        Backup(Option<StreamEvent>),
                    }
                    let first = tokio::select! {
                        ev = mux.recv() => Winner::Primary(ev),
                        ev = backup.recv() => Winner::Backup(ev),
                    };
                    match first {
                        Winner::Primary(Some(StreamEvent::Data(d))) => {
                            backup.send_rst().await;
                            l_wr.write_all(&d).await?;
                        }
                        Winner::Primary(Some(StreamEvent::Fin)) => {
                            backup.send_rst().await;
                            let _ = l_wr.shutdown().await;
                            return Ok(());
                        }
                        Winner::Primary(_) => {
                            // Primary failed/blackholed while backup is in flight: promote backup!
                            pool.record_hedged_failover();
                            mux = backup;
                            match mux.recv().await {
                                Some(StreamEvent::Data(d)) => {
                                    l_wr.write_all(&d).await?;
                                }
                                Some(StreamEvent::Fin) => {
                                    let _ = l_wr.shutdown().await;
                                    return Ok(());
                                }
                                _ => return Ok(()),
                            }
                        }
                        Winner::Backup(Some(StreamEvent::Data(d))) => {
                            pool.record_hedged_failover();
                            mux.send_rst().await;
                            mux = backup;
                            l_wr.write_all(&d).await?;
                        }
                        Winner::Backup(Some(StreamEvent::Fin)) => {
                            pool.record_hedged_failover();
                            mux.send_rst().await;
                            let _ = l_wr.shutdown().await;
                            return Ok(());
                        }
                        Winner::Backup(_) => {
                            // Backup failed; continue waiting on primary
                            match mux.recv().await {
                                Some(StreamEvent::Data(d)) => {
                                    l_wr.write_all(&d).await?;
                                }
                                Some(StreamEvent::Fin) => {
                                    let _ = l_wr.shutdown().await;
                                    return Ok(());
                                }
                                _ => return Ok(()),
                            }
                        }
                    }
                }
            }
        }
    } else if let Some(init) = initial_payload {
        mux.send_data(&init).await?;
    }

    // Standard full-duplex pump after handshake / first byte
    let mut rbuf = vec![0u8; MAX_CHUNK_LEN];
    let mut local_eof = false;
    loop {
        tokio::select! {
            ev = mux.recv() => {
                match ev {
                    Some(StreamEvent::Data(d)) => {
                        if l_wr.write_all(&d).await.is_err() {
                            mux.send_rst().await;
                            break;
                        }
                    }
                    Some(StreamEvent::Fin) => {
                        let _ = l_wr.shutdown().await;
                        break;
                    }
                    Some(StreamEvent::EdgeResp(_)) | Some(StreamEvent::EdgeRespZstd(_)) => {}
                    Some(StreamEvent::Rst) | None => {
                        break;
                    }
                }
            }
            n = l_rd.read(&mut rbuf), if !local_eof => {
                match n {
                    Ok(0) => {
                        local_eof = true;
                        mux.send_fin().await;
                    }
                    Ok(sz) => {
                        if mux.send_data(&rbuf[..sz]).await.is_err() {
                            break;
                        }
                    }
                    Err(_) => {
                        mux.send_rst().await;
                        break;
                    }
                }
            }
        }
    }
    Ok(())
}

async fn fetch_edge_over_pool(
    pool: &Arc<CarrierPool>,
    edge_req: EdgeRequest,
    idempotent: bool,
) -> Result<Option<Bytes>> {
    let payload = Bytes::from(serde_json::to_vec(&edge_req)?);
    let (cid1, mut rx1) = pool.send_edge_request(payload.clone(), None).await?;
    let ev = if idempotent && pool.config().blackhole_watchdog {
        if let Ok((_, mut rx2)) = pool.send_edge_request(payload, Some(cid1)).await {
            tokio::select! {
                r1 = tokio::time::timeout(Duration::from_secs(12), rx1.recv()) => {
                    match r1 {
                        Ok(Some(e)) if !matches!(e, StreamEvent::Rst) => Some(e),
                        _ => tokio::time::timeout(Duration::from_secs(12), rx2.recv()).await.ok().flatten(),
                    }
                }
                r2 = tokio::time::timeout(Duration::from_secs(12), rx2.recv()) => {
                    match r2 {
                        Ok(Some(e)) if !matches!(e, StreamEvent::Rst) => {
                            pool.record_hedged_failover();
                            Some(e)
                        }
                        _ => tokio::time::timeout(Duration::from_secs(12), rx1.recv()).await.ok().flatten(),
                    }
                }
            }
        } else {
            tokio::time::timeout(Duration::from_secs(12), rx1.recv())
                .await
                .ok()
                .flatten()
        }
    } else {
        tokio::time::timeout(Duration::from_secs(12), rx1.recv())
            .await
            .ok()
            .flatten()
    };

    match ev {
        Some(StreamEvent::EdgeRespZstd(compressed)) => {
            let wire_len = compressed.len() as u64;
            let raw = zstd::bulk::decompress(&compressed, 8 * 1024 * 1024)
                .map_err(|e| anyhow!("zstd decompress failed: {e}"))?;
            pool.record_edge_compression(raw.len() as u64, wire_len);
            Ok(Some(Bytes::from(raw)))
        }
        Some(StreamEvent::EdgeResp(raw)) => {
            pool.record_edge_compression(raw.len() as u64, raw.len() as u64);
            Ok(Some(raw))
        }
        _ => Ok(None),
    }
}

async fn handle_accel_edge(
    local: TcpStream,
    pool: Arc<CarrierPool>,
    cache: Arc<EdgeCache>,
    proxy_auth: Option<Arc<ProxyAuth>>,
) -> Result<()> {
    let mut br = BufReader::new(local);
    let Some((req_line, raw_headers)) = (match read_bounded_http_head(
        &mut br,
        MAX_PROXY_HEADER_LINE_BYTES,
        MAX_PROXY_HEADER_COUNT,
        PROXY_HEADER_LINE_TIMEOUT,
    )
    .await
    {
        Ok(head) => head,
        Err(e) => {
            let mut local = br.into_inner();
            if let Some(resp) = e.http_error_response() {
                let _ = local.write_all(resp).await;
            }
            return Err(e.into());
        }
    }) else {
        return Ok(());
    };
    if let Some(ref auth) = proxy_auth {
        if !auth.verify_http_proxy_authorization(&raw_headers) {
            let mut local = br.into_inner();
            let _ = local.write_all(HTTP_407_PROXY_AUTH_REQUIRED).await;
            return Err(anyhow!("1-RTT edge proxy authentication failed"));
        }
    }
    let parts: Vec<&str> = req_line.split_whitespace().collect();
    if parts.len() < 3 {
        return Err(anyhow!("malformed 1-RTT edge request line"));
    }
    let (method, target) = (parts[0].to_string(), parts[1].to_string());

    let mut headers = Vec::with_capacity(raw_headers.len());
    let mut content_len: usize = 0;
    let mut has_auth_or_nocache = false;
    for hl in raw_headers {
        if let Some((k, v)) = hl.split_once(':') {
            let kt = k.trim().to_string();
            let vt = v.trim().to_string();
            if kt.to_ascii_lowercase().starts_with("proxy-") {
                continue;
            }
            if kt.eq_ignore_ascii_case("content-length") {
                content_len = vt.parse::<usize>().unwrap_or(0).min(1024 * 1024);
            }
            if kt.eq_ignore_ascii_case("authorization")
                || kt.eq_ignore_ascii_case("cookie")
                || (kt.eq_ignore_ascii_case("cache-control")
                    && (vt.to_ascii_lowercase().contains("no-cache")
                        || vt.to_ascii_lowercase().contains("no-store")))
            {
                has_auth_or_nocache = true;
            }
            headers.push((kt, vt));
        }
    }

    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        tokio::time::timeout(PROXY_HEADER_LINE_TIMEOUT, br.read_exact(&mut body))
            .await
            .map_err(|_| anyhow!("timed out reading 1-RTT edge request body"))??;
    }
    let mut local = br.into_inner();

    // Accept either `GET https://host/path` or `GET /fetch?url=https://...`
    let url = if target.starts_with("http://") || target.starts_with("https://") {
        target
    } else if let Some(u) = target
        .strip_prefix("/?url=")
        .or_else(|| target.strip_prefix("/fetch?url="))
    {
        u.to_string()
    } else {
        let _ = local
            .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 38\r\nConnection: close\r\n\r\nExpected full URL or /fetch?url=<url>\n")
            .await;
        return Ok(());
    };

    let cacheable_req = method == "GET" && body.is_empty() && !has_auth_or_nocache;
    if cacheable_req {
        if let Some((cached_raw, is_stale)) = cache.get(&url).await {
            pool.record_edge_cache_hit();
            local.write_all(&cached_raw).await?;
            if is_stale {
                // Stale-while-revalidate: refresh asynchronously over 1-RTT without blocking caller
                let p_bg = pool.clone();
                let c_bg = cache.clone();
                let u_bg = url.clone();
                let req_bg = EdgeRequest {
                    method,
                    url,
                    headers,
                    body,
                };
                tokio::spawn(async move {
                    if let Ok(Some(fresh)) = fetch_edge_over_pool(&p_bg, req_bg, true).await {
                        if let Some(max_age) = parse_cacheable_max_age(&fresh) {
                            c_bg.insert(u_bg, fresh, max_age).await;
                        }
                    }
                });
            }
            return Ok(());
        }
    }

    let idempotent = matches!(method.as_str(), "GET" | "HEAD" | "OPTIONS");
    let edge_req = EdgeRequest {
        method,
        url: url.clone(),
        headers,
        body,
    };

    match fetch_edge_over_pool(&pool, edge_req, idempotent).await? {
        Some(raw) => {
            if cacheable_req {
                if let Some(max_age) = parse_cacheable_max_age(&raw) {
                    cache.insert(url, raw.clone(), max_age).await;
                }
            }
            local.write_all(&raw).await?;
        }
        None => {
            let _ = local
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 21\r\nConnection: close\r\n\r\nEdge request failed\r\n")
                .await;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeError {
    BadRequest(String),
    Blocked(String),
    Busy(String),
    Timeout(String),
    Internal(String),
}

impl std::fmt::Display for ProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProbeError::BadRequest(msg)
            | ProbeError::Blocked(msg)
            | ProbeError::Busy(msg)
            | ProbeError::Timeout(msg)
            | ProbeError::Internal(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ProbeError {}

fn remaining_timeout(
    deadline: Instant,
    cap: Duration,
) -> std::result::Result<Duration, ProbeError> {
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return Err(ProbeError::Timeout(
            "diagnostic probe exceeded total deadline".to_string(),
        ));
    }
    Ok(rem.min(cap))
}

pub fn build_pinned_edge_url(target_addr: SocketAddr, path: &str) -> String {
    let host_fmt = match target_addr.ip() {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => format!("[{v6}]"),
    };
    if target_addr.port() == 80 {
        format!("http://{host_fmt}{path}")
    } else {
        format!("http://{host_fmt}:{}{path}", target_addr.port())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedProbeUrl {
    pub host: String,
    pub port: u16,
    pub path: String,
}

impl ParsedProbeUrl {
    pub fn host_header(&self) -> String {
        let host_fmt = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == 80 {
            host_fmt
        } else {
            format!("{host_fmt}:{}", self.port)
        }
    }

    pub fn canonical_url(&self) -> String {
        format!("http://{}{}", self.host_header(), self.path)
    }

    pub fn resolve_redirect(&self, location: &str) -> std::result::Result<Self, ProbeError> {
        let loc = location.trim();
        if loc.is_empty() {
            return Err(ProbeError::BadRequest(
                "empty redirect Location header".to_string(),
            ));
        }
        if loc.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return Err(ProbeError::BadRequest(
                "invalid control or whitespace character in redirect Location".to_string(),
            ));
        }
        if loc.len() >= 7 && loc[..7].eq_ignore_ascii_case("http://") {
            return parse_probe_url(loc);
        }
        if let Some(rest) = loc.strip_prefix("//") {
            return parse_probe_url(&format!("http://{rest}"));
        }
        if loc.contains("://") {
            return Err(ProbeError::Blocked(
                "redirect to unsupported URL scheme blocked by probe policy".to_string(),
            ));
        }
        let loc_no_frag = loc.split('#').next().unwrap_or(loc);
        let new_path = if loc_no_frag.starts_with('/') {
            loc_no_frag.to_string()
        } else {
            let base_path = self.path.split('?').next().unwrap_or("/");
            let dir = match base_path.rfind('/') {
                Some(idx) => &base_path[..=idx],
                None => "/",
            };
            format!("{dir}{loc_no_frag}")
        };
        Ok(Self {
            host: self.host.clone(),
            port: self.port,
            path: new_path,
        })
    }
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(input: &str) -> std::result::Result<String, ProbeError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'%' {
            if i + 2 >= bytes.len() {
                return Err(ProbeError::BadRequest(
                    "invalid percent-encoding in query parameter".to_string(),
                ));
            }
            let hi = hex_val(bytes[i + 1]).ok_or_else(|| {
                ProbeError::BadRequest("invalid percent-encoding in query parameter".to_string())
            })?;
            let lo = hex_val(bytes[i + 2]).ok_or_else(|| {
                ProbeError::BadRequest("invalid percent-encoding in query parameter".to_string())
            })?;
            let decoded = (hi << 4) | lo;
            if decoded < 0x20 || decoded == 0x7f {
                return Err(ProbeError::BadRequest(
                    "control character not allowed in query parameter".to_string(),
                ));
            }
            out.push(decoded);
            i += 3;
        } else {
            if b < 0x20 || b == 0x7f {
                return Err(ProbeError::BadRequest(
                    "control character not allowed in query parameter".to_string(),
                ));
            }
            out.push(b);
            i += 1;
        }
    }
    String::from_utf8(out)
        .map_err(|_| ProbeError::BadRequest("invalid UTF-8 in query parameter".to_string()))
}

pub fn parse_probe_url(url: &str) -> std::result::Result<ParsedProbeUrl, ProbeError> {
    if url.is_empty() || url.len() > 2048 {
        return Err(ProbeError::BadRequest(
            "probe url must be between 1 and 2048 bytes".to_string(),
        ));
    }
    if url.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(ProbeError::BadRequest(
            "probe url must not contain whitespace or control characters".to_string(),
        ));
    }
    let no_frag = url.split('#').next().unwrap_or(url);
    if no_frag.len() < 7 || !no_frag[..7].eq_ignore_ascii_case("http://") {
        return Err(ProbeError::BadRequest(
            "probe url must start with http://".to_string(),
        ));
    }
    let rest = &no_frag[7..];
    let split_idx = rest.find(['/', '?']);
    let (authority, path) = match split_idx {
        Some(idx) => {
            let auth = &rest[..idx];
            let tail = &rest[idx..];
            let p = if tail.starts_with('/') {
                tail.to_string()
            } else {
                format!("/{tail}")
            };
            (auth, p)
        }
        None => (rest, "/".to_string()),
    };

    if authority.is_empty() {
        return Err(ProbeError::BadRequest("probe url missing host".to_string()));
    }
    if authority.contains('@') {
        return Err(ProbeError::BadRequest(
            "probe url must not contain userinfo".to_string(),
        ));
    }

    let (host, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let end = after_bracket
            .find(']')
            .ok_or_else(|| ProbeError::BadRequest("unclosed IPv6 bracket in probe url".into()))?;
        let raw_v6 = &after_bracket[..end];
        let v6: Ipv6Addr = raw_v6
            .parse()
            .map_err(|_| ProbeError::BadRequest("invalid IPv6 address in probe url".into()))?;
        let rem = &after_bracket[end + 1..];
        let port = if rem.is_empty() {
            80u16
        } else if let Some(port_str) = rem.strip_prefix(':') {
            let p = port_str
                .parse::<u16>()
                .map_err(|_| ProbeError::BadRequest("invalid port in probe url".into()))?;
            if p == 0 {
                return Err(ProbeError::BadRequest(
                    "port 0 is not allowed in probe url".into(),
                ));
            }
            p
        } else {
            return Err(ProbeError::BadRequest(
                "invalid authority after IPv6 address".into(),
            ));
        };
        (v6.to_string(), port)
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        if h.contains(':') {
            return Err(ProbeError::BadRequest(
                "IPv6 addresses in probe url must be enclosed in brackets".into(),
            ));
        }
        let p = p_str
            .parse::<u16>()
            .map_err(|_| ProbeError::BadRequest("invalid port in probe url".into()))?;
        if p == 0 {
            return Err(ProbeError::BadRequest(
                "port 0 is not allowed in probe url".into(),
            ));
        }
        (h.to_string(), p)
    } else {
        (authority.to_string(), 80u16)
    };

    if host.is_empty()
        || host
            .bytes()
            .any(|b| matches!(b, b'\\' | b'/' | b'?' | b'#' | b'@' | b'[' | b']'))
    {
        return Err(ProbeError::BadRequest(
            "invalid host in probe url".to_string(),
        ));
    }

    Ok(ParsedProbeUrl { host, port, path })
}

pub async fn resolve_and_validate_probe_target(
    parsed: &ParsedProbeUrl,
    policy: &EgressPolicy,
) -> std::result::Result<Vec<SocketAddr>, ProbeError> {
    resolve_and_validate_probe_target_with_deadline(
        parsed,
        policy,
        Instant::now() + Duration::from_secs(5),
    )
    .await
}

/// Validate every resolved address for a diagnostic probe target against `policy`.
///
/// Rejects empty DNS responses with [`ProbeError::Internal`] and rejects any list
/// containing even a single loopback, metadata, private, or disallowed-port address
/// with [`ProbeError::Blocked`].
pub fn validate_egress_addrs(
    policy: &EgressPolicy,
    addrs: &[SocketAddr],
) -> std::result::Result<(), ProbeError> {
    if addrs.is_empty() {
        return Err(ProbeError::Internal(
            "DNS lookup returned no addresses".to_string(),
        ));
    }
    for addr in addrs {
        policy
            .check_addr(*addr)
            .map_err(|e| ProbeError::Blocked(e.to_string()))?;
    }
    Ok(())
}

async fn resolve_and_validate_probe_target_with_resolver<F, Fut>(
    parsed: &ParsedProbeUrl,
    policy: &EgressPolicy,
    deadline: Instant,
    resolver: F,
) -> std::result::Result<Vec<SocketAddr>, ProbeError>
where
    F: FnOnce(String, u16) -> Fut,
    Fut: std::future::Future<Output = std::io::Result<Vec<SocketAddr>>>,
{
    if let Ok(ip) = parsed.host.parse::<IpAddr>() {
        let addr = SocketAddr::new(ip, parsed.port);
        validate_egress_addrs(policy, &[addr])?;
        return Ok(vec![addr]);
    }

    let lower = parsed.host.to_ascii_lowercase();
    if !policy.allow_loopback && (lower == "localhost" || lower.ends_with(".localhost")) {
        return Err(ProbeError::Blocked(format!(
            "loopback destination {} blocked by egress policy",
            parsed.host
        )));
    }

    let wait = remaining_timeout(deadline, Duration::from_secs(5))?;
    let addrs = tokio::time::timeout(wait, resolver(parsed.host.clone(), parsed.port))
        .await
        .map_err(|_| ProbeError::Timeout(format!("DNS lookup timed out for {}", parsed.host)))?
        .map_err(|e| ProbeError::Internal(format!("DNS lookup failed for {}: {e}", parsed.host)))?;

    validate_egress_addrs(policy, &addrs)?;
    Ok(addrs)
}

pub async fn resolve_and_validate_probe_target_with_deadline(
    parsed: &ParsedProbeUrl,
    policy: &EgressPolicy,
    deadline: Instant,
) -> std::result::Result<Vec<SocketAddr>, ProbeError> {
    resolve_and_validate_probe_target_with_resolver(
        parsed,
        policy,
        deadline,
        |host, port| async move {
            tokio::net::lookup_host((host.as_str(), port))
                .await
                .map(Iterator::collect)
        },
    )
    .await
}

fn parse_http_status_and_location(head: &[u8]) -> (Option<u16>, Option<String>, bool) {
    let header_end = head
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(head.len());
    let text = String::from_utf8_lossy(&head[..header_end]);
    let mut lines = text.lines();
    let status = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok());
    let mut location = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("location") {
                location = Some(v.trim().to_string());
                break;
            }
        }
    }
    let body_preview = if header_end + 4 <= head.len() {
        String::from_utf8_lossy(&head[header_end + 4..])
    } else {
        std::borrow::Cow::Borrowed("")
    };
    let relay_policy_blocked =
        status == Some(403) && body_preview.contains("blocked by relay SSRF egress policy");
    (status, location, relay_policy_blocked)
}

async fn read_http_probe_response(
    s: &mut TcpStream,
    deadline: Instant,
) -> std::result::Result<(usize, Option<u16>, Option<String>, bool), ProbeError> {
    let mut buf = vec![0u8; 32 * 1024];
    let mut head_capture = Vec::with_capacity(4096);
    let mut total = 0usize;
    loop {
        let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
        let n = tokio::time::timeout(wait, s.read(&mut buf))
            .await
            .map_err(|_| ProbeError::Timeout("probe read timed out".to_string()))?
            .map_err(|e| ProbeError::Internal(format!("probe read failed: {e}")))?;
        if n == 0 {
            break;
        }
        if head_capture.len() < 16 * 1024 {
            let take = (16 * 1024 - head_capture.len()).min(n);
            head_capture.extend_from_slice(&buf[..take]);
        }
        total = total.saturating_add(n);
        if total > MAX_PROBE_RESPONSE_BYTES {
            return Err(ProbeError::Internal(format!(
                "probe response exceeded limit ({MAX_PROBE_RESPONSE_BYTES} bytes)"
            )));
        }
    }
    let (status, location, relay_policy_blocked) = parse_http_status_and_location(&head_capture);
    Ok((total, status, location, relay_policy_blocked))
}

fn is_redirect_status(status: Option<u16>) -> bool {
    matches!(status, Some(301 | 302 | 303 | 307 | 308))
}

async fn probe_http_direct_with_policy(
    initial: &ParsedProbeUrl,
    policy: &EgressPolicy,
    deadline: Instant,
) -> std::result::Result<usize, ProbeError> {
    let mut current = initial.clone();
    for hop in 0..=MAX_PROBE_REDIRECTS {
        let addrs =
            resolve_and_validate_probe_target_with_deadline(&current, policy, deadline).await?;
        let target_addr = addrs[0];
        let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
        let mut s = tokio::time::timeout(wait, TcpStream::connect(target_addr))
            .await
            .map_err(|_| ProbeError::Timeout("direct probe connect timed out".to_string()))?
            .map_err(|e| ProbeError::Internal(format!("direct probe connect failed: {e}")))?;
        let _ = s.set_nodelay(true);
        let req = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            current.path,
            current.host_header()
        );
        let write_wait = remaining_timeout(deadline, Duration::from_secs(8))?;
        tokio::time::timeout(write_wait, s.write_all(req.as_bytes()))
            .await
            .map_err(|_| ProbeError::Timeout("direct probe write timed out".to_string()))?
            .map_err(|e| ProbeError::Internal(format!("direct probe write failed: {e}")))?;
        let (total, status, location, _) = read_http_probe_response(&mut s, deadline).await?;
        if is_redirect_status(status) {
            if let Some(loc) = location {
                if hop == MAX_PROBE_REDIRECTS {
                    return Err(ProbeError::Blocked(format!(
                        "too many redirects (max {MAX_PROBE_REDIRECTS})"
                    )));
                }
                current = current.resolve_redirect(&loc)?;
                continue;
            }
        }
        return Ok(total);
    }
    Err(ProbeError::Blocked(format!(
        "too many redirects (max {MAX_PROBE_REDIRECTS})"
    )))
}

/// Normalize a local listener bind address into a connectable loopback target
/// for internal A/B probes.
///
/// Wildcard bind addresses (`0.0.0.0:<port>` and `[::]:<port>`, including
/// expanded unspecified IPv6 forms such as `[0:0:0:0:0:0:0:0]:<port>`) are
/// rewritten to their corresponding loopback addresses (`127.0.0.1:<port>`
/// and `[::1]:<port>`).
fn normalize_local_probe_addr(listen_addr: &str) -> String {
    if let Ok(sock) = listen_addr.parse::<SocketAddr>() {
        return match sock {
            SocketAddr::V4(v4) if v4.ip().is_unspecified() => {
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), v4.port()).to_string()
            }
            SocketAddr::V6(v6) if v6.ip().is_unspecified() => {
                SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), v6.port()).to_string()
            }
            _ => listen_addr.to_string(),
        };
    }
    if let Some(rest) = listen_addr.strip_prefix("0.0.0.0:") {
        format!("127.0.0.1:{rest}")
    } else if let Some(rest) = listen_addr.strip_prefix("[::]:") {
        format!("[::1]:{rest}")
    } else {
        listen_addr.to_string()
    }
}

pub async fn probe_http_via_socks_with_policy(
    socks_addr: &str,
    initial: &ParsedProbeUrl,
    policy: &EgressPolicy,
    deadline: Instant,
) -> std::result::Result<usize, ProbeError> {
    probe_http_via_socks_with_policy_and_auth(socks_addr, initial, policy, deadline, None).await
}

async fn probe_http_via_socks_with_policy_and_auth(
    socks_addr: &str,
    initial: &ParsedProbeUrl,
    policy: &EgressPolicy,
    deadline: Instant,
    proxy_auth: Option<&ProxyAuth>,
) -> std::result::Result<usize, ProbeError> {
    let connect_addr = normalize_local_probe_addr(socks_addr);
    let mut current = initial.clone();
    for hop in 0..=MAX_PROBE_REDIRECTS {
        let addrs =
            resolve_and_validate_probe_target_with_deadline(&current, policy, deadline).await?;
        let target_addr = addrs[0];

        let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
        let mut s = tokio::time::timeout(wait, TcpStream::connect(&connect_addr))
            .await
            .map_err(|_| ProbeError::Timeout("socks5 connect timed out".to_string()))?
            .map_err(|e| ProbeError::Internal(format!("socks5 connect failed: {e}")))?;
        let _ = s.set_nodelay(true);

        if let Some(auth) = proxy_auth {
            let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
            tokio::time::timeout(wait, s.write_all(&[0x05, 0x01, 0x02]))
                .await
                .map_err(|_| ProbeError::Timeout("socks5 greeting write timed out".to_string()))?
                .map_err(|e| ProbeError::Internal(format!("socks5 greeting write failed: {e}")))?;

            let mut rep = [0u8; 2];
            let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
            tokio::time::timeout(wait, s.read_exact(&mut rep))
                .await
                .map_err(|_| ProbeError::Timeout("socks5 greeting read timed out".to_string()))?
                .map_err(|e| ProbeError::Internal(format!("socks5 greeting read failed: {e}")))?;
            if rep != [0x05, 0x02] {
                return Err(ProbeError::Internal(
                    "socks5 auth method rejected".to_string(),
                ));
            }

            let ubytes = auth.username.as_bytes();
            let pbytes = auth.password.as_bytes();
            let mut auth_req = Vec::with_capacity(3 + ubytes.len() + pbytes.len());
            auth_req.push(0x01);
            auth_req.push(ubytes.len() as u8);
            auth_req.extend_from_slice(ubytes);
            auth_req.push(pbytes.len() as u8);
            auth_req.extend_from_slice(pbytes);
            let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
            tokio::time::timeout(wait, s.write_all(&auth_req))
                .await
                .map_err(|_| ProbeError::Timeout("socks5 auth write timed out".to_string()))?
                .map_err(|e| ProbeError::Internal(format!("socks5 auth write failed: {e}")))?;
            auth_req.zeroize();

            let mut auth_rep = [0u8; 2];
            let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
            tokio::time::timeout(wait, s.read_exact(&mut auth_rep))
                .await
                .map_err(|_| ProbeError::Timeout("socks5 auth read timed out".to_string()))?
                .map_err(|e| ProbeError::Internal(format!("socks5 auth read failed: {e}")))?;
            if auth_rep != [0x01, 0x00] {
                return Err(ProbeError::Internal(
                    "socks5 authentication rejected".to_string(),
                ));
            }
        } else {
            let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
            tokio::time::timeout(wait, s.write_all(&[0x05, 0x01, 0x00]))
                .await
                .map_err(|_| ProbeError::Timeout("socks5 greeting write timed out".to_string()))?
                .map_err(|e| ProbeError::Internal(format!("socks5 greeting write failed: {e}")))?;

            let mut rep = [0u8; 2];
            let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
            tokio::time::timeout(wait, s.read_exact(&mut rep))
                .await
                .map_err(|_| ProbeError::Timeout("socks5 greeting read timed out".to_string()))?
                .map_err(|e| ProbeError::Internal(format!("socks5 greeting read failed: {e}")))?;
            if rep != [0x05, 0x00] {
                return Err(ProbeError::Internal("socks5 greeting rejected".to_string()));
            }
        }

        // Send the validated IP address over SOCKS5 to prevent DNS rebinding TOCTOU.
        let mut req = Vec::with_capacity(22);
        match target_addr {
            SocketAddr::V4(v4) => {
                req.extend_from_slice(&[0x05, 0x01, 0x00, 0x01]);
                req.extend_from_slice(&v4.ip().octets());
                req.extend_from_slice(&v4.port().to_be_bytes());
            }
            SocketAddr::V6(v6) => {
                req.extend_from_slice(&[0x05, 0x01, 0x00, 0x04]);
                req.extend_from_slice(&v6.ip().octets());
                req.extend_from_slice(&v6.port().to_be_bytes());
            }
        }
        let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
        tokio::time::timeout(wait, s.write_all(&req))
            .await
            .map_err(|_| ProbeError::Timeout("socks5 request write timed out".to_string()))?
            .map_err(|e| ProbeError::Internal(format!("socks5 request write failed: {e}")))?;

        let mut hdr = [0u8; 4];
        let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
        tokio::time::timeout(wait, s.read_exact(&mut hdr))
            .await
            .map_err(|_| ProbeError::Timeout("socks5 reply read timed out".to_string()))?
            .map_err(|e| ProbeError::Internal(format!("socks5 reply read failed: {e}")))?;
        if hdr[1] != 0x00 {
            return Err(ProbeError::Internal(format!(
                "socks5 connect err {}",
                hdr[1]
            )));
        }
        match hdr[3] {
            0x01 => {
                let mut skip = [0u8; 6];
                let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
                tokio::time::timeout(wait, s.read_exact(&mut skip))
                    .await
                    .map_err(|_| ProbeError::Timeout("socks5 bind read timed out".to_string()))?
                    .map_err(|e| ProbeError::Internal(format!("socks5 bind read failed: {e}")))?;
            }
            0x03 => {
                let mut l = [0u8; 1];
                let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
                tokio::time::timeout(wait, s.read_exact(&mut l))
                    .await
                    .map_err(|_| ProbeError::Timeout("socks5 bind read timed out".to_string()))?
                    .map_err(|e| ProbeError::Internal(format!("socks5 bind read failed: {e}")))?;
                let mut skip = vec![0u8; l[0] as usize + 2];
                let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
                tokio::time::timeout(wait, s.read_exact(&mut skip))
                    .await
                    .map_err(|_| ProbeError::Timeout("socks5 bind read timed out".to_string()))?
                    .map_err(|e| ProbeError::Internal(format!("socks5 bind read failed: {e}")))?;
            }
            0x04 => {
                let mut skip = [0u8; 18];
                let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
                tokio::time::timeout(wait, s.read_exact(&mut skip))
                    .await
                    .map_err(|_| ProbeError::Timeout("socks5 bind read timed out".to_string()))?
                    .map_err(|e| ProbeError::Internal(format!("socks5 bind read failed: {e}")))?;
            }
            _ => return Err(ProbeError::Internal("bad socks5 atyp".to_string())),
        }

        let http_req = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            current.path,
            current.host_header()
        );
        let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
        tokio::time::timeout(wait, s.write_all(http_req.as_bytes()))
            .await
            .map_err(|_| ProbeError::Timeout("socks5 http write timed out".to_string()))?
            .map_err(|e| ProbeError::Internal(format!("socks5 http write failed: {e}")))?;
        let (total, status, location, _) = read_http_probe_response(&mut s, deadline).await?;
        if is_redirect_status(status) {
            if let Some(loc) = location {
                if hop == MAX_PROBE_REDIRECTS {
                    return Err(ProbeError::Blocked(format!(
                        "too many redirects (max {MAX_PROBE_REDIRECTS})"
                    )));
                }
                current = current.resolve_redirect(&loc)?;
                continue;
            }
        }
        return Ok(total);
    }
    Err(ProbeError::Blocked(format!(
        "too many redirects (max {MAX_PROBE_REDIRECTS})"
    )))
}

pub async fn probe_http_via_edge_pinned(
    accel_addr: &str,
    target_addr: SocketAddr,
    current: &ParsedProbeUrl,
    deadline: Instant,
) -> std::result::Result<(usize, Option<u16>, Option<String>), ProbeError> {
    probe_http_via_edge_pinned_with_auth(accel_addr, target_addr, current, deadline, None).await
}

async fn probe_http_via_edge_pinned_with_auth(
    accel_addr: &str,
    target_addr: SocketAddr,
    current: &ParsedProbeUrl,
    deadline: Instant,
    proxy_auth: Option<&ProxyAuth>,
) -> std::result::Result<(usize, Option<u16>, Option<String>), ProbeError> {
    let connect_addr = normalize_local_probe_addr(accel_addr);
    let pinned_url = build_pinned_edge_url(target_addr, &current.path);

    let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
    let mut s = tokio::time::timeout(wait, TcpStream::connect(&connect_addr))
        .await
        .map_err(|_| ProbeError::Timeout("edge connect timed out".to_string()))?
        .map_err(|e| ProbeError::Internal(format!("edge connect failed: {e}")))?;
    let _ = s.set_nodelay(true);
    let auth_header = proxy_auth
        .map(|a| format!("Proxy-Authorization: {}\r\n", a.basic_auth_header_value()))
        .unwrap_or_default();
    let http_req = format!(
        "GET /fetch?url={pinned_url} HTTP/1.1\r\nHost: {connect_addr}\r\n{auth_header}X-SkyMux-Origin-Host: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        current.host_header()
    );
    let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
    tokio::time::timeout(wait, s.write_all(http_req.as_bytes()))
        .await
        .map_err(|_| ProbeError::Timeout("edge write timed out".to_string()))?
        .map_err(|e| ProbeError::Internal(format!("edge write failed: {e}")))?;
    let (total, status, location, relay_policy_blocked) =
        read_http_probe_response(&mut s, deadline).await?;
    if relay_policy_blocked {
        return Err(ProbeError::Blocked(
            "blocked by relay SSRF egress policy".to_string(),
        ));
    }
    if status == Some(407) {
        return Err(ProbeError::Internal(
            "edge proxy authentication rejected (407)".to_string(),
        ));
    }
    Ok((total, status, location))
}

async fn probe_http_via_edge_with_policy(
    accel_addr: &str,
    initial: &ParsedProbeUrl,
    policy: &EgressPolicy,
    deadline: Instant,
    proxy_auth: Option<&ProxyAuth>,
) -> std::result::Result<usize, ProbeError> {
    let mut current = initial.clone();
    for hop in 0..=MAX_PROBE_REDIRECTS {
        let addrs =
            resolve_and_validate_probe_target_with_deadline(&current, policy, deadline).await?;
        let target_addr = addrs[0];
        let (total, status, location) = probe_http_via_edge_pinned_with_auth(
            accel_addr,
            target_addr,
            &current,
            deadline,
            proxy_auth,
        )
        .await?;
        if is_redirect_status(status) {
            if let Some(loc) = location {
                if hop == MAX_PROBE_REDIRECTS {
                    return Err(ProbeError::Blocked(format!(
                        "too many redirects (max {MAX_PROBE_REDIRECTS})"
                    )));
                }
                current = current.resolve_redirect(&loc)?;
                continue;
            }
        }
        return Ok(total);
    }
    Err(ProbeError::Blocked(format!(
        "too many redirects (max {MAX_PROBE_REDIRECTS})"
    )))
}

fn summarize_probe_samples(
    samples: Vec<f64>,
    total: usize,
    bytes: usize,
    last_error: Option<String>,
) -> AbProbeModeStats {
    let mut sorted = samples.clone();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let p50 = sorted.get(sorted.len() / 2).copied().unwrap_or(0.0);
    let p95 = sorted
        .get(((sorted.len().saturating_sub(1)) * 95) / 100)
        .copied()
        .unwrap_or(0.0);
    AbProbeModeStats {
        ok: samples.len(),
        total,
        samples_ms: samples,
        p50_ms: (p50 * 10.0).round() / 10.0,
        p95_ms: (p95 * 10.0).round() / 10.0,
        bytes,
        last_error,
    }
}

pub async fn run_ab_probe(
    pool: &CarrierPool,
    socks_addr: &str,
    accel_addr: Option<&str>,
    target_url: &str,
    rounds: usize,
) -> Result<AbProbeRun> {
    run_ab_probe_with_policy(
        pool,
        socks_addr,
        accel_addr,
        target_url,
        rounds,
        &EgressPolicy::default(),
    )
    .await
    .map_err(|e| anyhow!("{e}"))
}

fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

pub async fn run_ab_probe_with_policy(
    pool: &CarrierPool,
    socks_addr: &str,
    accel_addr: Option<&str>,
    target_url: &str,
    rounds: usize,
    policy: &EgressPolicy,
) -> std::result::Result<AbProbeRun, ProbeError> {
    run_ab_probe_with_policy_and_deadline(
        pool,
        socks_addr,
        accel_addr,
        target_url,
        rounds,
        policy,
        Instant::now() + DEFAULT_PROBE_TIMEOUT,
    )
    .await
}

pub async fn run_ab_probe_with_policy_and_deadline(
    pool: &CarrierPool,
    socks_addr: &str,
    accel_addr: Option<&str>,
    target_url: &str,
    rounds: usize,
    policy: &EgressPolicy,
    deadline: Instant,
) -> std::result::Result<AbProbeRun, ProbeError> {
    run_ab_probe_with_policy_deadline_and_auth(
        pool, socks_addr, accel_addr, target_url, rounds, policy, deadline, None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_ab_probe_with_policy_deadline_and_auth(
    pool: &CarrierPool,
    socks_addr: &str,
    accel_addr: Option<&str>,
    target_url: &str,
    rounds: usize,
    policy: &EgressPolicy,
    deadline: Instant,
    proxy_auth: Option<&ProxyAuth>,
) -> std::result::Result<AbProbeRun, ProbeError> {
    if rounds == 0 || rounds > MAX_PROBE_ROUNDS {
        return Err(ProbeError::BadRequest(format!(
            "rounds must be between 1 and {MAX_PROBE_ROUNDS}"
        )));
    }
    let parsed = parse_probe_url(target_url)?;
    // Validate initial destination (including DNS-resolved addresses) before any trial starts.
    resolve_and_validate_probe_target_with_deadline(&parsed, policy, deadline).await?;
    let canonical_target = parsed.canonical_url();

    let mut direct_ms = Vec::new();
    let mut direct_bytes = 0usize;
    let mut direct_err = None;

    let mut socks_ms = Vec::new();
    let mut socks_bytes = 0usize;
    let mut socks_err = None;

    let mut edge_ms = Vec::new();
    let mut edge_bytes = 0usize;
    let mut edge_err = None;

    // Interleaved ABABAB trials so changing satellite/Wi-Fi conditions hit every mode equally
    for _ in 0..rounds {
        let t0 = Instant::now();
        match probe_http_direct_with_policy(&parsed, policy, deadline).await {
            Ok(n) => {
                direct_ms.push((t0.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0);
                direct_bytes += n;
            }
            Err(e @ ProbeError::Blocked(_))
            | Err(e @ ProbeError::BadRequest(_))
            | Err(e @ ProbeError::Timeout(_)) => return Err(e),
            Err(e) => direct_err = Some(scrub_endpoint_identifiers(&e.to_string())),
        }

        let t1 = Instant::now();
        match probe_http_via_socks_with_policy_and_auth(
            socks_addr, &parsed, policy, deadline, proxy_auth,
        )
        .await
        {
            Ok(n) => {
                socks_ms.push((t1.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0);
                socks_bytes += n;
            }
            Err(e @ ProbeError::Blocked(_))
            | Err(e @ ProbeError::BadRequest(_))
            | Err(e @ ProbeError::Timeout(_)) => return Err(e),
            Err(e) => socks_err = Some(scrub_endpoint_identifiers(&e.to_string())),
        }

        if let Some(a_addr) = accel_addr {
            let t2 = Instant::now();
            match probe_http_via_edge_with_policy(a_addr, &parsed, policy, deadline, proxy_auth)
                .await
            {
                Ok(n) => {
                    edge_ms.push((t2.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0);
                    edge_bytes += n;
                }
                Err(e @ ProbeError::Blocked(_))
                | Err(e @ ProbeError::BadRequest(_))
                | Err(e @ ProbeError::Timeout(_)) => {
                    return Err(e);
                }
                Err(e) => edge_err = Some(scrub_endpoint_identifiers(&e.to_string())),
            }
        }
    }

    let baseline_direct = summarize_probe_samples(direct_ms, rounds, direct_bytes, direct_err);
    let skymux_socks_e2e = summarize_probe_samples(socks_ms, rounds, socks_bytes, socks_err);
    let skymux_edge_1rtt =
        accel_addr.map(|_| summarize_probe_samples(edge_ms, rounds, edge_bytes, edge_err));

    let socks_vs_direct_speedup = if baseline_direct.p50_ms > 0.0 && skymux_socks_e2e.p50_ms > 0.0 {
        Some(((baseline_direct.p50_ms / skymux_socks_e2e.p50_ms) * 100.0).round() / 100.0)
    } else {
        None
    };
    let edge_vs_direct_speedup = skymux_edge_1rtt.as_ref().and_then(|e| {
        if baseline_direct.p50_ms > 0.0 && e.p50_ms > 0.0 {
            Some(((baseline_direct.p50_ms / e.p50_ms) * 100.0).round() / 100.0)
        } else {
            None
        }
    });

    let ts_unix_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;

    let run = AbProbeRun {
        ts_unix_ms,
        target_url: canonical_target,
        rounds,
        baseline_direct,
        skymux_socks_e2e,
        skymux_edge_1rtt,
        socks_vs_direct_speedup,
        edge_vs_direct_speedup,
    };
    pool.record_ab_probe(run.clone()).await;
    pool.record_event(
        "ab_probe",
        None,
        format!(
            "direct={}ms socks={}ms edge={}ms",
            run.baseline_direct.p50_ms,
            run.skymux_socks_e2e.p50_ms,
            run.skymux_edge_1rtt
                .as_ref()
                .map(|e| e.p50_ms)
                .unwrap_or(0.0)
        ),
    )
    .await;
    Ok(run)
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

fn is_control_authorized(headers: &[(String, String)], expected_token: Option<&str>) -> bool {
    let Some(expected) = expected_token else {
        return true;
    };
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("authorization") {
            if let Some((scheme, token)) = v.trim().split_once(' ') {
                if scheme.eq_ignore_ascii_case("bearer")
                    && constant_time_eq(token.trim().as_bytes(), expected.as_bytes())
                {
                    return true;
                }
            }
        } else if k.eq_ignore_ascii_case("x-skymux-token")
            && constant_time_eq(v.trim().as_bytes(), expected.as_bytes())
        {
            return true;
        }
    }
    false
}

fn is_sensitive_control_path(path: &str) -> bool {
    matches!(
        path,
        "/status"
            | "/metrics"
            | "/diagnostics/bundle"
            | "/diagnostics/probe"
            | "/lan-share/credentials"
    )
}

fn scrub_secret_str(
    input: &str,
    proxy_auth: Option<&ProxyAuth>,
    control_auth_token: Option<&str>,
) -> String {
    let mut out = input.to_string();
    if let Some(auth) = proxy_auth {
        let mut basic_header = auth.basic_auth_header_value();
        if let Some(b64_part) = basic_header.strip_prefix("Basic ") {
            out = out.replace(&basic_header, "Basic <redacted-proxy-auth>");
            out = out.replace(b64_part, "<redacted-proxy-auth>");
        }
        basic_header.zeroize();

        let mut pair = format!("{}:{}", auth.username, auth.password);
        out = out.replace(&pair, "<redacted-proxy-auth>");
        pair.zeroize();

        if !auth.password.is_empty() {
            out = out.replace(&auth.password, "<redacted-secret>");
        }
    }
    if let Some(tok) = control_auth_token {
        if !tok.is_empty() {
            out = out.replace(tok, "<redacted-token>");
        }
    }
    out
}

fn scrub_diagnostic_bundle(
    bundle: &mut skymux_core::DiagnosticBundle,
    proxy_auth: Option<&ProxyAuth>,
    control_auth_token: Option<&str>,
) {
    if proxy_auth.is_none() && control_auth_token.is_none() {
        return;
    }
    bundle.metrics.relay_addr =
        scrub_secret_str(&bundle.metrics.relay_addr, proxy_auth, control_auth_token);
    for ev in &mut bundle.events {
        ev.detail = scrub_secret_str(&ev.detail, proxy_auth, control_auth_token);
    }
    for probe in &mut bundle.ab_probes {
        probe.target_url = scrub_secret_str(&probe.target_url, proxy_auth, control_auth_token);
        if let Some(ref mut err) = probe.baseline_direct.last_error {
            *err = scrub_secret_str(err, proxy_auth, control_auth_token);
        }
        if let Some(ref mut err) = probe.skymux_socks_e2e.last_error {
            *err = scrub_secret_str(err, proxy_auth, control_auth_token);
        }
        if let Some(ref mut edge) = probe.skymux_edge_1rtt {
            if let Some(ref mut err) = edge.last_error {
                *err = scrub_secret_str(err, proxy_auth, control_auth_token);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedAuthority {
    host: String,
    port: Option<u16>,
}

fn parse_authority(raw: &str) -> Option<ParsedAuthority> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return None;
    }
    if let Some(after_open) = trimmed.strip_prefix('[') {
        let close_idx = after_open.find(']')?;
        let ip_part = &after_open[..close_idx];
        let rest = &after_open[close_idx + 1..];
        let port = if rest.is_empty() {
            None
        } else {
            let port_str = rest.strip_prefix(':')?;
            let p = port_str.parse::<u16>().ok()?;
            if p == 0 {
                return None;
            }
            Some(p)
        };
        let v6 = ip_part.parse::<Ipv6Addr>().ok()?;
        return Some(ParsedAuthority {
            host: format!("[{v6}]"),
            port,
        });
    }

    // Reject bare IPv6 without brackets in Host/Origin (ambiguous with port).
    if trimmed.matches(':').count() > 1 {
        return None;
    }

    let (host_part, port) = match trimmed.rsplit_once(':') {
        Some((h, port_str)) => {
            let p = port_str.parse::<u16>().ok()?;
            if p == 0 {
                return None;
            }
            (h, Some(p))
        }
        None => (trimmed, None),
    };

    if let Ok(v4) = host_part.parse::<Ipv4Addr>() {
        return Some(ParsedAuthority {
            host: v4.to_string(),
            port,
        });
    }
    if is_valid_hostname(host_part) {
        return Some(ParsedAuthority {
            host: host_part.to_ascii_lowercase(),
            port,
        });
    }
    None
}

fn is_lan_or_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private(),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_lan_or_private_ip(IpAddr::V4(v4));
            }
            v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

fn is_trusted_control_authority(
    auth: &ParsedAuthority,
    bound_addr: SocketAddr,
    allow_lan_host: bool,
) -> bool {
    let bare = auth
        .host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(auth.host.as_str());

    if bare.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if let Ok(ip) = bare.parse::<IpAddr>() {
        if is_loopback_ip(ip) {
            return true;
        }
        if allow_lan_host || !is_loopback_ip(bound_addr.ip()) {
            if !bound_addr.ip().is_unspecified() && ip == bound_addr.ip() {
                return true;
            }
            if is_lan_or_private_ip(ip) {
                return true;
            }
        }
        return false;
    }
    if (allow_lan_host || !is_loopback_ip(bound_addr.ip())) && bare.ends_with(".local") {
        return true;
    }
    false
}

fn validate_control_host(
    headers: &[(String, String)],
    bound_addr: SocketAddr,
    allow_lan_host: bool,
) -> Option<ParsedAuthority> {
    let mut host_values = headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("host"))
        .map(|(_, v)| v.as_str());
    let raw_host = host_values.next()?;
    // Reject duplicate Host headers to prevent request-smuggling / DNS-rebinding ambiguity.
    if host_values.next().is_some() {
        return None;
    }
    let parsed = parse_authority(raw_host)?;
    if is_trusted_control_authority(&parsed, bound_addr, allow_lan_host) {
        Some(parsed)
    } else {
        None
    }
}

fn parse_origin_header(raw: &str) -> Option<(u16, ParsedAuthority)> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("null") {
        return None;
    }
    let (default_port, rest) = if let Some(r) = trimmed.strip_prefix("http://") {
        (80u16, r)
    } else if let Some(r) = trimmed.strip_prefix("https://") {
        (443u16, r)
    } else {
        return None;
    };
    if rest.contains('/') || rest.contains('?') || rest.contains('#') || rest.contains('@') {
        return None;
    }
    let auth = parse_authority(rest)?;
    Some((default_port, auth))
}

fn origin_matches_host(raw_origin: &str, host: &ParsedAuthority) -> bool {
    let Some((default_port, origin_auth)) = parse_origin_header(raw_origin) else {
        return false;
    };
    if origin_auth.host != host.host {
        return false;
    }
    let origin_port = origin_auth.port.unwrap_or(default_port);
    match host.port {
        Some(req_port) => origin_port == req_port,
        None => origin_auth.port.is_none() || origin_port == default_port,
    }
}

fn is_control_csrf_safe(headers: &[(String, String)], host: &ParsedAuthority) -> bool {
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("sec-fetch-site") {
            let val = v.trim();
            if !val.eq_ignore_ascii_case("same-origin") && !val.eq_ignore_ascii_case("none") {
                return false;
            }
        }
    }
    let mut origin_seen = false;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("origin") {
            if origin_seen {
                return false;
            }
            origin_seen = true;
            if !origin_matches_host(v, host) {
                return false;
            }
        }
    }
    true
}

fn is_valid_hostname(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && label.as_bytes()[0].is_ascii_alphanumeric()
            && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

fn sanitize_pac_host(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return "127.0.0.1".to_string();
    }

    if let Some(after_open) = trimmed.strip_prefix('[') {
        let Some(close_idx) = after_open.find(']') else {
            return "127.0.0.1".to_string();
        };
        let ip_part = &after_open[..close_idx];
        let rest = &after_open[close_idx + 1..];
        if !rest.is_empty() {
            let Some(port_str) = rest.strip_prefix(':') else {
                return "127.0.0.1".to_string();
            };
            if port_str.parse::<u16>().ok().filter(|&p| p > 0).is_none() {
                return "127.0.0.1".to_string();
            }
        }
        return match ip_part.parse::<Ipv6Addr>() {
            Ok(v6) => format!("[{v6}]"),
            Err(_) => "127.0.0.1".to_string(),
        };
    }

    if let Ok(v6) = trimmed.parse::<Ipv6Addr>() {
        return format!("[{v6}]");
    }

    let host_part = match trimmed.rsplit_once(':') {
        Some((h, port_str)) => {
            if port_str.parse::<u16>().ok().filter(|&p| p > 0).is_none() {
                return "127.0.0.1".to_string();
            }
            h
        }
        None => trimmed,
    };

    if let Ok(v4) = host_part.parse::<Ipv4Addr>() {
        return v4.to_string();
    }
    if is_valid_hostname(host_part) {
        return host_part.to_string();
    }
    "127.0.0.1".to_string()
}

fn parse_probe_query(query: Option<&str>) -> std::result::Result<(String, usize), ProbeError> {
    let mut target_url = DEFAULT_PROBE_URL.to_string();
    let mut rounds = 3usize;
    if let Some(q) = query {
        for pair in q.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = pair.split_once('=').ok_or_else(|| {
                ProbeError::BadRequest("malformed query parameter in probe request".to_string())
            })?;
            match k {
                "url" => {
                    if v.is_empty() {
                        return Err(ProbeError::BadRequest(
                            "url query parameter must not be empty".to_string(),
                        ));
                    }
                    target_url = percent_decode(v)?;
                }
                "rounds" => {
                    rounds = v.parse::<usize>().map_err(|_| {
                        ProbeError::BadRequest("rounds must be a positive integer".to_string())
                    })?;
                    if rounds == 0 || rounds > MAX_PROBE_ROUNDS {
                        return Err(ProbeError::BadRequest(format!(
                            "rounds must be between 1 and {MAX_PROBE_ROUNDS}"
                        )));
                    }
                }
                _ => {
                    return Err(ProbeError::BadRequest(format!(
                        "unsupported probe query parameter: {k}"
                    )));
                }
            }
        }
    }
    Ok((target_url, rounds))
}

async fn read_control_http_request<S>(
    stream: &mut S,
    header_timeout: Duration,
) -> Result<Option<(String, String, Vec<(String, String)>)>>
where
    S: AsyncRead + Unpin,
{
    let deadline = Instant::now() + header_timeout;
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(anyhow!("control request header read timed out"));
        }
        let n = tokio::time::timeout(remaining, stream.read(&mut chunk)).await??;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() >= MAX_CONTROL_HEADER_BYTES {
            break;
        }
    }
    if buf.is_empty() {
        return Ok(None);
    }
    let header_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(buf.len());
    let req_head = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = req_head.lines();
    let Some(req_line) = lines.next() else {
        return Ok(None);
    };
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let raw_target = parts.next().unwrap_or("/").to_string();
    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    Ok(Some((method, raw_target, headers)))
}

async fn write_control_response<S>(
    stream: &mut S,
    status: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &str,
) -> Result<()>
where
    S: AsyncWrite + Unpin,
{
    let csp = if content_type.starts_with("text/html") {
        "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"
    } else {
        "default-src 'none'; frame-ancestors 'none'"
    };
    let mut resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: {csp}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        resp.push_str(k);
        resp.push_str(": ");
        resp.push_str(v);
        resp.push_str("\r\n");
    }
    resp.push_str("\r\n");
    resp.push_str(body);
    tokio::time::timeout(Duration::from_secs(5), async {
        stream.write_all(resp.as_bytes()).await?;
        stream.flush().await?;
        let _ = stream.shutdown().await;
        Ok::<(), std::io::Error>(())
    })
    .await??;
    Ok(())
}

async fn handle_control_http<S>(
    mut stream: S,
    peer_ip: IpAddr,
    state: Arc<ControlServerState>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let Some((method, raw_target, headers)) =
        read_control_http_request(&mut stream, state.header_timeout).await?
    else {
        return Ok(());
    };
    if let Err(retry_after) = state.rate_limiter.check_and_record(peer_ip) {
        let retry_str = retry_after.to_string();
        return write_control_response(
            &mut stream,
            "429 Too Many Requests",
            "application/json",
            &[("Retry-After", &retry_str)],
            "{\"error\":\"rate limit exceeded\"}\n",
        )
        .await;
    }
    let (path, query) = match raw_target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (raw_target.as_str(), None),
    };
    let allow_lan_host = path == "/proxy.pac" && method.eq_ignore_ascii_case("GET");
    let Some(validated_host) = validate_control_host(&headers, state.bound_addr, allow_lan_host)
    else {
        return write_control_response(
            &mut stream,
            "403 Forbidden",
            "application/json",
            &[],
            "{\"error\":\"untrusted host header\"}\n",
        )
        .await;
    };
    let is_sensitive = is_sensitive_control_path(path);
    let requires_csrf_check = is_sensitive
        || (!method.eq_ignore_ascii_case("GET") && !method.eq_ignore_ascii_case("HEAD"));
    if requires_csrf_check && !is_control_csrf_safe(&headers, &validated_host) {
        return write_control_response(
            &mut stream,
            "403 Forbidden",
            "application/json",
            &[],
            "{\"error\":\"cross-site request blocked\"}\n",
        )
        .await;
    }
    if is_sensitive
        && !is_control_authorized(&headers, state.auth_token.as_deref().map(String::as_str))
    {
        return write_control_response(
            &mut stream,
            "401 Unauthorized",
            "application/json",
            &[("WWW-Authenticate", "Bearer realm=\"skymux-control\"")],
            "{\"error\":\"unauthorized\"}\n",
        )
        .await;
    }
    let host_header = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("host"))
        .map(|(_, v)| sanitize_pac_host(v))
        .unwrap_or_else(|| "127.0.0.1".to_string());

    match path {
        "/" | "/index.html" => {
            if !method.eq_ignore_ascii_case("GET") && !method.eq_ignore_ascii_case("HEAD") {
                return write_control_response(
                    &mut stream,
                    "405 Method Not Allowed",
                    "application/json",
                    &[("Allow", "GET, HEAD")],
                    "{\"error\":\"method not allowed\"}\n",
                )
                .await;
            }
            write_control_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                &[],
                FLIGHT_DECK_HTML,
            )
            .await
        }
        "/health" => {
            write_control_response(
                &mut stream,
                "200 OK",
                "application/json",
                &[],
                "{\"ok\":true}\n",
            )
            .await
        }
        "/status" => {
            let m = state.pool.metrics().await;
            let lan_ips = resolve_lan_share_ips(&state);
            let resp = StatusResponse {
                metrics: m,
                lan_share: LanShareStatus {
                    enabled: state.lan_share_enabled,
                    proxy_auth_enabled: state.proxy_auth.is_some(),
                    socks_port: state.socks_proxy_port,
                    http_port: state.http_proxy_port,
                    accel_port: state.accel_proxy_port,
                    lan_ips,
                },
            };
            let body = serde_json::to_string_pretty(&resp)?;
            write_control_response(&mut stream, "200 OK", "application/json", &[], &body).await
        }
        "/metrics" => {
            let m = state.pool.metrics().await;
            let body = serde_json::to_string_pretty(&m)?;
            write_control_response(&mut stream, "200 OK", "application/json", &[], &body).await
        }
        "/lan-share/credentials" => {
            if !method.eq_ignore_ascii_case("GET") {
                return write_control_response(
                    &mut stream,
                    "405 Method Not Allowed",
                    "application/json",
                    &[("Allow", "GET")],
                    "{\"error\":\"method not allowed; use GET\"}\n",
                )
                .await;
            }
            if !state.lan_share_enabled {
                return write_control_response(
                    &mut stream,
                    "404 Not Found",
                    "application/json",
                    &[],
                    "{\"error\":\"lan sharing is not enabled\"}\n",
                )
                .await;
            }
            let lan_ips = resolve_lan_share_ips(&state);
            let resp = LanShareCredentialsResponse {
                enabled: state.lan_share_enabled,
                proxy_auth_enabled: state.proxy_auth.is_some(),
                socks_port: state.socks_proxy_port,
                http_port: state.http_proxy_port,
                accel_port: state.accel_proxy_port,
                lan_ips,
                username: state.proxy_auth.as_deref().map(|a| a.username.as_str()),
                password: state.proxy_auth.as_deref().map(|a| a.password.as_str()),
            };
            let mut body = serde_json::to_string_pretty(&resp)?;
            let res =
                write_control_response(&mut stream, "200 OK", "application/json", &[], &body).await;
            body.zeroize();
            res
        }
        "/diagnostics/bundle" => {
            let mut bundle = state.pool.diagnostic_bundle().await;
            scrub_diagnostic_bundle(
                &mut bundle,
                state.proxy_auth.as_deref(),
                state.auth_token.as_deref().map(String::as_str),
            );
            let body = serde_json::to_string_pretty(&bundle)?;
            write_control_response(&mut stream, "200 OK", "application/json", &[], &body).await
        }
        "/diagnostics/probe" => {
            if !method.eq_ignore_ascii_case("POST") {
                return write_control_response(
                    &mut stream,
                    "405 Method Not Allowed",
                    "application/json",
                    &[("Allow", "POST")],
                    "{\"error\":\"method not allowed; use POST\"}\n",
                )
                .await;
            }
            let (target_url, rounds) = match parse_probe_query(query) {
                Ok(v) => v,
                Err(e) => {
                    let body = serde_json::json!({ "error": e.to_string() }).to_string();
                    return write_control_response(
                        &mut stream,
                        "400 Bad Request",
                        "application/json",
                        &[],
                        &body,
                    )
                    .await;
                }
            };
            let parsed = match parse_probe_url(&target_url) {
                Ok(p) => p,
                Err(e) => {
                    let body = serde_json::json!({ "error": e.to_string() }).to_string();
                    return write_control_response(
                        &mut stream,
                        "400 Bad Request",
                        "application/json",
                        &[],
                        &body,
                    )
                    .await;
                }
            };
            let deadline = Instant::now() + state.probe_timeout;
            if let Err(e) = resolve_and_validate_probe_target_with_deadline(
                &parsed,
                &state.probe_egress_policy,
                deadline,
            )
            .await
            {
                let (status, body) = match e {
                    ProbeError::Blocked(msg) => (
                        "403 Forbidden",
                        serde_json::json!({ "error": msg }).to_string(),
                    ),
                    ProbeError::BadRequest(msg) => (
                        "400 Bad Request",
                        serde_json::json!({ "error": msg }).to_string(),
                    ),
                    ProbeError::Busy(msg) => (
                        "429 Too Many Requests",
                        serde_json::json!({ "error": msg }).to_string(),
                    ),
                    ProbeError::Timeout(msg) => (
                        "504 Gateway Timeout",
                        serde_json::json!({ "error": msg }).to_string(),
                    ),
                    ProbeError::Internal(msg) => (
                        "502 Bad Gateway",
                        serde_json::json!({ "error": msg }).to_string(),
                    ),
                };
                return write_control_response(&mut stream, status, "application/json", &[], &body)
                    .await;
            }

            let Ok(permit) = state.probe_semaphore.clone().try_acquire_owned() else {
                return write_control_response(
                    &mut stream,
                    "429 Too Many Requests",
                    "application/json",
                    &[("Retry-After", "5")],
                    "{\"error\":\"too many concurrent probe requests\"}\n",
                )
                .await;
            };

            let probe_result = match tokio::time::timeout(
                deadline.saturating_duration_since(Instant::now()),
                run_ab_probe_with_policy_deadline_and_auth(
                    &state.pool,
                    &state.socks_addr,
                    state.accel_addr.as_deref(),
                    &target_url,
                    rounds,
                    &state.probe_egress_policy,
                    deadline,
                    state.proxy_auth.as_deref(),
                ),
            )
            .await
            {
                Ok(res) => res,
                Err(_) => Err(ProbeError::Timeout(
                    "diagnostic probe exceeded total deadline".to_string(),
                )),
            };
            drop(permit);

            match probe_result {
                Ok(run) => {
                    let body = serde_json::to_string_pretty(&run)?;
                    write_control_response(&mut stream, "200 OK", "application/json", &[], &body)
                        .await
                }
                Err(ProbeError::BadRequest(msg)) => {
                    let body = serde_json::json!({ "error": msg }).to_string();
                    write_control_response(
                        &mut stream,
                        "400 Bad Request",
                        "application/json",
                        &[],
                        &body,
                    )
                    .await
                }
                Err(ProbeError::Blocked(msg)) => {
                    let body = serde_json::json!({ "error": msg }).to_string();
                    write_control_response(
                        &mut stream,
                        "403 Forbidden",
                        "application/json",
                        &[],
                        &body,
                    )
                    .await
                }
                Err(ProbeError::Busy(msg)) => {
                    let body = serde_json::json!({ "error": msg }).to_string();
                    write_control_response(
                        &mut stream,
                        "429 Too Many Requests",
                        "application/json",
                        &[("Retry-After", "5")],
                        &body,
                    )
                    .await
                }
                Err(ProbeError::Timeout(msg)) => {
                    let body = serde_json::json!({ "error": msg }).to_string();
                    write_control_response(
                        &mut stream,
                        "504 Gateway Timeout",
                        "application/json",
                        &[],
                        &body,
                    )
                    .await
                }
                Err(ProbeError::Internal(msg)) => {
                    let body = serde_json::json!({ "error": scrub_endpoint_identifiers(&msg) })
                        .to_string();
                    write_control_response(
                        &mut stream,
                        "500 Internal Server Error",
                        "application/json",
                        &[],
                        &body,
                    )
                    .await
                }
            }
        }
        "/proxy.pac" => {
            // Universal Android / iOS / macOS / Windows PAC with automatic airline captive-portal bypass!
            let pac = format!(
                r#"function FindProxyForURL(url, host) {{
  if (isPlainHostName(host) ||
      shExpMatch(host, "localhost") ||
      shExpMatch(host, "127.*") ||
      shExpMatch(host, "10.*") ||
      shExpMatch(host, "192.168.*") ||
      shExpMatch(host, "172.16.*") ||
      shExpMatch(host, "*.local") ||
      dnsDomainIs(host, "captive.apple.com") ||
      dnsDomainIs(host, "connectivitycheck.gstatic.com") ||
      dnsDomainIs(host, "clients3.google.com") ||
      dnsDomainIs(host, "msftconnecttest.com") ||
      shExpMatch(host, "*.gogoinflight.com") ||
      shExpMatch(host, "*.viasat.com") ||
      shExpMatch(host, "*.panasonic.aero") ||
      shExpMatch(host, "*.inflightinternet.com") ||
      shExpMatch(host, "*.aainflight.com") ||
      shExpMatch(host, "*.unitedwifi.com") ||
      shExpMatch(host, "*.deltawifi.com")) {{
    return "DIRECT";
  }}
  return "PROXY {host_header}:{}; DIRECT";
}}
"#,
                state.http_proxy_port
            );
            write_control_response(
                &mut stream,
                "200 OK",
                "application/x-ns-proxy-autoconfig",
                &[],
                &pac,
            )
            .await
        }
        _ => {
            write_control_response(
                &mut stream,
                "404 Not Found",
                "application/json",
                &[],
                "{\"error\":\"not found\"}\n",
            )
            .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn probe_url_parser_handles_valid_and_malicious_inputs() {
        let p = parse_probe_url("http://1.1.1.1/cdn-cgi/trace").unwrap();
        assert_eq!(p.host, "1.1.1.1");
        assert_eq!(p.port, 80);
        assert_eq!(p.path, "/cdn-cgi/trace");

        let v6 = parse_probe_url("http://[2606:4700:4700::1111]:8080/ping?a=1").unwrap();
        assert_eq!(v6.host, "2606:4700:4700::1111");
        assert_eq!(v6.port, 8080);
        assert_eq!(v6.path, "/ping?a=1");
        assert_eq!(
            v6.canonical_url(),
            "http://[2606:4700:4700::1111]:8080/ping?a=1"
        );

        assert!(parse_probe_url("https://1.1.1.1/").is_err());
        assert!(parse_probe_url("file:///etc/passwd").is_err());
        assert!(parse_probe_url("http://1.1.1.1@127.0.0.1/").is_err());
        assert!(parse_probe_url("http://1.1.1.1:0/").is_err());
        assert!(parse_probe_url("http://1.1.1.1/a\r\nX-Injected: 1").is_err());
        assert!(parse_probe_url("http://::1/").is_err());
    }

    #[tokio::test]
    async fn egress_policy_rejects_loopback_metadata_and_private_v4_v6() {
        let policy = EgressPolicy::default();
        let blocked_urls = [
            // Loopback IPv4 & IPv6 & localhost
            "http://127.0.0.1/",
            "http://127.0.0.2:8080/secret",
            "http://localhost/status",
            "http://sub.localhost/status",
            "http://[::1]/",
            "http://[::ffff:127.0.0.1]/",
            // Cloud metadata & link-local
            "http://169.254.169.254/latest/meta-data/",
            "http://[::ffff:169.254.169.254]/latest/meta-data/",
            "http://[fd00:ec2::254]/latest/meta-data/",
            "http://100.100.100.200/latest/meta-data/",
            // Private IPv4 & CGNAT & unspecified
            "http://10.0.0.1/",
            "http://172.16.0.1/",
            "http://192.168.1.1/",
            "http://100.64.0.1/",
            "http://0.0.0.0/",
            // Private IPv6 ULA, link-local, unspecified, IPv4-mapped private
            "http://[fc00::1]/",
            "http://[fd12:3456::1]/",
            "http://[fe80::1]/",
            "http://[::]/",
            "http://[::ffff:10.0.0.1]/",
            "http://[::ffff:192.168.1.1]/",
        ];

        for url in blocked_urls {
            let parsed = parse_probe_url(url).unwrap_or_else(|e| panic!("parse {url}: {e}"));
            let res = resolve_and_validate_probe_target(&parsed, &policy).await;
            assert!(
                matches!(res, Err(ProbeError::Blocked(_))),
                "expected {url} to be blocked, got {res:?}"
            );
        }

        // Public IPv4 and IPv6 literals remain allowed
        for ok_url in [
            "http://1.1.1.1/cdn-cgi/trace",
            "http://[2606:4700:4700::1111]/",
        ] {
            let parsed = parse_probe_url(ok_url).unwrap();
            let res = resolve_and_validate_probe_target(&parsed, &policy).await;
            assert!(res.is_ok(), "expected {ok_url} to be allowed, got {res:?}");
        }
    }

    #[test]
    fn validate_egress_addrs_blocks_private_loopback_and_mixed_dns() {
        let policy = EgressPolicy::default();
        assert!(matches!(
            validate_egress_addrs(&policy, &[]),
            Err(ProbeError::Internal(_))
        ));

        let public_v4: SocketAddr = "1.1.1.1:80".parse().unwrap();
        let public_v4_alt: SocketAddr = "93.184.216.34:80".parse().unwrap();
        let public_v6: SocketAddr = "[2606:4700:4700::1111]:80".parse().unwrap();

        // Single-record and dual-stack all-public DNS responses are allowed.
        assert!(validate_egress_addrs(&policy, &[public_v4]).is_ok());
        assert!(validate_egress_addrs(&policy, &[public_v6]).is_ok());
        assert!(validate_egress_addrs(&policy, &[public_v4, public_v6]).is_ok());

        // Mixed public + loopback, metadata, or private IPv4/IPv6 records must be rejected
        // regardless of position in the DNS answer list.
        let blocked_addrs: &[&str] = &[
            // Loopback IPv4, IPv6, and IPv4-mapped IPv6
            "127.0.0.1:80",
            "127.0.0.2:80",
            "[::1]:80",
            "[::ffff:127.0.0.1]:80",
            // Cloud metadata & link-local (IPv4, IPv6, IPv4-mapped)
            "169.254.169.254:80",
            "[::ffff:169.254.169.254]:80",
            "[fd00:ec2::254]:80",
            "100.100.100.200:80",
            // Private IPv4 (RFC1918, CGNAT, unspecified)
            "10.0.0.1:80",
            "172.16.0.1:80",
            "192.168.1.1:80",
            "100.64.0.1:80",
            "0.0.0.0:80",
            // Private IPv6 (ULA, link-local, unspecified, IPv4-mapped private)
            "[fc00::1]:80",
            "[fd12:3456::1]:80",
            "[fe80::1]:80",
            "[::]:80",
            "[::ffff:10.0.0.1]:80",
            "[::ffff:192.168.1.1]:80",
        ];

        for blocked_str in blocked_addrs {
            let blocked: SocketAddr = blocked_str.parse().unwrap();
            let cases = [
                vec![public_v4, blocked],
                vec![blocked, public_v4],
                vec![public_v6, blocked],
                vec![public_v4_alt, blocked, public_v6],
            ];
            for addrs in cases {
                let res = validate_egress_addrs(&policy, &addrs);
                assert!(
                    matches!(res, Err(ProbeError::Blocked(_))),
                    "expected mixed DNS response {addrs:?} to be blocked, got {res:?}"
                );
            }
        }

        // Loopback-only relaxation still rejects mixed public + metadata/private addresses.
        let loopback_only = EgressPolicy {
            allow_loopback: true,
            allow_private: false,
            allowed_ports: None,
        };
        assert!(validate_egress_addrs(
            &loopback_only,
            &[public_v4, "127.0.0.1:80".parse().unwrap()]
        )
        .is_ok());
        assert!(
            validate_egress_addrs(&loopback_only, &[public_v6, "[::1]:80".parse().unwrap()])
                .is_ok()
        );
        assert!(matches!(
            validate_egress_addrs(
                &loopback_only,
                &[public_v4, "169.254.169.254:80".parse().unwrap()]
            ),
            Err(ProbeError::Blocked(_))
        ));
        assert!(matches!(
            validate_egress_addrs(
                &loopback_only,
                &[public_v6, "[fd00::1]:80".parse().unwrap()]
            ),
            Err(ProbeError::Blocked(_))
        ));

        // Port restrictions apply to every address in a multi-record list.
        let port_80_only = EgressPolicy {
            allow_loopback: false,
            allow_private: false,
            allowed_ports: Some(vec![80]),
        };
        assert!(validate_egress_addrs(&port_80_only, &[public_v4, public_v6]).is_ok());
        assert!(matches!(
            validate_egress_addrs(
                &port_80_only,
                &[public_v4, "93.184.216.34:8080".parse().unwrap()]
            ),
            Err(ProbeError::Blocked(_))
        ));
    }

    #[tokio::test]
    async fn resolve_and_validate_probe_target_blocks_mixed_dns_records_deterministically() {
        let policy = EgressPolicy::default();
        let deadline = Instant::now() + Duration::from_secs(5);
        let parsed = parse_probe_url("http://dual-stack.example.test/status").unwrap();

        // All-public dual-stack resolution succeeds and preserves returned addresses.
        let public_addrs: Vec<SocketAddr> = vec![
            "1.1.1.1:80".parse().unwrap(),
            "[2606:4700:4700::1111]:80".parse().unwrap(),
        ];
        let expected = public_addrs.clone();
        let resolved = resolve_and_validate_probe_target_with_resolver(
            &parsed,
            &policy,
            deadline,
            move |_host, _port| async move { Ok(public_addrs) },
        )
        .await
        .expect("all-public dual-stack response should be allowed");
        assert_eq!(resolved, expected);

        // Mixed public + blocked responses (loopback, metadata, private IPv4/IPv6) are rejected.
        let mixed_cases: &[(&str, &[&str])] = &[
            ("public-v4 + loopback-v4", &["1.1.1.1:80", "127.0.0.1:80"]),
            ("public-v4 + loopback-v6", &["1.1.1.1:80", "[::1]:80"]),
            (
                "public-v6 + mapped-loopback",
                &["[2606:4700:4700::1111]:80", "[::ffff:127.0.0.1]:80"],
            ),
            (
                "public-v4 + metadata-v4",
                &["1.1.1.1:80", "169.254.169.254:80"],
            ),
            (
                "public-v4 + metadata-v6",
                &["1.1.1.1:80", "[fd00:ec2::254]:80"],
            ),
            (
                "public-v6 + private-v4",
                &["[2606:4700:4700::1111]:80", "10.0.0.1:80"],
            ),
            (
                "public-v4 + private-v6-ula",
                &["1.1.1.1:80", "[fd12:3456::1]:80"],
            ),
            (
                "public-v4 + private-v6-link-local",
                &["1.1.1.1:80", "[fe80::1]:80"],
            ),
            ("public-v4 + cgnat", &["93.184.216.34:80", "100.64.0.1:80"]),
        ];

        for (label, raw_addrs) in mixed_cases {
            let addrs: Vec<SocketAddr> = raw_addrs.iter().map(|s| s.parse().unwrap()).collect();
            let res = resolve_and_validate_probe_target_with_resolver(
                &parsed,
                &policy,
                deadline,
                move |_host, _port| async move { Ok(addrs) },
            )
            .await;
            assert!(
                matches!(res, Err(ProbeError::Blocked(_))),
                "case {label}: expected ProbeError::Blocked, got {res:?}"
            );
        }

        // Empty DNS response returns ProbeError::Internal.
        let empty_res = resolve_and_validate_probe_target_with_resolver(
            &parsed,
            &policy,
            deadline,
            |_host, _port| async move { Ok(Vec::new()) },
        )
        .await;
        assert!(matches!(empty_res, Err(ProbeError::Internal(_))));

        // Localhost hostnames are blocked before invoking the resolver.
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_bg = calls.clone();
        let localhost_parsed = parse_probe_url("http://sub.localhost/status").unwrap();
        let localhost_res = resolve_and_validate_probe_target_with_resolver(
            &localhost_parsed,
            &policy,
            deadline,
            move |_host, _port| async move {
                calls_bg.fetch_add(1, Ordering::SeqCst);
                Ok(vec!["1.1.1.1:80".parse().unwrap()])
            },
        )
        .await;
        assert!(matches!(localhost_res, Err(ProbeError::Blocked(_))));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "localhost must be rejected before DNS resolution"
        );
    }

    #[tokio::test]
    async fn probe_http_direct_with_policy_blocks_ssrf_targets_without_connecting() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = hits.clone();
        let accept_task = tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .await;
            }
        });

        let policy = EgressPolicy::default();
        let deadline = Instant::now() + Duration::from_secs(10);
        let parsed = parse_probe_url(&format!("http://127.0.0.1:{}/", addr.port())).unwrap();
        let res = probe_http_direct_with_policy(&parsed, &policy, deadline).await;
        assert!(
            matches!(res, Err(ProbeError::Blocked(_))),
            "loopback direct probe must be blocked, got: {res:?}"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "blocked direct probe must never connect to loopback target"
        );

        accept_task.abort();
    }

    #[test]
    fn probe_query_rejects_excessive_and_invalid_rounds() {
        assert_eq!(
            parse_probe_query(None).unwrap(),
            (DEFAULT_PROBE_URL.to_string(), 3)
        );
        assert_eq!(
            parse_probe_query(Some("rounds=5")).unwrap(),
            (DEFAULT_PROBE_URL.to_string(), 5)
        );
        assert!(matches!(
            parse_probe_query(Some("rounds=0")),
            Err(ProbeError::BadRequest(_))
        ));
        assert!(matches!(
            parse_probe_query(Some("rounds=6")),
            Err(ProbeError::BadRequest(_))
        ));
        assert!(matches!(
            parse_probe_query(Some("rounds=999")),
            Err(ProbeError::BadRequest(_))
        ));
        assert!(matches!(
            parse_probe_query(Some("rounds=abc")),
            Err(ProbeError::BadRequest(_))
        ));
        assert!(matches!(
            parse_probe_query(Some("url=http%3A%2F%2F1.1.1.1%2Fok&rounds=2")),
            Ok((ref u, 2)) if u == "http://1.1.1.1/ok"
        ));
    }

    #[test]
    fn redirect_resolution_handles_relative_and_blocks_bad_schemes() {
        let base = parse_probe_url("http://1.1.1.1/a/b").unwrap();
        assert_eq!(
            base.resolve_redirect("/next").unwrap().canonical_url(),
            "http://1.1.1.1/next"
        );
        assert_eq!(
            base.resolve_redirect("c").unwrap().canonical_url(),
            "http://1.1.1.1/a/c"
        );
        assert_eq!(
            base.resolve_redirect("http://169.254.169.254/latest/meta-data/")
                .unwrap()
                .canonical_url(),
            "http://169.254.169.254/latest/meta-data/"
        );
        assert!(matches!(
            base.resolve_redirect("file:///etc/passwd"),
            Err(ProbeError::Blocked(_))
        ));
        assert!(matches!(
            base.resolve_redirect("https://1.1.1.1/"),
            Err(ProbeError::Blocked(_))
        ));
    }

    #[test]
    fn control_auth_and_loopback_helpers_work() {
        assert!(is_loopback_ip(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert!(is_loopback_ip(IpAddr::V6(
            "::ffff:127.0.0.1".parse().unwrap()
        )));
        assert!(!is_loopback_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50))));

        let bearer_ok = vec![(
            "authorization".to_string(),
            "bearer my-token-123".to_string(),
        )];
        assert!(is_control_authorized(&bearer_ok, Some("my-token-123")));
        assert!(!is_control_authorized(&bearer_ok, Some("wrong")));
        assert!(!is_control_authorized(&[], Some("my-token-123")));
        assert!(is_control_authorized(&[], None));
    }

    #[test]
    fn sanitize_pac_host_accepts_valid_hosts_and_rejects_injection() {
        assert_eq!(sanitize_pac_host("127.0.0.1"), "127.0.0.1");
        assert_eq!(sanitize_pac_host("192.168.1.42:19840"), "192.168.1.42");
        assert_eq!(sanitize_pac_host("localhost:19840"), "localhost");
        assert_eq!(
            sanitize_pac_host("cabin-hub.local:19840"),
            "cabin-hub.local"
        );
        assert_eq!(sanitize_pac_host("[::1]:19840"), "[::1]");
        assert_eq!(sanitize_pac_host("[::1]"), "[::1]");
        assert_eq!(sanitize_pac_host("::1"), "[::1]");
        assert_eq!(sanitize_pac_host("[fe80::1]:8080"), "[fe80::1]");

        let malicious = [
            "",
            "   ",
            "evil.com\"; alert(1); //",
            "127.0.0.1:19840\"; alert(1); //",
            "192.168.1.42:19840\"; PROXY attacker.com:8080; //",
            "[::1]\";alert(1)//",
            "[::1]:19840\";alert(1)//",
            "evil.com/path",
            "evil.com\r\nX-Injected: 1",
            "evil.com proxy.attacker.com",
            "192.168.1.1:0",
            "192.168.1.1:99999",
            "192.168.1.1:notaport",
            "[not-an-ipv6]:19840",
            "-leading-dash.local",
            "trailing-dash-.local",
            "double..dot.local",
            ".leading.dot",
            "trailing.dot.",
        ];
        for payload in malicious {
            assert_eq!(
                sanitize_pac_host(payload),
                "127.0.0.1",
                "expected malicious/invalid Host {payload:?} to fall back to 127.0.0.1"
            );
        }

        let too_long = format!("{}.com", "a".repeat(251));
        assert_eq!(sanitize_pac_host(&too_long), "127.0.0.1");
    }

    #[tokio::test]
    async fn read_bounded_http_head_enforces_line_length_count_and_timeout() {
        let valid = b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\nUser-Agent: test\r\n\r\n";
        let mut rd = BufReader::new(&valid[..]);
        let (req, hdrs) = read_bounded_http_head(&mut rd, 1024, 10, Duration::from_secs(1))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(req, "CONNECT example.com:443 HTTP/1.1\r\n");
        assert_eq!(hdrs.len(), 2);

        // Oversized request line
        let long_req = format!("GET /{} HTTP/1.1\r\n\r\n", "a".repeat(200));
        let mut rd = BufReader::new(long_req.as_bytes());
        let err = read_bounded_http_head(&mut rd, 64, 10, Duration::from_secs(1))
            .await
            .unwrap_err();
        assert!(matches!(err, HeaderReadError::LineTooLong(64)));

        // Oversized header line
        let long_hdr = format!("GET / HTTP/1.1\r\nX-Big: {}\r\n\r\n", "b".repeat(200));
        let mut rd = BufReader::new(long_hdr.as_bytes());
        let err = read_bounded_http_head(&mut rd, 64, 10, Duration::from_secs(1))
            .await
            .unwrap_err();
        assert!(matches!(err, HeaderReadError::LineTooLong(64)));

        // Too many headers
        let mut many_hdrs = String::from("GET / HTTP/1.1\r\n");
        for i in 0..5 {
            many_hdrs.push_str(&format!("X-H-{i}: v\r\n"));
        }
        many_hdrs.push_str("\r\n");
        let mut rd = BufReader::new(many_hdrs.as_bytes());
        let err = read_bounded_http_head(&mut rd, 1024, 3, Duration::from_secs(1))
            .await
            .unwrap_err();
        assert!(matches!(err, HeaderReadError::TooManyHeaders(3)));

        // Slowloris / per-line timeout
        let (mut writer, reader) = tokio::io::duplex(64);
        writer
            .write_all(b"GET / HTTP/1.1\r\nX-Slow: ")
            .await
            .unwrap();
        let mut rd = BufReader::new(reader);
        let err = read_bounded_http_head(&mut rd, 1024, 10, Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(matches!(err, HeaderReadError::Timeout));
        drop(writer);
    }

    #[tokio::test]
    async fn control_response_sets_security_headers_and_flight_deck_avoids_inner_html() {
        assert!(
            !FLIGHT_DECK_HTML.contains("innerHTML"),
            "Flight Deck must render dynamic elements via safe DOM APIs, not innerHTML"
        );
        assert!(
            FLIGHT_DECK_HTML.contains("lanShareCard")
                && FLIGHT_DECK_HTML.contains("/lan-share/credentials")
                && FLIGHT_DECK_HTML.contains("lanDetectedIps")
                && FLIGHT_DECK_HTML.contains("onLanHostInput")
                && FLIGHT_DECK_HTML.contains("lanHostCandidates")
                && FLIGHT_DECK_HTML.contains("socks5h"),
            "Flight Deck must include the Cabin Wi-Fi LAN Proxy Sharing panel with IP auto-detection"
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            write_control_response(&mut s, "200 OK", "text/html; charset=utf-8", &[], "ok")
                .await
                .unwrap();
        });
        let mut client = TcpStream::connect(addr).await.unwrap();
        let mut buf = Vec::new();
        client.read_to_end(&mut buf).await.unwrap();
        server.await.unwrap();
        let resp = String::from_utf8(buf).unwrap();
        assert!(resp.contains("X-Content-Type-Options: nosniff\r\n"));
        assert!(resp.contains("X-Frame-Options: DENY\r\n"));
        assert!(resp.contains("Referrer-Policy: no-referrer\r\n"));
        assert!(resp.contains("Content-Security-Policy: default-src 'none';"));
        assert!(resp.contains("frame-ancestors 'none'"));
    }

    #[test]
    fn control_host_and_csrf_validators_reject_dns_rebinding_and_cross_site_origins() {
        let loopback_bind: SocketAddr = "127.0.0.1:19840".parse().unwrap();
        let lan_bind: SocketAddr = "192.168.1.42:19840".parse().unwrap();

        // Trusted loopback hosts
        for h in [
            "127.0.0.1:19840",
            "127.0.0.1",
            "localhost:19840",
            "localhost",
            "[::1]:19840",
        ] {
            let hdrs = vec![("Host".to_string(), h.to_string())];
            assert!(
                validate_control_host(&hdrs, loopback_bind, false).is_some(),
                "expected loopback Host {h:?} to be trusted"
            );
        }

        // Untrusted / DNS-rebinding hosts on loopback bind
        for h in [
            "evil.com",
            "evil.com:19840",
            "127.0.0.1.evil.com",
            "192.168.1.42:19840",
            "169.254.169.254",
            "0.0.0.0:19840",
            "localhost:0",
            "",
        ] {
            let hdrs = vec![("Host".to_string(), h.to_string())];
            assert!(
                validate_control_host(&hdrs, loopback_bind, false).is_none(),
                "expected Host {h:?} to be rejected on loopback bind"
            );
        }

        // Missing or duplicate Host rejected
        assert!(validate_control_host(&[], loopback_bind, false).is_none());
        assert!(validate_control_host(
            &[
                ("Host".to_string(), "127.0.0.1:19840".to_string()),
                ("Host".to_string(), "evil.com".to_string()),
            ],
            loopback_bind,
            false
        )
        .is_none());

        // LAN bind allows private IP and .local, still blocks public domains and link-local metadata
        assert!(validate_control_host(
            &[("Host".to_string(), "192.168.1.42:19840".to_string())],
            lan_bind,
            false
        )
        .is_some());
        assert!(validate_control_host(
            &[("Host".to_string(), "cabin-hub.local:19840".to_string())],
            lan_bind,
            false
        )
        .is_some());
        assert!(validate_control_host(
            &[("Host".to_string(), "evil.com:19840".to_string())],
            lan_bind,
            false
        )
        .is_none());
        assert!(validate_control_host(
            &[("Host".to_string(), "169.254.169.254".to_string())],
            lan_bind,
            false
        )
        .is_none());

        // CSRF checks
        let host = parse_authority("127.0.0.1:19840").unwrap();
        assert!(is_control_csrf_safe(&[], &host));
        assert!(is_control_csrf_safe(
            &[
                ("Origin".to_string(), "http://127.0.0.1:19840".to_string()),
                ("Sec-Fetch-Site".to_string(), "same-origin".to_string()),
            ],
            &host
        ));
        assert!(is_control_csrf_safe(
            &[("Sec-Fetch-Site".to_string(), "none".to_string())],
            &host
        ));
        for bad in [
            vec![("Origin".to_string(), "https://evil.com".to_string())],
            vec![("Origin".to_string(), "null".to_string())],
            vec![("Origin".to_string(), "http://127.0.0.1:9999".to_string())],
            vec![("Sec-Fetch-Site".to_string(), "cross-site".to_string())],
            vec![("Sec-Fetch-Site".to_string(), "same-site".to_string())],
        ] {
            assert!(
                !is_control_csrf_safe(&bad, &host),
                "expected CSRF headers {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn normalize_local_probe_addr_rewrites_ipv4_and_ipv6_wildcards() {
        assert_eq!(normalize_local_probe_addr("0.0.0.0:1080"), "127.0.0.1:1080");
        assert_eq!(normalize_local_probe_addr("[::]:1080"), "[::1]:1080");
        assert_eq!(
            normalize_local_probe_addr("[0:0:0:0:0:0:0:0]:8081"),
            "[::1]:8081"
        );
        assert_eq!(
            normalize_local_probe_addr("127.0.0.1:1080"),
            "127.0.0.1:1080"
        );
        assert_eq!(normalize_local_probe_addr("[::1]:8081"), "[::1]:8081");
        assert_eq!(
            normalize_local_probe_addr("192.168.1.50:1080"),
            "192.168.1.50:1080"
        );
        assert_eq!(
            normalize_local_probe_addr("[2001:db8::1]:8081"),
            "[2001:db8::1]:8081"
        );
        assert_eq!(
            normalize_local_probe_addr("localhost:1080"),
            "localhost:1080"
        );
    }

    #[test]
    fn scrub_diagnostic_bundle_redacts_proxy_auth_and_control_token() {
        let auth = ProxyAuth::new("cabin", "super-secret-lan-pass-42").unwrap();
        let basic_hdr = auth.basic_auth_header_value();
        let b64_only = basic_hdr.strip_prefix("Basic ").unwrap().to_string();
        let token = "ctrl-bearer-secret-99";

        let mut bundle = skymux_core::DiagnosticBundle {
            schema: "skymux.diagnostics.v1".to_string(),
            version: "0.1.0".to_string(),
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            started_at_unix_ms: 1,
            uptime_secs: 2,
            metrics: skymux_core::PoolMetrics {
                relay_addr: format!("https://cabin:super-secret-lan-pass-42@relay.local/{token}"),
                target_carriers: 1,
                live_carriers: 1,
                healthy_carriers: 1,
                total_streams_opened: 0,
                blackhole_evictions: 0,
                hedged_failovers: 0,
                edge_requests: 0,
                edge_cache_hits: 0,
                zstd_raw_bytes: 0,
                zstd_wire_bytes: 0,
                bytes_tx: 0,
                bytes_rx: 0,
                avg_rtt_ms: 0.0,
                optimistic_open: true,
                priority_scheduling: true,
                blackhole_watchdog: true,
                carriers: vec![],
            },
            ab_probes: vec![skymux_core::AbProbeRun {
                ts_unix_ms: 1,
                target_url: format!("http://example.com/?t={token}&p=super-secret-lan-pass-42"),
                rounds: 1,
                baseline_direct: skymux_core::AbProbeModeStats {
                    ok: 0,
                    total: 1,
                    samples_ms: vec![],
                    p50_ms: 0.0,
                    p95_ms: 0.0,
                    bytes: 0,
                    last_error: Some(format!("hdr {basic_hdr}")),
                },
                skymux_socks_e2e: skymux_core::AbProbeModeStats {
                    ok: 0,
                    total: 1,
                    samples_ms: vec![],
                    p50_ms: 0.0,
                    p95_ms: 0.0,
                    bytes: 0,
                    last_error: Some(format!("raw {b64_only} and cabin:super-secret-lan-pass-42")),
                },
                skymux_edge_1rtt: None,
                socks_vs_direct_speedup: None,
                edge_vs_direct_speedup: None,
            }],
            events: vec![skymux_core::DiagnosticEvent {
                ts_unix_ms: 1,
                kind: "test".to_string(),
                carrier_id: None,
                detail: format!(
                    "leaked pass=super-secret-lan-pass-42 auth={basic_hdr} tok={token}"
                ),
            }],
        };

        scrub_diagnostic_bundle(&mut bundle, Some(&auth), Some(token));
        let json = serde_json::to_string(&bundle).unwrap();
        assert!(!json.contains("super-secret-lan-pass-42"));
        assert!(!json.contains(&b64_only));
        assert!(!json.contains(token));
        assert!(json.contains("<redacted-proxy-auth>"));
        assert!(json.contains("<redacted-secret>"));
        assert!(json.contains("<redacted-token>"));
        // Valid JSON preserved
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["schema"], "skymux.diagnostics.v1");
    }

    #[test]
    fn lan_ipv4_candidate_filtering_ranking_and_empty_fallback() {
        // Fallback when no non-loopback interface is present: loopback, unspecified,
        // link-local, multicast, and broadcast must all be excluded.
        let none = select_lan_ipv4_candidates(
            &[
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                IpAddr::V6(Ipv6Addr::LOCALHOST),
                IpAddr::V6(Ipv6Addr::UNSPECIFIED),
            ],
            &[Ipv4Addr::LOCALHOST],
            &[
                Ipv4Addr::new(127, 0, 0, 1),
                Ipv4Addr::new(127, 0, 1, 1),
                Ipv4Addr::new(0, 0, 0, 0),
                Ipv4Addr::new(169, 254, 12, 34),
                Ipv4Addr::new(224, 0, 0, 1),
                Ipv4Addr::new(255, 255, 255, 255),
            ],
        );
        assert!(
            none.is_empty(),
            "expected empty LAN candidate list when only non-routable/loopback IPs exist, got {none:?}"
        );

        // Ranking: explicitly bound IPv4 first, then active route IPv4, then remaining
        // interface IPs sorted by RFC1918 > CGNAT > other unicast, deduplicated.
        let ranked = select_lan_ipv4_candidates(
            &[
                IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                IpAddr::V4(Ipv4Addr::new(192, 168, 50, 9)),
            ],
            &[
                Ipv4Addr::new(10, 42, 0, 17),
                Ipv4Addr::new(192, 168, 50, 9), // duplicate of bound IP
            ],
            &[
                Ipv4Addr::new(127, 0, 0, 1),
                Ipv4Addr::new(169, 254, 1, 2),
                Ipv4Addr::new(198, 51, 100, 7), // public unicast (priority 2)
                Ipv4Addr::new(100, 64, 0, 5),   // CGNAT (priority 1)
                Ipv4Addr::new(172, 16, 4, 8),   // RFC 1918 (priority 0)
                Ipv4Addr::new(10, 42, 0, 17),   // duplicate of route IP
            ],
        );
        assert_eq!(
            ranked,
            vec![
                "192.168.50.9",
                "10.42.0.17",
                "172.16.4.8",
                "100.64.0.5",
                "198.51.100.7",
            ]
        );

        // IPv4-mapped IPv6 bound listener address is also extracted cleanly.
        let mapped = select_lan_ipv4_candidates(
            &[IpAddr::V6(Ipv4Addr::new(192, 168, 1, 77).to_ipv6_mapped())],
            &[],
            &[],
        );
        assert_eq!(mapped, vec!["192.168.1.77"]);
    }

    #[test]
    fn detect_lan_ipv4_candidates_returns_only_usable_non_loopback_ipv4() {
        let detected = detect_lan_ipv4_candidates(&[IpAddr::V4(Ipv4Addr::LOCALHOST)]);
        for ip_str in &detected {
            let ip: Ipv4Addr = ip_str
                .parse()
                .expect("detected LAN candidate must be a valid IPv4 address");
            assert!(
                is_usable_lan_ipv4(ip),
                "detected LAN candidate {ip} must be a usable non-loopback IPv4"
            );
        }
    }
}
