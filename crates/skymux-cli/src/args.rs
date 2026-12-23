use clap::{Parser, Subcommand};
use skymux_relay::{
    DEFAULT_DNS_CACHE_MAX_ENTRIES, DEFAULT_MAX_CONNECTIONS, DEFAULT_MAX_EDGE_REQUESTS_PER_CARRIER,
    DEFAULT_MAX_EDGE_RESPONSE_BYTES, MAX_ALLOWED_CONNECTIONS, MAX_ALLOWED_DNS_CACHE_ENTRIES,
    MAX_ALLOWED_EDGE_REQUESTS_PER_CARRIER, MAX_ALLOWED_EDGE_RESPONSE_BYTES,
};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "skymux",
    version,
    about = "Rust-native flight Wi-Fi mTLS multiplexer & accelerator"
)]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) cmd: Cmd,
}

fn parse_bounded_usize(raw: &str, flag: &str, max: usize) -> std::result::Result<usize, String> {
    let val: usize = raw
        .parse()
        .map_err(|_| format!("{flag} must be a positive integer between 1 and {max}"))?;
    if val == 0 || val > max {
        return Err(format!("{flag} must be between 1 and {max} (got {val})"));
    }
    Ok(val)
}

fn parse_max_connections(raw: &str) -> std::result::Result<usize, String> {
    parse_bounded_usize(raw, "--max-connections", MAX_ALLOWED_CONNECTIONS)
}

fn parse_max_edge_requests_per_carrier(raw: &str) -> std::result::Result<usize, String> {
    parse_bounded_usize(
        raw,
        "--max-edge-requests-per-carrier",
        MAX_ALLOWED_EDGE_REQUESTS_PER_CARRIER,
    )
}

fn parse_max_edge_response_bytes(raw: &str) -> std::result::Result<usize, String> {
    parse_bounded_usize(
        raw,
        "--max-edge-response-bytes",
        MAX_ALLOWED_EDGE_RESPONSE_BYTES,
    )
}

fn parse_dns_cache_max_entries(raw: &str) -> std::result::Result<usize, String> {
    parse_bounded_usize(
        raw,
        "--dns-cache-max-entries",
        MAX_ALLOWED_DNS_CACHE_ENTRIES,
    )
}

pub(crate) fn parse_nonzero_port(raw: &str) -> std::result::Result<u16, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("port must not be empty; expected an integer in 1..=65535".to_string());
    }
    if !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "invalid port {raw:?}; expected an integer in 1..=65535"
        ));
    }
    let port = trimmed
        .parse::<u16>()
        .map_err(|_| format!("invalid port {raw:?}; expected an integer in 1..=65535"))?;
    if port == 0 {
        return Err("port 0 is not allowed; expected an integer in 1..=65535".to_string());
    }
    Ok(port)
}

#[derive(clap::Args, Debug, Clone)]
pub(crate) struct RelayLimitsArgs {
    /// Maximum concurrent client carrier connections accepted by the relay
    #[arg(
        long,
        env = "SKYMUX_MAX_CONNECTIONS",
        default_value_t = DEFAULT_MAX_CONNECTIONS,
        value_parser = parse_max_connections,
    )]
    pub(crate) max_connections: usize,

    /// Maximum concurrent 1-RTT Edge HTTP requests per carrier
    #[arg(
        long,
        env = "SKYMUX_MAX_EDGE_REQUESTS_PER_CARRIER",
        default_value_t = DEFAULT_MAX_EDGE_REQUESTS_PER_CARRIER,
        value_parser = parse_max_edge_requests_per_carrier,
    )]
    pub(crate) max_edge_requests_per_carrier: usize,

    /// Maximum 1-RTT Edge HTTP response size in bytes (capped at protocol frame limit)
    #[arg(
        long,
        env = "SKYMUX_MAX_EDGE_RESPONSE_BYTES",
        default_value_t = DEFAULT_MAX_EDGE_RESPONSE_BYTES,
        value_parser = parse_max_edge_response_bytes,
    )]
    pub(crate) max_edge_response_bytes: usize,

    /// Maximum entries retained in the relay DNS cache (when DNS caching is enabled)
    #[arg(
        long,
        env = "SKYMUX_DNS_CACHE_MAX_ENTRIES",
        default_value_t = DEFAULT_DNS_CACHE_MAX_ENTRIES,
        value_parser = parse_dns_cache_max_entries,
    )]
    pub(crate) dns_cache_max_entries: usize,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
