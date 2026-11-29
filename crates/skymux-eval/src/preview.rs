//! Pure-Rust Replit runner and allowlisted Flight Deck Preview gateway.
//!
//! Modes (selected via `SKYMUX_MODE`):
//! - `geo-demo` (default): 600 ms GEO satellite simulator with 8 mTLS carriers,
//!   live E2E-TLS + 1-RTT Zstd Edge traffic, and periodic carrier blackholes so
//!   Flight Deck shows live satellite RTT, race wins, and automatic recovery.
//! - `demo`: fast local mTLS 1.3 relay + client (4 carriers, loopback-only proxy
//!   ports, Edge mode disabled).
//! - `relay-ws`: production WebSocket relay (`skymux relay-ws`) on `0.0.0.0:$PORT`
//!   using `SKYMUX_AUTH_TOKEN` (auto-selected when `REPLIT_DEPLOYMENT=1` and
//!   `SKYMUX_AUTH_TOKEN` is set).

use crate::geo_sim::{GeoLinkSimulator, LinkProfile};
use crate::origin_fixtures::{generate_test_pki, OriginCluster};
use crate::{current_exe_path, free_port, wait_port, TempDir};
use anyhow::{anyhow, Context, Result};
use skymux_proto::generate_mtls_pki;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};
use tokio::sync::{watch, Semaphore};

/// Non-sensitive landing and health paths safe to serve in any internet-reachable deployment.
const PUBLIC_READ_PATHS: &[&str] = &["/", "/index.html", "/health"];
/// Telemetry paths restricted to loopback peers or Bearer-authenticated callers in dev preview,
/// and completely disabled in internet-reachable deployments.
const RESTRICTED_DIAGNOSTIC_PATHS: &[&str] = &["/metrics", "/diagnostics/bundle"];

const MAX_PREVIEW_HEADER_BYTES: usize = 8 * 1024;
const MAX_UPSTREAM_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_RATE_LIMIT_TRACKED_IPS: usize = 4096;
const DEFAULT_MAX_CONCURRENT_CONNS: usize = 64;
const DEFAULT_RATE_LIMIT_MAX_REQUESTS: usize = 60;
const DEFAULT_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(10);
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(3);
const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const DEFAULT_UPSTREAM_READ_TIMEOUT: Duration = Duration::from_secs(30);

const HTML_CSP: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";
const NON_HTML_CSP: &str = "default-src 'none'; frame-ancestors 'none'";

#[derive(Debug, Clone)]
pub struct PreviewGatewayConfig {
    /// Additional trusted Host names (beyond loopback) allowed by DNS-rebinding checks.
    pub allowed_hosts: Vec<String>,
    /// Maximum number of concurrent in-flight connections accepted by the Preview gateway.
    pub max_concurrent_connections: usize,
    /// Maximum number of requests allowed per client IP within `rate_limit_window`.
    pub rate_limit_max_requests: usize,
    /// Rolling/fixed window length for per-IP rate limiting.
    pub rate_limit_window: Duration,
    /// Total deadline for reading a client's HTTP request headers.
    pub read_timeout: Duration,
    /// Total deadline for writing an HTTP response back to a client.
    pub write_timeout: Duration,
    /// Timeout for connecting to and writing the request to the local control server.
    pub upstream_connect_timeout: Duration,
    /// Timeout for reading the full response from the local control server.
    pub upstream_read_timeout: Duration,
}

impl Default for PreviewGatewayConfig {
    fn default() -> Self {
        Self {
            allowed_hosts: Vec::new(),
            max_concurrent_connections: DEFAULT_MAX_CONCURRENT_CONNS,
            rate_limit_max_requests: DEFAULT_RATE_LIMIT_MAX_REQUESTS,
            rate_limit_window: DEFAULT_RATE_LIMIT_WINDOW,
            read_timeout: DEFAULT_READ_TIMEOUT,
            write_timeout: DEFAULT_WRITE_TIMEOUT,
            upstream_connect_timeout: DEFAULT_UPSTREAM_CONNECT_TIMEOUT,
            upstream_read_timeout: DEFAULT_UPSTREAM_READ_TIMEOUT,
        }
    }
}

impl PreviewGatewayConfig {
    pub fn from_env() -> Self {
        let mut allowed_hosts = Vec::new();
        for var in [
            "REPLIT_DOMAINS",
            "REPLIT_DEV_DOMAIN",
            "SKYMUX_ALLOWED_HOSTS",
        ] {
            if let Ok(raw) = std::env::var(var) {
                for entry in raw.split(',') {
                    if let Some(host) = normalize_allowed_host_entry(entry) {
                        if !allowed_hosts.contains(&host) {
                            allowed_hosts.push(host);
                        }
                    }
                }
            }
        }
        Self {
            allowed_hosts,
            ..Self::default()
        }
    }
}

