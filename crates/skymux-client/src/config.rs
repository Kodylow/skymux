use crate::learning::LearningConfig;
use crate::packages::Registries;
use crate::saved::SavedPages;
use skymux_net::EgressPolicy;
use std::net::IpAddr;
use std::time::Duration;

/// Uses https because a relay carries only port 443 by default.
pub const DEFAULT_PROBE_URL: &str = "https://1.1.1.1/cdn-cgi/trace";
pub const MAX_PROBE_ROUNDS: usize = 5;
pub const MAX_PROBE_REDIRECTS: usize = 5;
pub const MAX_PROBE_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_CONTROL_MAX_CONCURRENT_CONNS: usize = 64;
pub const DEFAULT_CONTROL_RATE_LIMIT_MAX_REQUESTS: usize = 60;
pub const DEFAULT_CONTROL_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(10);
pub const DEFAULT_CONTROL_HEADER_TIMEOUT: Duration = Duration::from_secs(3);

/// Every address must belong to this device alone, so no other device can use SkyMux or see its
/// status.
#[derive(Debug, Clone)]
pub struct ClientListenConfig {
    pub socks_listen: String,
    pub http_listen: String,
    pub accel_listen: Option<String>,
    pub control_listen: Option<String>,
    /// Let the HTTP proxy connect directly whenever the relay is down or doesn't carry the port.
    /// For phones, where the proxy serves every app and a dead relay would cut them all off.
    pub http_falls_back: bool,
    /// Sites that someone chose to open without the relay, with their subdomains. They see this
    /// device's own address.
    pub direct_sites: Vec<String>,
    /// Where pages saved for the flight are kept. `None` turns saving off.
    pub saved_pages: Option<SavedPages>,
    /// How SkyMux gets better by comparing settings, which takes a relay.
    pub learning: LearningConfig,
    /// What answers npm and pip for `skymux run`, if this program offers that.
    pub packages: Option<Registries>,
    /// How many files this program may open, if it runs nothing but SkyMux. Sets how many app
    /// connections it takes at once. `None` inside someone's app, which needs files of its own.
    pub open_files: Option<u64>,
    /// Egress policy applied to both direct and tunneled diagnostic probe destinations
    /// (including DNS-resolved addresses and HTTP redirects). Defaults to default-deny
    /// for loopback, private IPv4/IPv6, CGNAT, and link-local/metadata ranges.
    pub probe_egress_policy: EgressPolicy,
    /// Total deadline for one speed test (covering DNS, connects, handshakes, redirects, and
    /// response reads).
    pub probe_timeout: Duration,
    /// Maximum number of concurrent connections accepted by the control server.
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
            http_falls_back: false,
            direct_sites: Vec::new(),
            saved_pages: None,
            learning: LearningConfig::default(),
            packages: None,
            open_files: None,
            probe_egress_policy: EgressPolicy::default(),
            probe_timeout: DEFAULT_PROBE_TIMEOUT,
            control_max_concurrent_connections: DEFAULT_CONTROL_MAX_CONCURRENT_CONNS,
            control_rate_limit_max_requests: DEFAULT_CONTROL_RATE_LIMIT_MAX_REQUESTS,
            control_rate_limit_window: DEFAULT_CONTROL_RATE_LIMIT_WINDOW,
            control_header_timeout: DEFAULT_CONTROL_HEADER_TIMEOUT,
        }
    }
}

pub(crate) fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}
