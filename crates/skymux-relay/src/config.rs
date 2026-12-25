use crate::trusted_proxy::TrustedProxies;
use anyhow::{anyhow, Result};
use skymux_net::EgressPolicy;
use skymux_proto::MAX_FRAME_LEN;
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

pub const DEFAULT_MAX_EDGE_RESPONSE_BYTES: usize = MAX_FRAME_LEN;
pub const DEFAULT_MAX_EDGE_REQUESTS_PER_CARRIER: usize = 64;
pub const DEFAULT_DNS_CACHE_MAX_ENTRIES: usize = 1024;
/// Room for 512 devices with 8 connections each. An idle device costs about half a megabyte.
pub const DEFAULT_MAX_CONNECTIONS: usize = 4096;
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
/// Long enough for most gaps in a satellite connection, and for a laptop that is closed for a while.
pub const DEFAULT_STREAM_GRACE_SECS: u64 = 900;
pub(crate) const MAX_KEPT_STREAMS: usize = 4096;
pub const DEFAULT_MAX_PINGS_PER_SEC: u32 = 20;
pub const DEFAULT_MAX_FRAMES_PER_SEC: u32 = 4096;

#[derive(Debug, Clone)]
pub struct RelayConfig {
    pub listen_addr: String,
    /// More addresses to listen on, in case a network blocks or breaks the first one's port.
    pub also_listen: Vec<String>,
    /// Every port that devices can reach this relay on.
    pub public_ports: Vec<u16>,
    pub egress_policy: EgressPolicy,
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
    /// Load Express pages for clients that ask. The relay reads those pages and nothing else, so
    /// this does not depend on `zero_knowledge`.
    pub express_pages: bool,
    /// Express pages that people may open on the relay's own website in a day (UTC), without a
    /// device or a pass. Needs `express_pages`. 0 keeps that off.
    pub visitor_pages_per_day: u32,
    /// The `chrome-headless-shell` that runs a page's scripts for Express. Without one, pages that need scripts
    /// open directly.
    pub express_browser: Option<PathBuf>,
    /// The `ffmpeg` that makes small copies of videos for Express while they are watched. Without
    /// one, Express pages have no videos.
    pub express_video_encoder: Option<PathBuf>,
    /// Where the sealed Express service listens, as `host:port`. The relay passes connections on to
    /// it and cannot read them.
    pub sealed_express: Option<String>,
    /// Answer questions with an AI model. `None` keeps that off.
    pub answers: Option<AnswersConfig>,
    /// Load nothing over plain HTTP for Express. A sealed service needs this, because the computer
    /// it runs on carries its traffic.
    pub https_only: bool,
    /// This program runs inside an enclave, so it listens for and connects to everything through
    /// the bridge on the server around it, and `listen_addr` does not count.
    pub in_enclave: bool,
    /// The key that relays in several places know each other by. Never given to a device. Without
    /// it, this relay works alone.
    pub sister_key: Option<SisterKey>,
    /// Addresses of relays that share this one's token and sister key, as `wss://` URLs. Devices use whichever is
    /// nearest, and this relay reaches websites far from it through a sister close to them.
    pub sisters: Vec<String>,
    /// UDP address that calls of devices arrive on. `None` leaves calls to the network.
    pub calls_listen: Option<String>,
    /// This server's public name or address, which calls must not reach.
    pub public_address: Option<String>,
    /// Consecutive wrong tokens or codes from one IP before exponential backoff engages.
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
    /// A device that is loading something and sends nothing for this long has lost its connection.
    pub away_after: Duration,
    /// How long streams wait for their device to come back after losing their carrier.
    pub stream_grace: Duration,
    /// Maximum Ping frames accepted per second per carrier before eviction (0 = unlimited).
    pub max_pings_per_sec: u32,
    /// Total frames read per second per carrier; a faster sender is slowed down (0 = unlimited).
    pub max_frames_per_sec: u32,
    /// Proxies in front of a token relay whose `X-Forwarded-For` names the real client.
    pub trusted_proxies: TrustedProxies,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            listen_addr: "0.0.0.0:8444".to_string(),
            also_listen: Vec::new(),
            public_ports: Vec::new(),
            egress_policy: EgressPolicy::default(),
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
            express_pages: false,
            visitor_pages_per_day: 0,
            express_browser: None,
            express_video_encoder: None,
            sealed_express: None,
            answers: None,
            https_only: false,
            in_enclave: false,
            sister_key: None,
            sisters: Vec::new(),
            calls_listen: None,
            public_address: None,
            auth_failure_threshold: DEFAULT_AUTH_FAILURE_THRESHOLD,
            auth_backoff_base_ms: DEFAULT_AUTH_BACKOFF_BASE_MS,
            auth_backoff_max_ms: DEFAULT_AUTH_BACKOFF_MAX_MS,
            auth_rate_limit_window_secs: DEFAULT_AUTH_RATE_LIMIT_WINDOW_SECS,
            auth_rate_limit_max_entries: DEFAULT_AUTH_RATE_LIMIT_MAX_ENTRIES,
            carrier_idle_timeout: Duration::from_secs(DEFAULT_CARRIER_IDLE_TIMEOUT_SECS),
            away_after: Duration::from_secs(5),
            stream_grace: Duration::from_secs(DEFAULT_STREAM_GRACE_SECS),
            max_pings_per_sec: DEFAULT_MAX_PINGS_PER_SEC,
            max_frames_per_sec: DEFAULT_MAX_FRAMES_PER_SEC,
            trusted_proxies: TrustedProxies::default(),
        }
    }
}