pub(crate) enum Cmd {
    /// Generate a private mTLS PKI (CA, relay cert/key, client cert/key)
    Keygen {
        #[arg(long, default_value = "./pki")]
        out_dir: PathBuf,
        #[arg(long = "san")]
        sans: Vec<String>,
    },

    /// Run the ground Linux mTLS relay server
    Relay {
        #[arg(long, default_value = "0.0.0.0:8444")]
        listen: String,
        #[arg(long)]
        ca_cert: PathBuf,
        #[arg(long)]
        cert: PathBuf,
        #[arg(long)]
        key: PathBuf,
        #[arg(long, default_value_t = false)]
        allow_loopback: bool,
        #[arg(long, default_value_t = false)]
        allow_private: bool,
        #[arg(long, default_value_t = 60)]
        dns_cache_ttl: u64,
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        priority_scheduling: bool,
        #[arg(long, default_value_t = 1280)]
        mss: u32,
        #[arg(long)]
        edge_ca_cert: Option<PathBuf>,
        /// Explicitly opt in to 1-RTT Edge TLS termination, DNS caching, unrestricted egress ports, and peer/host logging (disabled by default)
        #[arg(long, env = "SKYMUX_ALLOW_EDGE_TLS", default_value_t = false)]
        allow_edge_tls: bool,
        /// Force blind zero-knowledge mode (enabled by default unless --allow-edge-tls is set)
        #[arg(long, env = "SKYMUX_ZERO_KNOWLEDGE", default_value_t = false)]
        zero_knowledge: bool,
        #[command(flatten)]
        limits: RelayLimitsArgs,
    },

    /// Run a WebSocket relay (for Replit Reserved VM or behind HTTPS-only airline firewalls)
    RelayWs {
        /// Listen address (overrides PORT env var; defaults to 0.0.0.0:$PORT or 0.0.0.0:8080)
        #[arg(long, env = "SKYMUX_WS_LISTEN")]
        listen: Option<String>,
        /// Bearer auth token (prefer SKYMUX_AUTH_TOKEN env var or --auth-token-file to keep secrets out of process args)
        #[arg(long, env = "SKYMUX_AUTH_TOKEN")]
        auth_token: Option<String>,
        /// Read bearer auth token from a file (recommended over passing --auth-token on the command line)
        #[arg(long, env = "SKYMUX_AUTH_TOKEN_FILE")]
        auth_token_file: Option<PathBuf>,
        #[arg(long, default_value_t = false)]
        allow_loopback: bool,
        #[arg(long, default_value_t = false)]
        allow_private: bool,
        #[arg(long, default_value_t = 60)]
        dns_cache_ttl: u64,
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        priority_scheduling: bool,
        #[arg(long, default_value_t = 1280)]
        mss: u32,
        #[arg(long)]
        edge_ca_cert: Option<PathBuf>,
        /// Explicitly opt in to 1-RTT Edge TLS termination and non-zero-knowledge logging (disabled by default)
        #[arg(long, env = "SKYMUX_ALLOW_EDGE_TLS", default_value_t = false)]
        allow_edge_tls: bool,
        /// Force blind zero-knowledge mode (enabled by default for relay-ws unless --allow-edge-tls is set)
        #[arg(long, env = "SKYMUX_ZERO_KNOWLEDGE", default_value_t = false)]
        zero_knowledge: bool,
        #[command(flatten)]
        limits: RelayLimitsArgs,
    },

