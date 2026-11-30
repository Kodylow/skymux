//! Preview gateway configuration, Host/CSRF validation, mode resolution, and route policy.

use anyhow::{anyhow, Result};
use skymux_proto::security::constant_time_eq;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Duration;

/// Non-sensitive landing and health paths safe to serve in any internet-reachable deployment.
const PUBLIC_READ_PATHS: &[&str] = &["/", "/index.html", "/health", "/flight-deck"];
/// Telemetry paths restricted to loopback peers or Bearer-authenticated callers in dev preview,
/// and completely disabled in internet-reachable deployments.
const RESTRICTED_DIAGNOSTIC_PATHS: &[&str] = &["/metrics", "/diagnostics/bundle"];

pub(crate) const MAX_PREVIEW_HEADER_BYTES: usize = 8 * 1024;
pub(crate) const MAX_UPSTREAM_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const MAX_RATE_LIMIT_TRACKED_IPS: usize = 4096;
const DEFAULT_MAX_CONCURRENT_CONNS: usize = 64;
const DEFAULT_RATE_LIMIT_MAX_REQUESTS: usize = 60;
const DEFAULT_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(10);
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(3);
const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const DEFAULT_UPSTREAM_READ_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) const HTML_CSP: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";
pub(crate) const NON_HTML_CSP: &str = "default-src 'none'; frame-ancestors 'none'";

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

pub(crate) fn extract_bearer_token_from_headers(headers: &[(String, String)]) -> Option<&str> {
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
pub(crate) struct ParsedAuthority {
    pub(crate) host: String,
    pub(crate) port: Option<u16>,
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

pub(crate) fn validate_preview_host(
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

pub(crate) fn is_preview_csrf_safe(headers: &[(String, String)], host: &ParsedAuthority) -> bool {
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

pub(crate) fn is_sensitive_preview_route(method: &str, raw_target: &str) -> bool {
    if !method.eq_ignore_ascii_case("GET") && !method.eq_ignore_ascii_case("HEAD") {
        return true;
    }
    let path = raw_target.split_once('?').map_or(raw_target, |(p, _)| p);
    matches!(
        path,
        "/status" | "/metrics" | "/diagnostics/bundle" | "/diagnostics/probe"
    )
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
        IpAddr::V4(Ipv4Addr::UNSPECIFIED),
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
