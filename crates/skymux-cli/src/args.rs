use clap::{Parser, Subcommand};
use skymux_relay::{
    DEFAULT_DNS_CACHE_MAX_ENTRIES, DEFAULT_MAX_CONNECTIONS, DEFAULT_MAX_EDGE_REQUESTS_PER_CARRIER,
    DEFAULT_MAX_EDGE_RESPONSE_BYTES, MAX_ALLOWED_CONNECTIONS, MAX_ALLOWED_DNS_CACHE_ENTRIES,
    MAX_ALLOWED_EDGE_REQUESTS_PER_CARRIER, MAX_ALLOWED_EDGE_RESPONSE_BYTES,
};
use std::path::PathBuf;

macro_rules! everyday_commands {
    () => {
        "Use SkyMux
  connect         Turn SkyMux on. Start here
  doctor          Find out why it isn't working
  macos-proxy     Use SkyMux for the whole Mac, and undo it
  forget          Remove the saved relay from this computer

Run your own relay
  relay-ws        Start a relay that phones and laptops can use
  pair-code       Get a 6-digit code to connect a device
"
    };
}

const EVERYDAY_HELP: &str = concat!(
    everyday_commands!(),
    "
Run `skymux help` for every command, or `skymux connect -h` for one."
);

const FULL_HELP: &str = concat!(
    everyday_commands!(),
    "
Advanced
  direct          Turn SkyMux on without a relay, for scripts and apps
  client          Turn SkyMux on with every setting exposed
  relay           Start a relay that uses certificates instead of a token
  keygen          Create the certificates for `relay`
  pair            Write a setup file for the phone apps

SkyMux development
  eval-geo        Benchmark against a simulated 600 ms satellite link
  bench-origin    Serve test files for benchmarks
  bench-load      Generate load through a SOCKS5 proxy
  security-check  Run the security tests
  ffi-check       Run the C library tests
  replit-run      Run the hosted preview

Options
  -h, --help      Show help. Add it after any command
  -V, --version   Show the version

Set RUST_LOG=debug to see detailed logs."
);

#[derive(Parser)]
#[command(
    name = "skymux",
    version,
    about = "Make airplane Wi-Fi feel faster.",
    help_template = "{about}\n\n{usage-heading} skymux <command>{after-help}",
    after_help = EVERYDAY_HELP,
    after_long_help = FULL_HELP,
    arg_required_else_help = true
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

/// Options of `skymux connect`.
#[derive(clap::Args)]
pub(crate) struct ConnectArgs {
    /// A 6-digit code, a skymux://pair link in quotes, or a relay address
    #[arg(value_name = "CODE|LINK|RELAY")]
    pub(crate) target: Option<String>,
    /// Relay address, such as https://relay.example.com
    #[arg(long)]
    pub(crate) relay: Option<String>,
    /// Token or pass code for the relay (SKYMUX_AUTH_TOKEN or --auth-token-file keep it out of your shell history)
    #[arg(long, env = "SKYMUX_AUTH_TOKEN", hide_env_values = true)]
    pub(crate) auth_token: Option<String>,
    /// Read the token from a file
    #[arg(long, env = "SKYMUX_AUTH_TOKEN_FILE")]
    pub(crate) auth_token_file: Option<PathBuf>,
    /// Remember --relay and its token for next time (codes and links are always remembered)
    #[arg(long)]
    pub(crate) save: bool,
    /// Go without a relay, even if one is saved
    #[arg(long, conflicts_with_all = ["target", "relay", "save"])]
    pub(crate) direct: bool,
    /// How many connections to keep open to the relay
    #[arg(long, default_value_t = 8, value_parser = parse_carriers)]
    pub(crate) carriers: usize,
    /// Address for the SOCKS5 proxy
    #[arg(long, default_value = "127.0.0.1:1080")]
    pub(crate) socks_listen: String,
    /// Address for the HTTP proxy
    #[arg(long, default_value = "127.0.0.1:8080")]
    pub(crate) http_listen: String,
    /// Address for the dashboard and automatic proxy setup
    #[arg(long, default_value = "127.0.0.1:19840")]
    pub(crate) control_listen: String,
}