    /// Run the local client (SOCKS5 + HTTP CONNECT + 1-RTT Edge Gateway + Flight Deck UI)
    Client {
        #[arg(long)]
        relay: String,
        #[arg(long, default_value = "localhost")]
        server_name: String,
        #[arg(long)]
        ca_cert: Option<PathBuf>,
        #[arg(long)]
        cert: Option<PathBuf>,
        #[arg(long)]
        key: Option<PathBuf>,
        /// Relay bearer auth token (prefer SKYMUX_AUTH_TOKEN env var or --auth-token-file)
        #[arg(long, env = "SKYMUX_AUTH_TOKEN")]
        auth_token: Option<String>,
        /// Read relay bearer auth token from a file (keeps secrets out of process args)
        #[arg(long, env = "SKYMUX_AUTH_TOKEN_FILE")]
        auth_token_file: Option<PathBuf>,
        /// Allow sending bearer auth token over plaintext ws:// (local testing only)
        #[arg(long, default_value_t = false)]
        allow_insecure_ws: bool,
        #[arg(long, default_value_t = 12)]
        carriers: usize,
        #[arg(long, default_value = "127.0.0.1:1080")]
        socks_listen: String,
        #[arg(long, default_value = "127.0.0.1:8080")]
        http_listen: String,
        #[arg(long)]
        accel_listen: Option<String>,
        #[arg(long)]
        control_listen: Option<String>,
        /// Proxy credentials (`username:password`) for SOCKS5 RFC 1929 and HTTP Proxy-Authorization.
        /// Auto-generated per session when --lan-share or a non-loopback proxy address is used without explicit credentials.
        #[arg(long, env = "SKYMUX_PROXY_AUTH")]
        proxy_auth: Option<String>,
        /// Read proxy credentials (`username:password`) from a file (keeps secrets out of process args)
        #[arg(long, env = "SKYMUX_PROXY_AUTH_FILE")]
        proxy_auth_file: Option<PathBuf>,
        /// Bearer token protecting sensitive Flight Deck / control routes (required for non-loopback control_listen)
        #[arg(long, env = "SKYMUX_CONTROL_TOKEN")]
        control_auth_token: Option<String>,
        /// Read control server bearer token from a file (keeps secrets out of process args)
        #[arg(long, env = "SKYMUX_CONTROL_TOKEN_FILE")]
        control_auth_token_file: Option<PathBuf>,
        /// PEM certificate chain for HTTPS on the control listener (dedicated server cert or existing PKI server cert; requires --control-tls-key)
        #[arg(long, env = "SKYMUX_CONTROL_TLS_CERT")]
        control_tls_cert: Option<PathBuf>,
        /// PEM private key for HTTPS on the control listener (requires --control-tls-cert)
        #[arg(long, env = "SKYMUX_CONTROL_TLS_KEY")]
        control_tls_key: Option<PathBuf>,
        /// Allow serving plaintext HTTP on a non-loopback control listener (e.g. behind a TLS reverse proxy)
        #[arg(long, default_value_t = false)]
        allow_insecure_control_http: bool,
        /// Cabin Hub mode: bind SOCKS5/HTTP/Flight Deck on 0.0.0.0 with mandatory proxy authentication
        #[arg(long, default_value_t = false)]
        lan_share: bool,
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        optimistic_open: bool,
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        priority_scheduling: bool,
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        blackhole_watchdog: bool,
    },

    /// Run Direct Mode: steadier Wi-Fi with no relay (local DNS cache + retried connections)
    Direct {
        /// Address for the SOCKS5 proxy (this computer only)
        #[arg(long, default_value = "127.0.0.1:1080")]
        socks_listen: String,
        /// Address for the HTTP proxy (this computer only)
        #[arg(long, default_value = "127.0.0.1:8080")]
        http_listen: String,
        /// Address for the JSON status endpoint, such as 127.0.0.1:19840 (off by default)
        #[arg(long)]
        control_listen: Option<String>,
    },

    /// Verify relay reachability, mTLS authentication, RTT, and kernel congestion control
    Doctor {
        #[arg(long)]
        relay: String,
        #[arg(long, default_value = "localhost")]
        server_name: String,
        #[arg(long)]
        ca_cert: PathBuf,
        #[arg(long)]
        cert: PathBuf,
        #[arg(long)]
        key: PathBuf,
    },

    /// Turn macOS proxy settings on, and always restore what was there before
    MacosProxy {
        #[command(subcommand)]
        action: MacosProxyAction,
    },