impl RelayConfig {
    /// Whether anyone may read Express pages on this relay's website.
    pub fn has_visitors(&self) -> bool {
        self.express_pages && self.visitor_pages_per_day > 0
    }

    /// How many connections from devices to take at once. Each needs an open file, and so does every
    /// website they open, so strangers who connect and stay silent must not get more than half of those
    /// the system allows. Many systems start programs with 1,024, so this raises the limit first.
    pub(crate) fn connection_limit(&self) -> usize {
        let wanted = self.effective_max_connections();
        let allowed = open_file_limit().map_or(wanted, |files| most_connections(wanted, files));
        if allowed < wanted {
            tracing::warn!(
                allowed,
                wanted,
                "the limit on open files leaves room for fewer connections"
            );
        }
        allowed
    }

    /// How many streams to keep for devices that are gone for longer than a minute. Each is an open
    /// connection to a website, so they get at most a quarter of the open files.
    pub(crate) fn kept_stream_limit(&self) -> usize {
        open_file_limit().map_or(MAX_KEPT_STREAMS, |files| {
            most_connections(MAX_KEPT_STREAMS, files / 2)
        })
    }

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

/// See [`RelayConfig::sister_key`]. Not shown when the settings are printed.
#[derive(Clone)]
pub struct SisterKey(String);

impl SisterKey {
    /// Refuses a key that is easy to guess, or that devices may hold.
    pub fn new(key: String, auth_token: &str) -> Result<Self> {
        validate_auth_token(&key)?;
        if key == auth_token {
            return Err(anyhow!(
                "the key for sister relays must differ from the relay's token, which devices may hold"
            ));
        }
        Ok(Self(key))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SisterKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SisterKey(hidden)")
    }
}

pub const DEFAULT_ANSWERS_MODEL: &str = "claude-opus-5-6";
pub const DEFAULT_ANSWERS_PER_DAY: u32 = 30;
const ANSWERS_URL: &str = "https://api.anthropic.com/v1/messages";

/// Who answers questions, and how many. Whoever owns the key pays for each.
#[derive(Clone)]
pub struct AnswersConfig {
    key: String,
    url: String,
    pub model: String,
    /// For everyone together. One person gets at most a quarter, except with the relay's own token.
    pub per_day: u32,
}

impl AnswersConfig {
    /// `url` is where requests go in place of Anthropic. The key travels there, so it has to be
    /// `https`, or this computer.
    pub fn new(key: String, model: String, per_day: u32, url: Option<String>) -> Result<Self> {
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_graphic()) {
            return Err(anyhow!("the key for answers must be printable ASCII"));
        }
        let url = url.unwrap_or_else(|| ANSWERS_URL.to_string());
        let parsed = url::Url::parse(&url)?;
        let is_here = match parsed.host() {
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            _ => false,
        };
        if parsed.scheme() != "https" && !(parsed.scheme() == "http" && is_here) {
            return Err(anyhow!("the address for answers must start with https://"));
        }
        Ok(Self {
            key,
            url: parsed.into(),
            model,
            per_day,
        })
    }

    pub(crate) fn key(&self) -> &str {
        &self.key
    }

    pub(crate) fn url(&self) -> &str {
        &self.url
    }
}

impl std::fmt::Debug for AnswersConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnswersConfig")
            .field("model", &self.model)
            .field("per_day", &self.per_day)
            .finish_non_exhaustive()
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

fn most_connections(wanted: usize, open_files: u64) -> usize {
    let half = usize::try_from(open_files / 2).unwrap_or(usize::MAX);
    wanted.min(half.max(1))
}

/// Raises the limit on open files as far as the system lets this program. `None` if there is none,
/// or if it is unknown.
#[cfg(target_os = "linux")]
fn open_file_limit() -> Option<u64> {
    use rustix::process::{getrlimit, setrlimit, Resource, Rlimit};
    let maximum = getrlimit(Resource::Nofile).maximum;
    let raised = Rlimit {
        current: maximum,
        maximum,
    };
    if let Err(e) = setrlimit(Resource::Nofile, raised) {
        tracing::warn!(error = %e, "could not raise the limit on open files");
    }
    getrlimit(Resource::Nofile).current
}

#[cfg(not(target_os = "linux"))]
fn open_file_limit() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_for_answers_never_travels_or_shows_in_the_open() {
        let config = |url: &str| {
            let (key, model) = ("sk-test".to_string(), "m".to_string());
            AnswersConfig::new(key, model, 1, Some(url.to_string()))
        };
        assert!(config("http://api.example.com/v1").is_err());
        assert!(config("http://localhost.example.com/").is_err());
        assert!(config("http://127.0.0.1:9/v1").is_ok());
        let shown = format!("{:?}", config("https://api.example.com/v1").unwrap());
        assert!(!shown.contains("sk-test"), "{shown}");
    }

    #[test]
    fn devices_get_at_most_half_of_the_open_files() {
        assert_eq!(most_connections(4096, 1024), 512);
        assert_eq!(most_connections(4096, 20_000), 4096);
        assert_eq!(most_connections(4096, 0), 1);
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
}