fn parse_carriers(raw: &str) -> std::result::Result<usize, String> {
    parse_bounded_usize(raw, "--carriers", 64)
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
pub(crate) enum Cmd {
    /// Turn SkyMux on
    ///
    /// With no arguments, uses the saved relay, or goes without one if none is saved.
    Connect(ConnectArgs),

    /// Remove the saved relay and its token from this computer
    Forget,

    /// Generate a private mTLS PKI (CA, relay cert/key, client cert/key)
    Keygen {
        /// Folder for the certificates and keys
        #[arg(long, default_value = "./pki")]
        out_dir: PathBuf,
        /// Domain name or IP address of the relay (repeatable)
        #[arg(long = "san")]
        sans: Vec<String>,
    },

    /// Run the ground Linux mTLS relay server
    Relay {
        /// Address to listen on
        #[arg(long, default_value = "0.0.0.0:8444")]
        listen: String,
        /// Certificate authority file
        #[arg(long)]
        ca_cert: PathBuf,
        /// Relay certificate file
        #[arg(long)]
        cert: PathBuf,
        /// Relay key file
        #[arg(long)]
        key: PathBuf,
        /// Let devices reach the relay's own localhost (testing only)
        #[arg(long, default_value_t = false)]
        allow_loopback: bool,
        /// Let devices reach the relay's private network
        #[arg(long, default_value_t = false)]
        allow_private: bool,
        /// Seconds to remember DNS answers (needs --allow-edge-tls)
        #[arg(long, default_value_t = 60)]
        dns_cache_ttl: u64,
        /// Send taps and page loads ahead of downloads
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        priority_scheduling: bool,
        /// Largest TCP segment to send, in bytes
        #[arg(long, default_value_t = 1280)]
        mss: u32,
        /// Extra certificate authority for edge requests
        #[arg(long)]
        edge_ca_cert: Option<PathBuf>,
        /// Explicitly opt in to 1-RTT Edge TLS termination, DNS caching, unrestricted egress ports, and peer/host logging (disabled by default)
        #[arg(long, env = "SKYMUX_ALLOW_EDGE_TLS", default_value_t = false)]
        allow_edge_tls: bool,
        /// Force blind zero-knowledge mode (enabled by default unless --allow-edge-tls is set)
        #[arg(long, env = "SKYMUX_ZERO_KNOWLEDGE", default_value_t = false)]
        zero_knowledge: bool,
        /// Load Express pages for devices that ask. The relay can read those pages, and only those
        #[arg(long, env = "SKYMUX_EXPRESS_PAGES", value_parser = clap::builder::FalseyValueParser::new())]
        express_pages: bool,
        #[command(flatten)]
        limits: RelayLimitsArgs,
    },

    /// Run a WebSocket relay (for Replit Reserved VM or behind HTTPS-only airline firewalls)
    RelayWs {
        /// Listen address (overrides PORT env var; defaults to 0.0.0.0:$PORT or 0.0.0.0:8080)
        #[arg(long, env = "SKYMUX_WS_LISTEN")]
        listen: Option<String>,
        /// Bearer auth token (prefer SKYMUX_AUTH_TOKEN env var or --auth-token-file to keep secrets out of process args)
        #[arg(long, env = "SKYMUX_AUTH_TOKEN", hide_env_values = true)]
        auth_token: Option<String>,
        /// Read bearer auth token from a file (recommended over passing --auth-token on the command line)
        #[arg(long, env = "SKYMUX_AUTH_TOKEN_FILE")]
        auth_token_file: Option<PathBuf>,
        /// Let devices reach the relay's own localhost (testing only)
        #[arg(long, default_value_t = false)]
        allow_loopback: bool,
        /// Let devices reach the relay's private network
        #[arg(long, default_value_t = false)]
        allow_private: bool,
        /// Seconds to remember DNS answers (needs --allow-edge-tls)
        #[arg(long, default_value_t = 60)]
        dns_cache_ttl: u64,
        /// Send taps and page loads ahead of downloads
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        priority_scheduling: bool,
        /// Largest TCP segment to send, in bytes
        #[arg(long, default_value_t = 1280)]
        mss: u32,
        /// Extra certificate authority for edge requests
        #[arg(long)]
        edge_ca_cert: Option<PathBuf>,
        /// Explicitly opt in to 1-RTT Edge TLS termination and non-zero-knowledge logging (disabled by default)
        #[arg(long, env = "SKYMUX_ALLOW_EDGE_TLS", default_value_t = false)]
        allow_edge_tls: bool,
        /// Force blind zero-knowledge mode (enabled by default for relay-ws unless --allow-edge-tls is set)
        #[arg(long, env = "SKYMUX_ZERO_KNOWLEDGE", default_value_t = false)]
        zero_knowledge: bool,
        /// Load Express pages for devices that ask. The relay can read those pages, and only those
        #[arg(long, env = "SKYMUX_EXPRESS_PAGES", value_parser = clap::builder::FalseyValueParser::new())]
        express_pages: bool,
        #[command(flatten)]
        limits: RelayLimitsArgs,
    },

    /// Run the local client (SOCKS5 + HTTP CONNECT + 1-RTT Edge Gateway + Flight Deck UI)
    Client {
        /// Relay address: wss://relay.example.com/mux, or host:port with certificates
        #[arg(long)]
        relay: String,
        /// Name in the relay's certificate
        #[arg(long, default_value = "localhost")]
        server_name: String,
        /// Certificate authority file (relays that use certificates)
        #[arg(long)]
        ca_cert: Option<PathBuf>,
        /// Client certificate file
        #[arg(long)]
        cert: Option<PathBuf>,
        /// Client key file
        #[arg(long)]
        key: Option<PathBuf>,
        /// Relay bearer auth token (prefer SKYMUX_AUTH_TOKEN env var or --auth-token-file)
        #[arg(long, env = "SKYMUX_AUTH_TOKEN", hide_env_values = true)]
        auth_token: Option<String>,
        /// Read relay bearer auth token from a file (keeps secrets out of process args)
        #[arg(long, env = "SKYMUX_AUTH_TOKEN_FILE")]
        auth_token_file: Option<PathBuf>,
        /// Allow sending bearer auth token over plaintext ws:// (local testing only)
        #[arg(long, default_value_t = false)]
        allow_insecure_ws: bool,
        /// How many connections to keep open to the relay
        #[arg(long, default_value_t = 12)]
        carriers: usize,
        /// Address for the SOCKS5 proxy
        #[arg(long, default_value = "127.0.0.1:1080")]
        socks_listen: String,
        /// Address for the HTTP proxy
        #[arg(long, default_value = "127.0.0.1:8080")]
        http_listen: String,
        /// Address for the edge proxy, which lets the relay read plain requests (off by default)
        #[arg(long)]
        accel_listen: Option<String>,
        /// Address for the dashboard (off by default)
        #[arg(long)]
        control_listen: Option<String>,
        /// Proxy credentials (`username:password`) for SOCKS5 RFC 1929 and HTTP Proxy-Authorization.
        /// Auto-generated per session when --lan-share or a non-loopback proxy address is used without explicit credentials.
        #[arg(long, env = "SKYMUX_PROXY_AUTH", hide_env_values = true)]
        proxy_auth: Option<String>,
        /// Read proxy credentials (`username:password`) from a file (keeps secrets out of process args)
        #[arg(long, env = "SKYMUX_PROXY_AUTH_FILE")]
        proxy_auth_file: Option<PathBuf>,
        /// Bearer token protecting sensitive Flight Deck / control routes (required for non-loopback control_listen)
        #[arg(long, env = "SKYMUX_CONTROL_TOKEN", hide_env_values = true)]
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
        /// Send the first data before the relay confirms a connection
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        optimistic_open: bool,
        /// Send taps and page loads ahead of downloads
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        priority_scheduling: bool,
        /// Replace connections that stop answering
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

    /// Find out why SkyMux isn't working
    ///
    /// Checks the Wi-Fi, the relay, its token, and this computer's ports and proxy settings.
    /// For a relay that uses certificates, give --ca-cert, --cert and --key; the report is JSON.
    Doctor {
        /// Relay to check instead of the saved one
        #[arg(long)]
        relay: Option<String>,
        /// Token to check instead of the saved one
        #[arg(long, env = "SKYMUX_AUTH_TOKEN", hide_env_values = true)]
        auth_token: Option<String>,
        /// Read the token from a file
        #[arg(long, env = "SKYMUX_AUTH_TOKEN_FILE")]
        auth_token_file: Option<PathBuf>,
        /// Print the results as JSON
        #[arg(long)]
        json: bool,
        /// Name in the relay's certificate
        #[arg(long, default_value = "localhost")]
        server_name: String,
        /// Certificate authority file from `skymux keygen`
        #[arg(long, requires_all = ["relay", "cert", "key"])]
        ca_cert: Option<PathBuf>,
        /// Client certificate file
        #[arg(long, requires = "ca_cert")]
        cert: Option<PathBuf>,
        /// Client key file
        #[arg(long, requires = "ca_cert")]
        key: Option<PathBuf>,
    },

    /// Turn macOS proxy settings on, and always restore what was there before
    MacosProxy {
        #[command(subcommand)]
        action: MacosProxyAction,
    },

    /// Generate a single copy-pasteable JSON pairing bundle for the Android/iOS app
    Pair {
        /// Relay address: wss://relay.example.com/mux, or host:port with certificates
        #[arg(long)]
        relay: String,
        /// Name in the relay's certificate
        #[arg(long, default_value = "localhost")]
        server_name: String,
        /// Folder with the certificates from `skymux keygen`
        #[arg(long, default_value = "./pki")]
        pki_dir: PathBuf,
        /// Relay token
        #[arg(long, env = "SKYMUX_AUTH_TOKEN", hide_env_values = true)]
        auth_token: Option<String>,
        /// Read bearer auth token from a file (keeps secrets out of process args)
        #[arg(long, env = "SKYMUX_AUTH_TOKEN_FILE")]
        auth_token_file: Option<PathBuf>,
        /// How many connections to keep open to the relay
        #[arg(long, default_value_t = 8)]
        carriers: usize,
        /// Write the pairing JSON bundle to a file with owner-only (0600) permissions instead of stdout
        #[arg(long)]
        out: Option<PathBuf>,
    },

    /// Issue a 6-digit one-time pairing code and skymux://pair magic link from a live WebSocket relay
    PairCode {
        /// Relay address, such as https://relay.example.com (default: the relay running on this computer)
        #[arg(long)]
        relay: Option<String>,
        /// Relay token
        #[arg(long, env = "SKYMUX_AUTH_TOKEN", hide_env_values = true)]
        auth_token: Option<String>,
        /// Read bearer auth token from a file (keeps secrets out of process args)
        #[arg(long, env = "SKYMUX_AUTH_TOKEN_FILE")]
        auth_token_file: Option<PathBuf>,
    },

    /// High-speed native Rust HTTP/1.1 origin for throughput & concurrency benchmarks
    BenchOrigin {
        /// Address to listen on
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
        /// geo-demo, demo or relay-ws
        #[arg(long, env = "SKYMUX_MODE")]
        mode: Option<String>,
    },

    /// Run the 18-part automated adversarial security judge (mTLS, SSRF, OOM, CSRF, LAN auth, static checks)
    SecurityCheck,

    /// Run the compiled C-FFI harness against an ephemeral mTLS relay
    FfiCheck {
        /// Compiled test program
        #[arg(long, default_value = "/tmp/skymux_test_ffi")]
        harness: PathBuf,
    },

    /// Run the pure-Rust 600 ms GEO satellite benchmark suite
    EvalGeo {
        /// Where to write the results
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
    use clap::CommandFactory;

    #[test]
    fn full_help_lists_every_command_once() {
        let mut cmd = Cli::command();
        let help = cmd.render_long_help().to_string();
        for sub in cmd.get_subcommands().filter(|c| c.get_name() != "help") {
            let line = format!("\n  {} ", sub.get_name());
            assert_eq!(help.matches(&line).count(), 1, "{} in help", sub.get_name());
        }
        assert!(!cmd.render_help().to_string().contains("bench-load"));
    }

    #[test]
    fn every_flag_is_explained() {
        for sub in Cli::command().get_subcommands() {
            // The proxy actions are documented one level down.
            for arg in sub
                .get_arguments()
                .filter(|_| !sub.get_name().starts_with("bench"))
            {
                assert!(
                    arg.get_help().is_some(),
                    "{} --{}",
                    sub.get_name(),
                    arg.get_id()
                );
            }
        }
    }

    #[test]
    fn printed_and_scripted_command_lines_keep_parsing() {
        for line in [
            // checkout_success.html
            "skymux connect --relay wss://relay.example.com/mux --auth-token CODE",
            // SkyMuxMenuBarApp.swift
            "skymux direct --socks-listen 127.0.0.1:1080 --http-listen 127.0.0.1:8080 --control-listen 127.0.0.1:19840",
            "skymux client --relay wss://r.example/mux --carriers 8 --control-listen 127.0.0.1:19840",
            "skymux macos-proxy on",
            // README.md and security_check
            "skymux doctor --relay r.example:443 --server-name r.example --ca-cert a --cert b --key c",
            "skymux pair-code --relay https://relay.example.com",
        ] {
            let parsed = Cli::try_parse_from(line.split(' '));
            assert!(parsed.is_ok(), "{line}: {}", parsed.err().unwrap());
        }
    }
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
