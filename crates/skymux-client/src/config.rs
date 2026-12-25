use crate::auth::ProxyAuth;
use crate::learning::LearningConfig;
use crate::packages::Registries;
use crate::saved::SavedPages;
use rustls::ServerConfig;
use skymux_net::{EgressPolicy, EnclaveTrust};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

/// Uses https because a relay carries only port 443 by default.
pub const DEFAULT_PROBE_URL: &str = "https://1.1.1.1/cdn-cgi/trace";
pub const MAX_PROBE_ROUNDS: usize = 5;
pub const MAX_PROBE_REDIRECTS: usize = 5;
pub const MAX_PROBE_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
pub const DEFAULT_MAX_CONCURRENT_PROBES: usize = 1;
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_CONTROL_MAX_CONCURRENT_CONNS: usize = 64;
pub const DEFAULT_CONTROL_RATE_LIMIT_MAX_REQUESTS: usize = 60;
pub const DEFAULT_CONTROL_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(10);
pub const DEFAULT_CONTROL_HEADER_TIMEOUT: Duration = Duration::from_secs(3);

/// Who loads Express pages, and so can read them.
#[derive(Debug, Clone)]
pub enum ExpressLoader {
    /// Only a sealed service behind the relay that proves to be one of these.
    Sealed(EnclaveTrust),
    /// The same if the relay says that it has a sealed service, and otherwise the relay itself.
    SealedIfOffered(EnclaveTrust),
    /// The relay itself.
    Relay,
}

impl Default for ExpressLoader {
    /// Believes the sealed services that SkyMux publishes, once there are any.
    fn default() -> Self {
        EnclaveTrust::released().map_or(Self::Relay, Self::SealedIfOffered)
    }
}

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
    /// Use the relay for sites that are closer without it too. Otherwise those see this device's own
    /// address, and the network can see their names.
    pub always_relay: bool,
    /// Where pages saved for the flight are kept. `None` turns saving off.
    pub saved_pages: Option<SavedPages>,
    /// How SkyMux gets better by comparing settings, which takes a relay.
    pub learning: LearningConfig,
    /// Who may load Express pages.
    pub express_loader: ExpressLoader,
    /// What answers npm and pip for `skymux run`, if this program offers that.
    pub packages: Option<Registries>,
    /// How many files this program may open, if it runs nothing but SkyMux. Sets how many app
    /// connections it takes at once. `None` inside someone's app, which needs files of its own.
    pub open_files: Option<u64>,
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
            http_falls_back: false,
            direct_sites: Vec::new(),
            always_relay: false,
            saved_pages: None,
            learning: LearningConfig::default(),
            express_loader: ExpressLoader::default(),
            packages: None,
            open_files: None,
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

pub(crate) fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}
