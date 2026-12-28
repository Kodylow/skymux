use crate::learning::LearningConfig;
use crate::packages::Registries;
use crate::saved::SavedPages;
use rustls::RootCertStore;
use std::net::IpAddr;
use std::time::Duration;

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
    pub control_listen: Option<String>,
    /// Let the HTTP proxy connect directly whenever the relay is down or doesn't carry the port.
    /// For phones, where the proxy serves every app and a dead relay would cut them all off.
    pub http_falls_back: bool,
    /// Let both proxies connect directly while the relay is down, and only then. For computers. Sites
    /// then see this device's own address.
    pub direct_when_down: bool,
    /// Sites that someone chose to open without the relay, with their subdomains. They see this
    /// device's own address.
    pub direct_sites: Vec<String>,
    /// Use the relay for sites that are closer without it too. Otherwise those see this device's own
    /// address, and the network can see their names.
    pub always_relay: bool,
    /// Where pages saved for the flight are kept. `None` turns saving off.
    pub saved_pages: Option<SavedPages>,
    /// How SkyMux gets better by comparing settings, which takes a relay.
    pub learning: LearningConfig,
    /// What answers npm and pip for `skymux run`, if this program offers that.
    pub packages: Option<Registries>,
    /// Extra authorities to trust when looking whether the internet works. Only for tests.
    pub check_roots: Option<RootCertStore>,
    /// How many files this program may open, if it runs nothing but SkyMux. Sets how many app
    /// connections it takes at once. `None` inside someone's app, which needs files of its own.
    pub open_files: Option<u64>,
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
            control_listen: Some("127.0.0.1:19840".to_string()),
            http_falls_back: false,
            direct_when_down: false,
            direct_sites: Vec::new(),
            always_relay: false,
            saved_pages: None,
            learning: LearningConfig::default(),
            packages: None,
            check_roots: None,
            open_files: None,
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