    /// Generate a single copy-pasteable JSON pairing bundle for the Android/iOS app
    Pair {
        #[arg(long)]
        relay: String,
        #[arg(long, default_value = "localhost")]
        server_name: String,
        #[arg(long, default_value = "./pki")]
        pki_dir: PathBuf,
        #[arg(long, env = "SKYMUX_AUTH_TOKEN")]
        auth_token: Option<String>,
        /// Read bearer auth token from a file (keeps secrets out of process args)
        #[arg(long, env = "SKYMUX_AUTH_TOKEN_FILE")]
        auth_token_file: Option<PathBuf>,
        #[arg(long, default_value_t = 8)]
        carriers: usize,
        /// Write the pairing JSON bundle to a file with owner-only (0600) permissions instead of stdout
        #[arg(long)]
        out: Option<PathBuf>,
    },

    /// Issue a 6-digit one-time pairing code and skymux://pair magic link from a live WebSocket relay
    PairCode {
        /// Relay URL or host (e.g. https://skymux.replit.app or skymux.replit.app)
        #[arg(long, default_value = "https://skymux.replit.app")]
        relay: String,
        #[arg(long, env = "SKYMUX_AUTH_TOKEN")]
        auth_token: Option<String>,
        /// Read bearer auth token from a file (keeps secrets out of process args)
        #[arg(long, env = "SKYMUX_AUTH_TOKEN_FILE")]
        auth_token_file: Option<PathBuf>,
    },

    /// High-speed native Rust HTTP/1.1 origin for throughput & concurrency benchmarks
    BenchOrigin {
        #[arg(long, default_value = "127.0.0.1:19999")]
        listen: String,
    },

    /// High-speed native Rust SOCKS5 load generator (throughput & concurrent stream fanout)
    BenchLoad {
        #[arg(long)]
        socks: String,
        #[arg(long)]
        origin_host: String,
        #[arg(long)]
        origin_port: u16,
        #[arg(long, default_value = "/bulk8m")]
        path: String,
        #[arg(long, default_value_t = 8)]
        concurrency: usize,
        #[arg(long, default_value_t = 8)]
        requests: usize,
    },

    /// Run SkyMux on Replit (geo-demo, demo, or relay-ws) with allowlisted Preview gateway
    ReplitRun {
        /// Preview listen port in 1..=65535 (overrides PORT env var; defaults to 5000)
        #[arg(long, value_parser = parse_nonzero_port)]
        port: Option<u16>,
        #[arg(long, env = "SKYMUX_MODE")]
        mode: Option<String>,
    },

    /// Run the 18-part automated adversarial security judge (mTLS, SSRF, OOM, CSRF, LAN auth, static checks)
    SecurityCheck,

    /// Run the compiled C-FFI harness against an ephemeral mTLS relay
    FfiCheck {
        #[arg(long, default_value = "/tmp/skymux_test_ffi")]
        harness: PathBuf,
    },

    /// Run the pure-Rust 600 ms GEO satellite benchmark suite
    EvalGeo {
        #[arg(long, default_value = "generated-artifacts/geo_eval.json")]
        out: PathBuf,
    },
}