fn normalize_allowed_host_entry(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(rest) = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
    {
        s = rest;
    }
    if let Some((before_slash, _)) = s.split_once('/') {
        s = before_slash;
    }
    parse_authority(s).map(|a| a.host)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewExposure {
    /// Internet-reachable deployment (`REPLIT_DEPLOYMENT=1`): only non-sensitive landing/health
    /// content is exposed.
    PublicDeployment,
    /// Local development preview behind Replit dev access controls.
    DevPreview,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunMode {
    GeoDemo,
    Demo,
    RelayWs,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteDecision {
    Favicon,
    Forward { method: &'static str, path: String },
    Unauthorized,
    Forbidden,
}

fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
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

fn extract_bearer_token_from_headers(headers: &[(String, String)]) -> Option<&str> {
    for (key, value) in headers {
        if key.eq_ignore_ascii_case("authorization") {
            let val = value.trim();
            let mut parts = val.splitn(2, char::is_whitespace);
            let scheme = parts.next().unwrap_or("");
            let token = parts.next().unwrap_or("").trim();
            if scheme.eq_ignore_ascii_case("bearer") && !token.is_empty() {
                return Some(token);
            }
        } else if key.eq_ignore_ascii_case("x-skymux-token") {
            let token = value.trim();
            if !token.is_empty() {
                return Some(token);
            }
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedAuthority {
    host: String,
    port: Option<u16>,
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

fn is_trusted_preview_host(auth: &ParsedAuthority, allowed_hosts: &[String]) -> bool {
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
    }
    allowed_hosts
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(&auth.host))
}

fn validate_preview_host(
    headers: &[(String, String)],
    allowed_hosts: &[String],
) -> Option<ParsedAuthority> {
    let mut host_values = headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("host"))
        .map(|(_, v)| v.as_str());
    let raw_host = host_values.next()?;
    if host_values.next().is_some() {
        return None;
    }
    let parsed = parse_authority(raw_host)?;
    if is_trusted_preview_host(&parsed, allowed_hosts) {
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

fn is_preview_csrf_safe(headers: &[(String, String)], host: &ParsedAuthority) -> bool {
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

fn is_sensitive_preview_route(method: &str, raw_target: &str) -> bool {
    if !method.eq_ignore_ascii_case("GET") && !method.eq_ignore_ascii_case("HEAD") {
        return true;
    }
    let path = raw_target.split_once('?').map_or(raw_target, |(p, _)| p);
    matches!(
        path,
        "/status" | "/metrics" | "/diagnostics/bundle" | "/diagnostics/probe"
    )
}

fn normalize_peer_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        IpAddr::V4(v4) => IpAddr::V4(v4),
    }
}

struct PerIpRateLimiter {
    max_requests: usize,
    window: Duration,
    buckets: Mutex<HashMap<IpAddr, (Instant, usize)>>,
}

impl PerIpRateLimiter {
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

    /// Returns `Ok(())` if the request is allowed, or `Err(retry_after_secs)` if rate-limited.
    fn check_and_record(&self, peer_ip: IpAddr) -> std::result::Result<(), u64> {
        let key = normalize_peer_ip(peer_ip);
        let now = Instant::now();
        let mut map = match self.buckets.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };

        if map.len() >= MAX_RATE_LIMIT_TRACKED_IPS && !map.contains_key(&key) {
            map.retain(|_, (start, _)| now.saturating_duration_since(*start) < self.window);
            if map.len() >= MAX_RATE_LIMIT_TRACKED_IPS {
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

pub fn resolve_mode(
    mode_env: Option<&str>,
    is_deployment: bool,
    has_auth_token: bool,
) -> Result<RunMode> {
    if let Some(raw) = mode_env.map(str::trim).filter(|s| !s.is_empty()) {
        return match raw.to_ascii_lowercase().as_str() {
            "geo-demo" => Ok(RunMode::GeoDemo),
            "demo" => Ok(RunMode::Demo),
            "relay-ws" => Ok(RunMode::RelayWs),
            other => Err(anyhow!(
                "unknown SKYMUX_MODE={other:?}; expected 'geo-demo', 'demo', or 'relay-ws'"
            )),
        };
    }
    if is_deployment && has_auth_token {
        Ok(RunMode::RelayWs)
    } else {
        Ok(RunMode::GeoDemo)
    }
}

/// Safe-by-default preview route classification for internet-reachable deployments.
pub fn classify_preview_request(method: &str, raw_target: &str) -> RouteDecision {
    classify_preview_request_for(
        method,
        raw_target,
        PreviewExposure::PublicDeployment,
        IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
        None,
        None,
    )
}

pub fn classify_preview_request_for(
    method: &str,
    raw_target: &str,
    exposure: PreviewExposure,
    peer_ip: IpAddr,
    auth_token: Option<&str>,
    provided_bearer: Option<&str>,
) -> RouteDecision {
    // Reject absolute-form URLs or protocol-relative targets.
    if !raw_target.starts_with('/') || raw_target.starts_with("//") {
        return RouteDecision::Forbidden;
    }
    let (path, query) = match raw_target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (raw_target, None),
    };
    if method == "GET" && path == "/favicon.ico" && query.is_none() {
        return RouteDecision::Favicon;
    }
    if method == "GET" && query.is_none() && PUBLIC_READ_PATHS.contains(&path) {
        return RouteDecision::Forward {
            method: "GET",
            path: path.to_string(),
        };
    }

    // In internet-reachable deployments, never expose telemetry, metrics, or diagnostics.
    if exposure == PreviewExposure::PublicDeployment {
        return RouteDecision::Forbidden;
    }

    let token_configured = auth_token.filter(|t| !t.is_empty());
    let bearer_ok = token_configured.is_some_and(|expected| {
        provided_bearer.is_some_and(|p| constant_time_eq(p.as_bytes(), expected.as_bytes()))
    });

    if method == "POST"
        && path == "/diagnostics/probe"
        && matches!(query, None | Some("") | Some("rounds=3"))
    {
        if token_configured.is_some() && !bearer_ok {
            return RouteDecision::Unauthorized;
        }
        return RouteDecision::Forward {
            method: "POST",
            path: "/diagnostics/probe?rounds=3".to_string(),
        };
    }

    if method == "GET" && query.is_none() && path == "/status" {
        if token_configured.is_some() && !bearer_ok {
            return RouteDecision::Unauthorized;
        }
        return RouteDecision::Forward {
            method: "GET",
            path: path.to_string(),
        };
    }

    if method == "GET" && query.is_none() && RESTRICTED_DIAGNOSTIC_PATHS.contains(&path) {
        if token_configured.is_some() {
            return if bearer_ok {
                RouteDecision::Forward {
                    method: "GET",
                    path: path.to_string(),
                }
            } else {
                RouteDecision::Unauthorized
            };
        }
        if is_loopback_ip(peer_ip) {
            return RouteDecision::Forward {
                method: "GET",
                path: path.to_string(),
            };
        }
        return RouteDecision::Forbidden;
    }

    RouteDecision::Forbidden
}

struct PreviewGatewayState {
    control_port: u16,
    exposure: PreviewExposure,
    auth_token: Option<Arc<String>>,
    config: PreviewGatewayConfig,
    rate_limiter: PerIpRateLimiter,
    billing: Arc<skymux_relay::billing::BillingService>,
}

pub async fn run_preview_gateway(
    listen_addr: &str,
    control_port: u16,
    exposure: PreviewExposure,
    control_auth_token: Option<String>,
    shutdown: watch::Receiver<bool>,
) -> Result<()> {
    run_preview_gateway_with_config(
        listen_addr,
        control_port,
        exposure,
        control_auth_token,
        PreviewGatewayConfig::from_env(),
        shutdown,
    )
    .await
}

pub async fn run_preview_gateway_with_config(
    listen_addr: &str,
    control_port: u16,
    exposure: PreviewExposure,
    control_auth_token: Option<String>,
    config: PreviewGatewayConfig,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let listener = TcpListener::bind(listen_addr)
        .await
        .with_context(|| format!("failed to bind Preview gateway on {listen_addr}"))?;
    let auth_token = control_auth_token
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .map(Arc::new);
    let max_conns = config.max_concurrent_connections.max(1);
    let conn_sem = Arc::new(Semaphore::new(max_conns));
    let reject_sem = Arc::new(Semaphore::new(16));
    let rate_limiter =
        PerIpRateLimiter::new(config.rate_limit_max_requests, config.rate_limit_window);
    let billing = skymux_relay::billing::BillingService::new_from_env();
    let _ = billing.ensure_schema().await;
    let state = Arc::new(PreviewGatewayState {
        control_port,
        exposure,
        auth_token,
        config,
        rate_limiter,
        billing,
    });
    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let (mut stream, peer_addr) = accepted?;
                match conn_sem.clone().try_acquire_owned() {
                    Ok(permit) => {
                        let st = state.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            let _ = handle_preview_conn(stream, peer_addr, st).await;
                        });
                    }
                    Err(_) => {
                        if let Ok(rpermit) = reject_sem.clone().try_acquire_owned() {
                            tokio::spawn(async move {
                                let _permit = rpermit;
                                let _ = write_preview_response(
                                    &mut stream,
                                    "503 Service Unavailable",
                                    "text/plain; charset=utf-8",
                                    &[("Retry-After", "1")],
                                    "Too many concurrent connections\n",
                                    Duration::from_millis(250),
                                )
                                .await;
                                let _ = stream.shutdown().await;
                            });
                        } else {
                            drop(stream);
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

async fn read_preview_http_request(
    client: &mut TcpStream,
    timeout: Duration,
) -> Result<Option<(String, String, Vec<(String, String)>, Vec<u8>)>> {
    let deadline = Instant::now() + timeout;
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(anyhow!("preview request header read timed out"));
        }
        let n = tokio::time::timeout(remaining, client.read(&mut chunk)).await??;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() >= MAX_PREVIEW_HEADER_BYTES {
            break;
        }
    }
    if buf.is_empty() {
        return Ok(None);
    }
    let header_end_pos = buf.windows(4).position(|w| w == b"\r\n\r\n");
    let header_end = header_end_pos.unwrap_or(buf.len());
    let body_start = header_end_pos.map(|p| p + 4).unwrap_or(buf.len());
    let req_head = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = req_head.lines();
    let Some(req_line) = lines.next() else {
        return Ok(None);
    };
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let raw_target = parts.next().unwrap_or("").to_string();
    let mut headers = Vec::new();
    let mut content_len: usize = 0;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_string();
            let val = v.trim().to_string();
            if key.eq_ignore_ascii_case("content-length") {
                content_len = val.parse::<usize>().unwrap_or(0).min(64 * 1024);
            }
            headers.push((key, val));
        }
    }
    while buf.len() < body_start + content_len {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let n = tokio::time::timeout(remaining, client.read(&mut chunk)).await??;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body_end = (body_start + content_len).min(buf.len());
    let body = buf[body_start..body_end].to_vec();
    Ok(Some((method, raw_target, headers, body)))
}

async fn write_preview_response(
    client: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &str,
    write_timeout: Duration,
) -> Result<()> {
    let csp = if content_type.starts_with("text/html") {
        HTML_CSP
    } else {
        NON_HTML_CSP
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
    tokio::time::timeout(write_timeout, client.write_all(resp.as_bytes())).await??;
    Ok(())
}

fn ensure_preview_security_headers(raw_resp: Vec<u8>) -> Vec<u8> {
    let Some(sep_idx) = raw_resp.windows(4).position(|w| w == b"\r\n\r\n") else {
        return raw_resp;
    };
    let head = String::from_utf8_lossy(&raw_resp[..sep_idx]);
    let mut has_csp = false;
    let mut has_nosniff = false;
    let mut has_frame = false;
    let mut has_referrer = false;
    let mut has_cache = false;
    let mut is_html = false;

    for line in head.lines().skip(1) {
        if let Some((name, val)) = line.split_once(':') {
            let k = name.trim();
            if k.eq_ignore_ascii_case("content-security-policy") {
                has_csp = true;
            } else if k.eq_ignore_ascii_case("x-content-type-options") {
                has_nosniff = true;
            } else if k.eq_ignore_ascii_case("x-frame-options") {
                has_frame = true;
            } else if k.eq_ignore_ascii_case("referrer-policy") {
                has_referrer = true;
            } else if k.eq_ignore_ascii_case("cache-control") {
                has_cache = true;
            } else if k.eq_ignore_ascii_case("content-type")
                && val.trim().to_ascii_lowercase().starts_with("text/html")
            {
                is_html = true;
            }
        }
    }

    if has_csp && has_nosniff && has_frame && has_referrer && has_cache {
        return raw_resp;
    }

    let mut extra = String::new();
    if !has_cache {
        extra.push_str("\r\nCache-Control: no-store");
    }
    if !has_nosniff {
        extra.push_str("\r\nX-Content-Type-Options: nosniff");
    }
    if !has_frame {
        extra.push_str("\r\nX-Frame-Options: DENY");
    }
    if !has_referrer {
        extra.push_str("\r\nReferrer-Policy: no-referrer");
    }
    if !has_csp {
        extra.push_str("\r\nContent-Security-Policy: ");
        extra.push_str(if is_html { HTML_CSP } else { NON_HTML_CSP });
    }

    let mut out = Vec::with_capacity(raw_resp.len() + extra.len());
    out.extend_from_slice(&raw_resp[..sep_idx]);
    out.extend_from_slice(extra.as_bytes());
    out.extend_from_slice(&raw_resp[sep_idx..]);
    out
}

async fn handle_preview_conn(
    mut client: TcpStream,
    peer_addr: SocketAddr,
    state: Arc<PreviewGatewayState>,
) -> Result<()> {
    let write_timeout = state.config.write_timeout;

    let Some((method, raw_target, headers, body)) =
        read_preview_http_request(&mut client, state.config.read_timeout).await?
    else {
        return Ok(());
    };

    if let Err(retry_after) = state.rate_limiter.check_and_record(peer_addr.ip()) {
        let retry_str = retry_after.to_string();
        write_preview_response(
            &mut client,
            "429 Too Many Requests",
            "text/plain; charset=utf-8",
            &[("Retry-After", &retry_str)],
            "Rate limit exceeded\n",
            write_timeout,
        )
        .await?;
        let _ = client.shutdown().await;
        return Ok(());
    }

    let Some(validated_host) = validate_preview_host(&headers, &state.config.allowed_hosts) else {
        write_preview_response(
            &mut client,
            "403 Forbidden",
            "text/plain; charset=utf-8",
            &[],
            "Untrusted Host header\n",
            write_timeout,
        )
        .await?;
        let _ = client.shutdown().await;
        return Ok(());
    };

    let (req_path, req_query) = match raw_target.split_once('?') {
        Some((p, q)) => (p, q),
        None => (raw_target.as_str(), ""),
    };
    if skymux_relay::billing::is_billing_path(req_path) {
        let method_upper = method.to_ascii_uppercase();
        // Enforce CSRF protection on browser-facing billing POSTs; Stripe webhooks are HMAC-verified.
        if method_upper == "POST"
            && req_path != "/api/stripe/webhook"
            && !is_preview_csrf_safe(&headers, &validated_host)
        {
            write_preview_response(
                &mut client,
                "403 Forbidden",
                "application/json",
                &[],
                "{\"ok\":false,\"error\":\"Cross-site request blocked\"}\n",
                write_timeout,
            )
            .await?;
            let _ = client.shutdown().await;
            return Ok(());
        }
        let lower_headers: Vec<(String, String)> = headers
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
            .collect();
        let (status, content_type, resp_body) = skymux_relay::billing::handle_billing_request(
            &state.billing,
            peer_addr.ip(),
            &method_upper,
            req_path,
            req_query,
            &lower_headers,
            &body,
        )
        .await;
        let body_str = String::from_utf8_lossy(&resp_body);
        write_preview_response(
            &mut client,
            status,
            content_type,
            &[],
            &body_str,
            write_timeout,
        )
        .await?;
        let _ = client.shutdown().await;
        return Ok(());
    }

    if is_sensitive_preview_route(&method, &raw_target)
        && !is_preview_csrf_safe(&headers, &validated_host)
    {
        write_preview_response(
            &mut client,
            "403 Forbidden",
            "text/plain; charset=utf-8",
            &[],
            "Cross-site request blocked\n",
            write_timeout,
        )
        .await?;
        let _ = client.shutdown().await;
        return Ok(());
    }

    let provided_bearer = extract_bearer_token_from_headers(&headers);

    match classify_preview_request_for(
        &method,
        &raw_target,
        state.exposure,
        peer_addr.ip(),
        state.auth_token.as_deref().map(String::as_str),
        provided_bearer,
    ) {
        RouteDecision::Favicon => {
            write_preview_response(
                &mut client,
                "204 No Content",
                "image/x-icon",
                &[],
                "",
                write_timeout,
            )
            .await?;
        }
        RouteDecision::Unauthorized => {
            write_preview_response(
                &mut client,
                "401 Unauthorized",
                "text/plain; charset=utf-8",
                &[("WWW-Authenticate", "Bearer realm=\"skymux-preview\"")],
                "Authentication required for telemetry endpoints\n",
                write_timeout,
            )
            .await?;
        }
        RouteDecision::Forbidden => {
            write_preview_response(
                &mut client,
                "403 Forbidden",
                "text/plain; charset=utf-8",
                &[],
                "Only allowed dashboard endpoints are exposed in Preview\n",
                write_timeout,
            )
            .await?;
        }
        RouteDecision::Forward { method, path } => {
            let upstream_token =
                provided_bearer.or_else(|| state.auth_token.as_deref().map(String::as_str));
            match forward_to_control(
                state.control_port,
                method,
                &path,
                upstream_token,
                state.config.upstream_connect_timeout,
                state.config.upstream_read_timeout,
            )
            .await
            {
                Ok(raw_resp) => {
                    let hardened = ensure_preview_security_headers(raw_resp);
                    tokio::time::timeout(write_timeout, client.write_all(&hardened)).await??;
                }
                Err(_) => {
                    write_preview_response(
                        &mut client,
                        "502 Bad Gateway",
                        "text/plain; charset=utf-8",
                        &[],
                        "SkyMux control service is unavailable\n",
                        write_timeout,
                    )
                    .await?;
                }
            }
        }
    }
    let _ = client.shutdown().await;
    Ok(())
}

async fn forward_to_control(
    control_port: u16,
    method: &str,
    path: &str,
    bearer_token: Option<&str>,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Result<Vec<u8>> {
    let mut upstream = tokio::time::timeout(
        connect_timeout,
        TcpStream::connect(("127.0.0.1", control_port)),
    )
    .await??;
    let auth_hdr = match bearer_token {
        Some(tok) if !tok.is_empty() => format!("Authorization: Bearer {tok}\r\n"),
        _ => String::new(),
    };
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{control_port}\r\n{auth_hdr}Connection: close\r\n\r\n"
    );
    tokio::time::timeout(connect_timeout, upstream.write_all(req.as_bytes())).await??;
    let mut resp = Vec::new();
    let deadline = Instant::now() + read_timeout;
    let mut chunk = [0u8; 8192];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(anyhow!("upstream control response timed out"));
        }
        let n = tokio::time::timeout(remaining, upstream.read(&mut chunk)).await??;
        if n == 0 {
            break;
        }
        if resp.len().saturating_add(n) > MAX_UPSTREAM_RESPONSE_BYTES {
            return Err(anyhow!("upstream control response exceeded size limit"));
        }
        resp.extend_from_slice(&chunk[..n]);
    }
    if resp.is_empty() {
        return Err(anyhow!("empty upstream response"));
    }
    Ok(resp)
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

struct ChildGuard(Vec<Child>);

impl ChildGuard {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn push(&mut self, child: Child) {
        self.0.push(child);
    }

    fn any_exited(&mut self) -> bool {
        self.0
            .iter_mut()
            .any(|c| matches!(c.try_wait(), Ok(Some(_))))
    }

    async fn terminate_all(&mut self) {
        for child in self.0.iter_mut().rev() {
            let _ = child.start_kill();
        }
        for child in self.0.iter_mut() {
            let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
        }
        self.0.clear();
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        for child in self.0.iter_mut().rev() {
            let _ = child.start_kill();
        }
    }
}

fn build_relay_ws_args(port: u16, token: &str, allow_edge_tls: bool) -> Vec<String> {
    let mut args = vec![
        "relay-ws".to_string(),
        "--listen".to_string(),
        format!("0.0.0.0:{port}"),
        "--auth-token".to_string(),
        token.to_string(),
    ];
    if allow_edge_tls {
        args.push("--allow-edge-tls".to_string());
    } else {
        args.push("--zero-knowledge".to_string());
    }
    args
}

pub async fn run_replit_supervisor(port: u16, mode_override: Option<String>) -> Result<()> {
    let mode_env = mode_override.or_else(|| std::env::var("SKYMUX_MODE").ok());
    let is_deployment = std::env::var("REPLIT_DEPLOYMENT")
        .map(|v| v == "1")
        .unwrap_or(false);
    let auth_token = std::env::var("SKYMUX_AUTH_TOKEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let control_auth_token = std::env::var("SKYMUX_CONTROL_TOKEN")
        .ok()
        .or_else(|| std::env::var("SKYMUX_CONTROL_AUTH_TOKEN").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let exposure = if is_deployment {
        PreviewExposure::PublicDeployment
    } else {
        PreviewExposure::DevPreview
    };

    let mode = resolve_mode(mode_env.as_deref(), is_deployment, auth_token.is_some())?;
    let exe = current_exe_path()?;

    match mode {
        RunMode::RelayWs => {
            let token = auth_token.ok_or_else(|| {
                anyhow!("SKYMUX_MODE=relay-ws requires SKYMUX_AUTH_TOKEN in Replit Secrets")
            })?;
            skymux_relay::validate_auth_token(&token)?;
            let allow_edge_tls = std::env::var("SKYMUX_ALLOW_EDGE_TLS")
                .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
                .unwrap_or(false);
            let args = build_relay_ws_args(port, &token, allow_edge_tls);
            if allow_edge_tls {
                println!(
                    "SkyMux WebSocket relay listening on 0.0.0.0:{port} (Edge TLS opt-in enabled)"
                );
            } else {
                println!(
                    "SkyMux WebSocket relay listening on 0.0.0.0:{port} (zero-knowledge mode)"
                );
            }
            let status = Command::new(&exe).args(&args).status().await?;
            if !status.success() {
                return Err(anyhow!("skymux relay-ws exited with {status}"));
            }
            Ok(())
        }
        RunMode::Demo => run_local_demo(&exe, port, exposure, control_auth_token).await,
        RunMode::GeoDemo => run_geo_demo(&exe, port, exposure, control_auth_token).await,
    }
}

async fn run_local_demo(
    exe: &PathBuf,
    port: u16,
    exposure: PreviewExposure,
    control_auth_token: Option<String>,
) -> Result<()> {
    let cache_dir = PathBuf::from(".cache");
    let pki_dir = TempDir::new("skymux-pki-", Some(&cache_dir))?;
    let sans = vec!["localhost".to_string(), "127.0.0.1".to_string()];
    generate_mtls_pki(pki_dir.path(), &sans)?;

    let ca = pki_dir.path().join("ca.crt");
    let r_crt = pki_dir.path().join("relay.crt");
    let r_key = pki_dir.path().join("relay.key");
    let c_crt = pki_dir.path().join("client.crt");
    let c_key = pki_dir.path().join("client.key");

    let mut children = ChildGuard::new();
    let relay = Command::new(exe)
        .args([
            "relay",
            "--listen",
            "127.0.0.1:8444",
            "--ca-cert",
            &ca.to_string_lossy(),
            "--cert",
            &r_crt.to_string_lossy(),
            "--key",
            &r_key.to_string_lossy(),
        ])
        .spawn()
        .context("failed to spawn skymux relay")?;
    children.push(relay);
    if !wait_port(8444, Duration::from_secs(20)).await {
        children.terminate_all().await;
        return Err(anyhow!("skymux relay did not open port 8444"));
    }

    let control_port = 19840;
    let client = Command::new(exe)
        .args([
            "client",
            "--relay",
            "127.0.0.1:8444",
            "--server-name",
            "localhost",
            "--ca-cert",
            &ca.to_string_lossy(),
            "--cert",
            &c_crt.to_string_lossy(),
            "--key",
            &c_key.to_string_lossy(),
            "--carriers",
            "4",
            "--socks-listen",
            "127.0.0.1:1080",
            "--http-listen",
            "127.0.0.1:8080",
            "--control-listen",
            &format!("127.0.0.1:{control_port}"),
        ])
        .spawn()
        .context("failed to spawn skymux client")?;
    children.push(client);
    if !wait_port(control_port, Duration::from_secs(20)).await {
        children.terminate_all().await;
        return Err(anyhow!("skymux client did not open port {control_port}"));
    }

    let (tx, rx) = watch::channel(false);
    let listen_addr = format!("0.0.0.0:{port}");
    let gw_task = tokio::spawn(run_preview_gateway(
        Box::leak(listen_addr.into_boxed_str()),
        control_port,
        exposure,
        control_auth_token,
        rx,
    ));

    println!(
        "SkyMux Preview :{port} — LOCAL demo (pure Rust). Proxy ports remain loopback-only; Edge mode is disabled."
    );

    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tokio::pin!(let sig = shutdown_signal(););
    let mut exit_err: Option<anyhow::Error> = None;
    loop {
        tokio::select! {
            _ = &mut sig => break,
            _ = tick.tick() => {
                if children.any_exited() || gw_task.is_finished() {
                    exit_err = Some(anyhow!("a SkyMux service stopped unexpectedly"));
                    break;
                }
            }
        }
    }

    let _ = tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(3), gw_task).await;
    children.terminate_all().await;
    if let Some(err) = exit_err {
        return Err(err);
    }
    Ok(())
}

async fn run_geo_demo(
    exe: &PathBuf,
    port: u16,
    exposure: PreviewExposure,
    control_auth_token: Option<String>,
) -> Result<()> {
    let cache_dir = PathBuf::from(".cache");
    let work_dir = TempDir::new("skymux-geo-", Some(&cache_dir))?;
    let pki_path = work_dir.path().join("pki");
    let origin_pki_path = work_dir.path().join("origin");
    let sans = vec!["localhost".to_string(), "127.0.0.1".to_string()];
    generate_mtls_pki(&pki_path, &sans)?;
    let origin_pki = generate_test_pki(&origin_pki_path)?;

    let cluster = OriginCluster::start(&origin_pki.srv_crt, &origin_pki.srv_key, 4).await?;
    let origin_ports: Arc<Vec<u16>> = Arc::new(cluster.ports().to_vec());

    let relay_port = free_port()?;
    let sim = Arc::new(
        GeoLinkSimulator::start(
            "127.0.0.1",
            0,
            "127.0.0.1",
            relay_port,
            LinkProfile {
                one_way_ms: 300.0,
                jitter_ms: 20.0,
                bandwidth_mbps: 3.0,
                ..LinkProfile::default()
            },
        )
        .await?,
    );
    let sim_port = sim.port();
    let socks_port = free_port()?;
    let http_port = free_port()?;
    let accel_port = free_port()?;
    let control_port = free_port()?;

    let ca = pki_path.join("ca.crt");
    let r_crt = pki_path.join("relay.crt");
    let r_key = pki_path.join("relay.key");
    let c_crt = pki_path.join("client.crt");
    let c_key = pki_path.join("client.key");

    let mut children = ChildGuard::new();
    let relay = Command::new(exe)
        .args([
            "relay",
            "--listen",
            &format!("127.0.0.1:{relay_port}"),
            "--ca-cert",
            &ca.to_string_lossy(),
            "--cert",
            &r_crt.to_string_lossy(),
            "--key",
            &r_key.to_string_lossy(),
            "--allow-loopback",
            "--allow-edge-tls",
            "--edge-ca-cert",
            &origin_pki.ca_crt.to_string_lossy(),
        ])
        .spawn()
        .context("failed to spawn skymux relay")?;
    children.push(relay);
    if !wait_port(relay_port, Duration::from_secs(20)).await {
        children.terminate_all().await;
        return Err(anyhow!("skymux relay did not open port {relay_port}"));
    }

    let client = Command::new(exe)
        .args([
            "client",
            "--relay",
            &format!("127.0.0.1:{sim_port}"),
            "--server-name",
            "localhost",
            "--ca-cert",
            &ca.to_string_lossy(),
            "--cert",
            &c_crt.to_string_lossy(),
            "--key",
            &c_key.to_string_lossy(),
            "--carriers",
            "8",
            "--socks-listen",
            &format!("127.0.0.1:{socks_port}"),
            "--http-listen",
            &format!("127.0.0.1:{http_port}"),
            "--accel-listen",
            &format!("127.0.0.1:{accel_port}"),
            "--control-listen",
            &format!("127.0.0.1:{control_port}"),
        ])
        .spawn()
        .context("failed to spawn skymux client")?;
    children.push(client);
    if !wait_port(control_port, Duration::from_secs(20)).await {
        children.terminate_all().await;
        return Err(anyhow!("skymux client did not open port {control_port}"));
    }

    let (tx, rx) = watch::channel(false);
    let listen_addr = format!("0.0.0.0:{port}");
    let gw_task = tokio::spawn(run_preview_gateway(
        Box::leak(listen_addr.into_boxed_str()),
        control_port,
        exposure,
        control_auth_token,
        rx.clone(),
    ));

    // Continuous simulated E2E-TLS + 1-RTT Zstd Edge traffic + periodic blackhole injection
    let traffic_sim = sim.clone();
    let traffic_ca = origin_pki.ca_crt.clone();
    let mut traffic_rx = rx.clone();
    let traffic_task = tokio::spawn(async move {
        tokio::select! {
            _ = traffic_rx.changed() => return,
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
        let mut step: usize = 0;
        while !*traffic_rx.borrow() {
            step += 1;
            let oport = origin_ports[step % origin_ports.len()];
            let url_e2e = format!("https://127.0.0.1:{oport}/api");
            let edge_path = if step % 3 == 0 { "/repo" } else { "/html" };
            let url_edge = format!(
                "http://127.0.0.1:{accel_port}/fetch?url=https://127.0.0.1:{oport}{edge_path}"
            );

            let f1 = curl_bg(
                url_e2e,
                Some(traffic_ca.clone()),
                Some(format!("socks5h://127.0.0.1:{socks_port}")),
            );
            let f2 = curl_bg(url_edge, None, None);
            tokio::select! {
                _ = traffic_rx.changed() => break,
                _ = async { tokio::join!(f1, f2) } => {}
            }

            if step % 6 == 0 {
                let _ = traffic_sim.blackhole_busiest(4).await;
            }
            tokio::select! {
                _ = traffic_rx.changed() => break,
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
        }
    });

    println!(
        "SkyMux Preview :{port} — 600 ms GEO satellite simulator demo (pure Rust, 8 carriers, live blackholes + race recovery)."
    );

    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tokio::pin!(let sig = shutdown_signal(););
    let mut exit_err: Option<anyhow::Error> = None;
    loop {
        tokio::select! {
            _ = &mut sig => break,
            _ = tick.tick() => {
                if children.any_exited() || gw_task.is_finished() {
                    exit_err = Some(anyhow!("a SkyMux service stopped unexpectedly"));
                    break;
                }
            }
        }
    }

    let _ = tx.send(true);
    traffic_task.abort();
    let _ = tokio::time::timeout(Duration::from_secs(3), traffic_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(3), gw_task).await;
    children.terminate_all().await;
    cluster.stop();
    if let Ok(sim_owned) = Arc::try_unwrap(sim) {
        sim_owned.stop();
    }
    if let Some(err) = exit_err {
        return Err(err);
    }
    Ok(())
}

async fn curl_bg(url: String, ca_crt: Option<PathBuf>, proxy: Option<String>) {
    let mut cmd = Command::new("curl");
    cmd.args(["-sS", "-o", "/dev/null", "--max-time", "8"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if let Some(ca) = ca_crt {
        cmd.arg("--cacert").arg(ca);
    }
    if let Some(p) = proxy {
        cmd.args(["--noproxy", "", "--proxy", &p]);
    }
    cmd.arg(url);
    if let Ok(mut child) = cmd.spawn() {
        let _ = child.wait().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_allowlist_and_favicon_rules() {
        let lan = IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 20));
        let loopback = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

        // PublicDeployment exposes only landing and health endpoints.
        assert_eq!(
            classify_preview_request("GET", "/"),
            RouteDecision::Forward {
                method: "GET",
                path: "/".to_string()
            }
        );
        assert_eq!(
            classify_preview_request("GET", "/health"),
            RouteDecision::Forward {
                method: "GET",
                path: "/health".to_string()
            }
        );
        assert_eq!(
            classify_preview_request("GET", "/favicon.ico"),
            RouteDecision::Favicon
        );
        for blocked in ["/status", "/metrics", "/diagnostics/bundle", "/proxy.pac"] {
            assert_eq!(
                classify_preview_request("GET", blocked),
                RouteDecision::Forbidden,
                "PublicDeployment must block {blocked}"
            );
        }
        assert_eq!(
            classify_preview_request("POST", "/diagnostics/probe?rounds=3"),
            RouteDecision::Forbidden
        );
        assert_eq!(
            classify_preview_request("GET", "http://example.com/"),
            RouteDecision::Forbidden
        );

        // DevPreview allows /status and fixed-target probe, but restricts /metrics and
        // /diagnostics/bundle to loopback or Bearer-authenticated callers.
        assert_eq!(
            classify_preview_request_for(
                "GET",
                "/status",
                PreviewExposure::DevPreview,
                lan,
                None,
                None
            ),
            RouteDecision::Forward {
                method: "GET",
                path: "/status".to_string()
            }
        );
        assert_eq!(
            classify_preview_request_for(
                "POST",
                "/diagnostics/probe?rounds=3",
                PreviewExposure::DevPreview,
                lan,
                None,
                None
            ),
            RouteDecision::Forward {
                method: "POST",
                path: "/diagnostics/probe?rounds=3".to_string()
            }
        );
        assert_eq!(
            classify_preview_request_for(
                "POST",
                "/diagnostics/probe?url=http://127.0.0.1",
                PreviewExposure::DevPreview,
                lan,
                None,
                None
            ),
            RouteDecision::Forbidden
        );
        assert_eq!(
            classify_preview_request_for(
                "GET",
                "/diagnostics/bundle",
                PreviewExposure::DevPreview,
                lan,
                None,
                None
            ),
            RouteDecision::Forbidden
        );
        assert_eq!(
            classify_preview_request_for(
                "GET",
                "/metrics",
                PreviewExposure::DevPreview,
                lan,
                None,
                None
            ),
            RouteDecision::Forbidden
        );
        assert_eq!(
            classify_preview_request_for(
                "GET",
                "/diagnostics/bundle",
                PreviewExposure::DevPreview,
                loopback,
                None,
                None
            ),
            RouteDecision::Forward {
                method: "GET",
                path: "/diagnostics/bundle".to_string()
            }
        );
        assert_eq!(
            classify_preview_request_for(
                "GET",
                "/diagnostics/bundle",
                PreviewExposure::DevPreview,
                lan,
                Some("preview-secret"),
                None
            ),
            RouteDecision::Unauthorized
        );
        assert_eq!(
            classify_preview_request_for(
                "GET",
                "/diagnostics/bundle",
                PreviewExposure::DevPreview,
                lan,
                Some("preview-secret"),
                Some("preview-secret")
            ),
            RouteDecision::Forward {
                method: "GET",
                path: "/diagnostics/bundle".to_string()
            }
        );
    }

    #[test]
    fn mode_resolution_defaults_and_overrides() {
        assert_eq!(resolve_mode(None, false, false).unwrap(), RunMode::GeoDemo);
        assert_eq!(
            resolve_mode(Some("demo"), false, false).unwrap(),
            RunMode::Demo
        );
        assert_eq!(resolve_mode(None, true, true).unwrap(), RunMode::RelayWs);
        assert!(resolve_mode(Some("invalid"), false, false).is_err());
    }

    #[test]
    fn relay_ws_args_default_to_zero_knowledge_and_require_opt_in_for_edge() {
        let tok = "9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e";
        let default_args = build_relay_ws_args(8080, tok, false);
        assert!(default_args.contains(&"--zero-knowledge".to_string()));
        assert!(!default_args.contains(&"--allow-edge-tls".to_string()));

        let opt_in_args = build_relay_ws_args(8080, tok, true);
        assert!(opt_in_args.contains(&"--allow-edge-tls".to_string()));
        assert!(!opt_in_args.contains(&"--zero-knowledge".to_string()));
    }

    #[tokio::test]
    async fn preview_gateway_enforces_routes_and_shuts_down_cleanly() {
        let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_port = up_listener.local_addr().unwrap().port();
        let up_task = tokio::spawn(async move {
            while let Ok((mut s, _)) = up_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = s.read(&mut buf).await;
                    let _ = s
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}")
                        .await;
                });
            }
        });

        let gw_port = free_port().unwrap();
        let (tx, rx) = watch::channel(false);
        let addr = format!("127.0.0.1:{gw_port}");
        let gw_task = tokio::spawn(async move {
            run_preview_gateway(&addr, up_port, PreviewExposure::PublicDeployment, None, rx).await
        });
        assert!(wait_port(gw_port, Duration::from_secs(5)).await);

        async fn send_req(port: u16, req: &str) -> String {
            let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            s.write_all(req.as_bytes()).await.unwrap();
            let mut out = String::new();
            s.read_to_string(&mut out).await.unwrap();
            out
        }

        let r_health = send_req(gw_port, "GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert!(r_health.starts_with("HTTP/1.1 200 OK"));

        let r_fav = send_req(
            gw_port,
            "GET /favicon.ico HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert!(r_fav.starts_with("HTTP/1.1 204 No Content"));

        let r_status = send_req(gw_port, "GET /status HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert!(r_status.starts_with("HTTP/1.1 403 Forbidden"));

        let r_bundle = send_req(
            gw_port,
            "GET /diagnostics/bundle HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert!(r_bundle.starts_with("HTTP/1.1 403 Forbidden"));

        let r_pac = send_req(
            gw_port,
            "GET /proxy.pac HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert!(r_pac.starts_with("HTTP/1.1 403 Forbidden"));

        let r_custom = send_req(
            gw_port,
            "POST /diagnostics/probe?url=http://127.0.0.1 HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert!(r_custom.starts_with("HTTP/1.1 403 Forbidden"));

        let _ = tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(3), gw_task)
            .await
            .unwrap();
        up_task.abort();
    }

    #[tokio::test]
    async fn preview_gateway_enforces_and_forwards_control_token_auth() {
        let expected_token = "supervised-secret-token";
        let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_port = up_listener.local_addr().unwrap().port();
        let up_task = tokio::spawn(async move {
            while let Ok((mut s, _)) = up_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let has_auth = req.lines().any(|l| {
                        l.eq_ignore_ascii_case(&format!("authorization: bearer {expected_token}"))
                    });
                    let resp = if has_auth || req.starts_with("GET /health ") {
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}"
                    } else {
                        "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: 25\r\nConnection: close\r\n\r\n{\"error\":\"unauthorized\"}\n"
                    };
                    let _ = s.write_all(resp.as_bytes()).await;
                });
            }
        });

        let gw_port = free_port().unwrap();
        let (tx, rx) = watch::channel(false);
        let addr = format!("127.0.0.1:{gw_port}");
        let gw_task = tokio::spawn(async move {
            run_preview_gateway(
                &addr,
                up_port,
                PreviewExposure::DevPreview,
                Some(expected_token.to_string()),
                rx,
            )
            .await
        });
        assert!(wait_port(gw_port, Duration::from_secs(5)).await);

        async fn send_req(port: u16, req: &str) -> String {
            let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            s.write_all(req.as_bytes()).await.unwrap();
            let mut out = String::new();
            s.read_to_string(&mut out).await.unwrap();
            out
        }

        let r_health = send_req(gw_port, "GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert!(r_health.starts_with("HTTP/1.1 200 OK"));

        for path in ["/status", "/metrics", "/diagnostics/bundle"] {
            let unauth = send_req(
                gw_port,
                &format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n"),
            )
            .await;
            assert!(
                unauth.starts_with("HTTP/1.1 401 Unauthorized"),
                "{path} without token must return 401, got: {unauth}"
            );

            let wrong = send_req(
                gw_port,
                &format!(
                    "GET {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer wrong\r\n\r\n"
                ),
            )
            .await;
            assert!(
                wrong.starts_with("HTTP/1.1 401 Unauthorized"),
                "{path} with wrong token must return 401, got: {wrong}"
            );

            let authed = send_req(
                gw_port,
                &format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {expected_token}\r\n\r\n"),
            )
            .await;
            assert!(
                authed.starts_with("HTTP/1.1 200 OK"),
                "{path} with valid token must forward and return 200, got: {authed}"
            );
        }

        let _ = tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(3), gw_task)
            .await
            .unwrap();
        up_task.abort();
    }

    fn assert_strict_security_headers(resp: &str, context: &str) {
        assert!(
            resp.contains("X-Content-Type-Options: nosniff\r\n"),
            "{context}: missing X-Content-Type-Options: nosniff in:\n{resp}"
        );
        assert!(
            resp.contains("X-Frame-Options: DENY\r\n"),
            "{context}: missing X-Frame-Options: DENY in:\n{resp}"
        );
        assert!(
            resp.contains("Referrer-Policy: no-referrer\r\n"),
            "{context}: missing Referrer-Policy: no-referrer in:\n{resp}"
        );
        assert!(
            resp.contains("Cache-Control: no-store\r\n"),
            "{context}: missing Cache-Control: no-store in:\n{resp}"
        );
        assert!(
            resp.contains("Content-Security-Policy: default-src 'none';"),
            "{context}: missing Content-Security-Policy in:\n{resp}"
        );
    }

    async fn send_preview_req(port: u16, req: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(req.as_bytes()).await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        out
    }

    #[tokio::test]
    async fn preview_gateway_blocks_dns_rebinding_and_csrf_and_sets_strict_headers() {
        let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_port = up_listener.local_addr().unwrap().port();
        let up_task = tokio::spawn(async move {
            while let Ok((mut s, _)) = up_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    // Intentionally omit security headers on upstream to verify gateway injects them.
                    let resp = if req.starts_with("GET / ") {
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: 12\r\nConnection: close\r\n\r\n<h1>Deck</h1>"
                    } else {
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}"
                    };
                    let _ = s.write_all(resp.as_bytes()).await;
                });
            }
        });

        let gw_port = free_port().unwrap();
        let (tx, rx) = watch::channel(false);
        let addr = format!("127.0.0.1:{gw_port}");
        let cfg = PreviewGatewayConfig {
            allowed_hosts: vec!["my-app.replit.dev".to_string()],
            ..PreviewGatewayConfig::default()
        };
        let gw_task = tokio::spawn(async move {
            run_preview_gateway_with_config(
                &addr,
                up_port,
                PreviewExposure::DevPreview,
                None,
                cfg,
                rx,
            )
            .await
        });
        assert!(wait_port(gw_port, Duration::from_secs(5)).await);

        // 1. DNS-rebinding Host headers must be rejected with 403 + strict security headers
        for bad_req in [
            "GET /health HTTP/1.1\r\nHost: evil.com\r\n\r\n",
            "GET /status HTTP/1.1\r\nHost: evil.com:8080\r\n\r\n",
            "GET / HTTP/1.1\r\nHost: 169.254.169.254\r\n\r\n",
            "GET /health HTTP/1.1\r\nHost: attacker.replit.dev\r\n\r\n",
            "GET /health HTTP/1.1\r\n\r\n",
            "GET /health HTTP/1.1\r\nHost: localhost\r\nHost: evil.com\r\n\r\n",
        ] {
            let resp = send_preview_req(gw_port, bad_req).await;
            assert!(
                resp.starts_with("HTTP/1.1 403 Forbidden"),
                "expected 403 for untrusted Host request {bad_req:?}, got:\n{resp}"
            );
            assert_strict_security_headers(&resp, "untrusted host 403");
        }

        // 2. Trusted Hosts succeed and receive strict security headers (injected by gateway)
        for (req, label) in [
            ("GET / HTTP/1.1\r\nHost: localhost\r\n\r\n", "html /"),
            (
                "GET /health HTTP/1.1\r\nHost: my-app.replit.dev\r\n\r\n",
                "configured replit host",
            ),
            (
                "GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
                "favicon 204",
            ),
        ] {
            let resp = send_preview_req(gw_port, req).await;
            assert!(
                resp.starts_with("HTTP/1.1 200 OK") || resp.starts_with("HTTP/1.1 204 No Content"),
                "expected 200/204 for {label}, got:\n{resp}"
            );
            assert_strict_security_headers(&resp, label);
        }

        // 3. Cross-site Origin and Sec-Fetch-Site headers are blocked on sensitive routes
        let bad_csrf_reqs = [
            format!(
                "GET /status HTTP/1.1\r\nHost: 127.0.0.1:{gw_port}\r\nOrigin: https://evil.com\r\n\r\n"
            ),
            format!(
                "GET /status HTTP/1.1\r\nHost: 127.0.0.1:{gw_port}\r\nOrigin: null\r\n\r\n"
            ),
            format!(
                "GET /status HTTP/1.1\r\nHost: 127.0.0.1:{gw_port}\r\nOrigin: http://127.0.0.1:9999\r\n\r\n"
            ),
            format!(
                "GET /diagnostics/bundle HTTP/1.1\r\nHost: 127.0.0.1:{gw_port}\r\nSec-Fetch-Site: cross-site\r\n\r\n"
            ),
            format!(
                "POST /diagnostics/probe?rounds=3 HTTP/1.1\r\nHost: 127.0.0.1:{gw_port}\r\nSec-Fetch-Site: same-site\r\n\r\n"
            ),
        ];
        for req in &bad_csrf_reqs {
            let resp = send_preview_req(gw_port, req).await;
            assert!(
                resp.starts_with("HTTP/1.1 403 Forbidden"),
                "expected 403 for cross-site request {req:?}, got:\n{resp}"
            );
            assert_strict_security_headers(&resp, "csrf 403");
        }

        // 4. Same-origin Origin + Sec-Fetch-Site succeeds on sensitive routes
        let ok_same_origin = send_preview_req(
            gw_port,
            &format!(
                "POST /diagnostics/probe?rounds=3 HTTP/1.1\r\nHost: 127.0.0.1:{gw_port}\r\nOrigin: http://127.0.0.1:{gw_port}\r\nSec-Fetch-Site: same-origin\r\n\r\n"
            ),
        )
        .await;
        assert!(
            ok_same_origin.starts_with("HTTP/1.1 200 OK"),
            "expected 200 for same-origin POST probe, got:\n{ok_same_origin}"
        );
        assert_strict_security_headers(&ok_same_origin, "same-origin probe 200");

        let ok_replit_origin = send_preview_req(
            gw_port,
            "GET /status HTTP/1.1\r\nHost: my-app.replit.dev\r\nOrigin: https://my-app.replit.dev\r\nSec-Fetch-Site: same-origin\r\n\r\n",
        )
        .await;
        assert!(
            ok_replit_origin.starts_with("HTTP/1.1 200 OK"),
            "expected 200 for configured Replit host same-origin /status, got:\n{ok_replit_origin}"
        );
        assert_strict_security_headers(&ok_replit_origin, "replit same-origin 200");

        let _ = tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(3), gw_task)
            .await
            .unwrap();
        up_task.abort();
    }

    #[tokio::test]
    async fn preview_gateway_enforces_per_ip_rate_limit_and_concurrent_connection_cap() {
        let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_port = up_listener.local_addr().unwrap().port();
        let up_task = tokio::spawn(async move {
            while let Ok((mut s, _)) = up_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = s.read(&mut buf).await;
                    let _ = s
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}")
                        .await;
                });
            }
        });

        // Part 1: Per-IP rate limit rejects burst floods with 429 + strict security headers
        let rl_port = free_port().unwrap();
        let (rl_tx, rl_rx) = watch::channel(false);
        let rl_addr = format!("127.0.0.1:{rl_port}");
        let rl_cfg = PreviewGatewayConfig {
            rate_limit_max_requests: 3,
            rate_limit_window: Duration::from_secs(10),
            ..PreviewGatewayConfig::default()
        };
        let rl_task = tokio::spawn(async move {
            run_preview_gateway_with_config(
                &rl_addr,
                up_port,
                PreviewExposure::DevPreview,
                None,
                rl_cfg,
                rl_rx,
            )
            .await
        });
        assert!(wait_port(rl_port, Duration::from_secs(5)).await);

        for i in 0..3 {
            let resp =
                send_preview_req(rl_port, "GET /status HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
            assert!(
                resp.starts_with("HTTP/1.1 200 OK"),
                "request #{i} should succeed, got:\n{resp}"
            );
        }
        let limited =
            send_preview_req(rl_port, "GET /status HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert!(
            limited.starts_with("HTTP/1.1 429 Too Many Requests"),
            "4th burst request must be rate-limited with 429, got:\n{limited}"
        );
        assert!(limited.contains("Retry-After: "));
        assert_strict_security_headers(&limited, "rate-limited 429");

        let _ = rl_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(3), rl_task)
            .await
            .unwrap();

        // Part 2: Global concurrent connection cap rejects excess connections with 503 without starving
        let cap_port = free_port().unwrap();
        let (cap_tx, cap_rx) = watch::channel(false);
        let cap_addr = format!("127.0.0.1:{cap_port}");
        let cap_cfg = PreviewGatewayConfig {
            max_concurrent_connections: 2,
            read_timeout: Duration::from_secs(2),
            ..PreviewGatewayConfig::default()
        };
        let cap_task = tokio::spawn(async move {
            run_preview_gateway_with_config(
                &cap_addr,
                up_port,
                PreviewExposure::DevPreview,
                None,
                cap_cfg,
                cap_rx,
            )
            .await
        });
        assert!(wait_port(cap_port, Duration::from_secs(5)).await);

        // Hold 2 idle connections open to saturate max_concurrent_connections=2
        let hold1 = TcpStream::connect(("127.0.0.1", cap_port)).await.unwrap();
        let hold2 = TcpStream::connect(("127.0.0.1", cap_port)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        let overflow =
            send_preview_req(cap_port, "GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert!(
            overflow.starts_with("HTTP/1.1 503 Service Unavailable"),
            "3rd concurrent connection must be rejected with 503, got:\n{overflow}"
        );
        assert_strict_security_headers(&overflow, "conn-cap 503");

        // Releasing held connections restores capacity immediately
        drop(hold1);
        drop(hold2);
        tokio::time::sleep(Duration::from_millis(50)).await;

        let recovered =
            send_preview_req(cap_port, "GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert!(
            recovered.starts_with("HTTP/1.1 200 OK"),
            "gateway should recover after held connections close, got:\n{recovered}"
        );

        let _ = cap_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(3), cap_task)
            .await
            .unwrap();
        up_task.abort();
    }
}