#[derive(Subcommand)]
pub(crate) enum MacosProxyAction {
    /// Save the current macOS proxy settings, then send this Mac's traffic through SkyMux
    On {
        /// Network service to change (default: the one carrying the default route, else Wi-Fi)
        #[arg(long)]
        service: Option<String>,
        #[arg(long, default_value_t = 1080)]
        socks_port: u16,
        #[arg(long, default_value_t = 8080)]
        http_port: u16,
        #[arg(long)]
        relay_host: Option<String>,
        /// Use SkyMux's proxy.pac instead of fixed proxies, e.g. http://127.0.0.1:19840/proxy.pac
        #[arg(long)]
        pac_url: Option<String>,
        #[arg(long)]
        snapshot_file: Option<PathBuf>,
    },
    /// Put back the proxy settings saved by `on`; does nothing when there are none
    Off {
        /// Only restore this network service (default: every service SkyMux changed)
        #[arg(long)]
        service: Option<String>,
        #[arg(long)]
        snapshot_file: Option<PathBuf>,
    },
    /// Wait until stdin closes, then run `off` (lets an app's settings outlive its crash safely)
    Guard {
        /// Also stop this SkyMux process once the settings are restored
        #[arg(long)]
        stop_pid: Option<u32>,
        #[arg(long)]
        snapshot_file: Option<PathBuf>,
    },
    /// Show saved settings and the current macOS proxy state
    Status {
        #[arg(long)]
        service: Option<String>,
        #[arg(long)]
        snapshot_file: Option<PathBuf>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::{EnvGuard, ENV_LOCK};

    #[test]
    fn relay_and_relay_ws_reject_zero_and_out_of_range_limits() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let bad_cases: &[(&str, String)] = &[
            ("--max-connections", "0".to_string()),
            ("--max-connections", "-1".to_string()),
            ("--max-connections", "abc".to_string()),
            (
                "--max-connections",
                (MAX_ALLOWED_CONNECTIONS + 1).to_string(),
            ),
            ("--max-edge-requests-per-carrier", "0".to_string()),
            (
                "--max-edge-requests-per-carrier",
                (MAX_ALLOWED_EDGE_REQUESTS_PER_CARRIER + 1).to_string(),
            ),
            ("--max-edge-response-bytes", "0".to_string()),
            (
                "--max-edge-response-bytes",
                (MAX_ALLOWED_EDGE_RESPONSE_BYTES + 1).to_string(),
            ),
            ("--dns-cache-max-entries", "0".to_string()),
            (
                "--dns-cache-max-entries",
                (MAX_ALLOWED_DNS_CACHE_ENTRIES + 1).to_string(),
            ),
        ];

        for (flag, val) in bad_cases {
            let res_relay = Cli::try_parse_from([
                "skymux",
                "relay",
                "--ca-cert",
                "ca.crt",
                "--cert",
                "relay.crt",
                "--key",
                "relay.key",
                flag,
                val,
            ]);
            assert!(res_relay.is_err(), "relay should reject {flag}={val}");

            let res_ws = Cli::try_parse_from([
                "skymux",
                "relay-ws",
                "--auth-token",
                "9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e",
                flag,
                val,
            ]);
            assert!(res_ws.is_err(), "relay-ws should reject {flag}={val}");
        }
    }

    #[test]
    fn relay_limits_respect_env_vars_and_flag_override() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::set(&[
            ("SKYMUX_MAX_CONNECTIONS", "400"),
            ("SKYMUX_MAX_EDGE_REQUESTS_PER_CARRIER", "24"),
            ("SKYMUX_MAX_EDGE_RESPONSE_BYTES", "262144"),
            ("SKYMUX_DNS_CACHE_MAX_ENTRIES", "256"),
        ]);

        let parsed_ws = Cli::try_parse_from([
            "skymux",
            "relay-ws",
            "--auth-token",
            "9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e",
            "--max-connections",
            "500",
        ]);
        let parsed_relay = Cli::try_parse_from([
            "skymux",
            "relay",
            "--ca-cert",
            "ca.crt",
            "--cert",
            "relay.crt",
            "--key",
            "relay.key",
        ]);

        // Also verify invalid env var value is rejected
        std::env::set_var("SKYMUX_MAX_CONNECTIONS", "0");
        let parsed_bad_env = Cli::try_parse_from([
            "skymux",
            "relay-ws",
            "--auth-token",
            "9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e",
        ]);

        match parsed_ws.unwrap().cmd {
            Cmd::RelayWs { limits, .. } => {
                assert_eq!(limits.max_connections, 500); // CLI flag overrides env var
                assert_eq!(limits.max_edge_requests_per_carrier, 24);
                assert_eq!(limits.max_edge_response_bytes, 262_144);
                assert_eq!(limits.dns_cache_max_entries, 256);
            }
            _ => panic!("unexpected command"),
        }

        match parsed_relay.unwrap().cmd {
            Cmd::Relay { limits, .. } => {
                assert_eq!(limits.max_connections, 400);
                assert_eq!(limits.max_edge_requests_per_carrier, 24);
                assert_eq!(limits.max_edge_response_bytes, 262_144);
                assert_eq!(limits.dns_cache_max_entries, 256);
            }
            _ => panic!("unexpected command"),
        }

        assert!(
            parsed_bad_env.is_err(),
            "zero SKYMUX_MAX_CONNECTIONS env var should be rejected"
        );
    }
}
