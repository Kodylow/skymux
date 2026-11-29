use anyhow::{anyhow, Result};
use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use skymux_client::{run_client_listeners, ClientListenConfig, ProxyAuth};
use skymux_core::{CarrierPool, PoolConfig};
use skymux_proto::{
    build_client_tls_config, build_https_server_tls_config, build_server_tls_config,
    generate_mtls_pki, parse_server_name, tune_tcp_stream, EgressPolicy, PROTO_MAGIC,
};
use skymux_relay::{
    run_relay, run_ws_relay, RelayConfig, DEFAULT_DNS_CACHE_MAX_ENTRIES, DEFAULT_MAX_CONNECTIONS,
    DEFAULT_MAX_EDGE_REQUESTS_PER_CARRIER, DEFAULT_MAX_EDGE_RESPONSE_BYTES,
    MAX_ALLOWED_CONNECTIONS, MAX_ALLOWED_DNS_CACHE_ENTRIES, MAX_ALLOWED_EDGE_REQUESTS_PER_CARRIER,
    MAX_ALLOWED_EDGE_RESPONSE_BYTES,
};
use std::fs;
use std::io::Write as _;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(
    name = "skymux",
    version,
    about = "Rust-native flight Wi-Fi mTLS multiplexer & accelerator"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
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

#[derive(clap::Args, Debug, Clone)]
struct RelayLimitsArgs {
    /// Maximum concurrent client carrier connections accepted by the relay
    #[arg(
        long,
        env = "SKYMUX_MAX_CONNECTIONS",
        default_value_t = DEFAULT_MAX_CONNECTIONS,
        value_parser = parse_max_connections,
    )]
    max_connections: usize,

    /// Maximum concurrent 1-RTT Edge HTTP requests per carrier
    #[arg(
        long,
        env = "SKYMUX_MAX_EDGE_REQUESTS_PER_CARRIER",
        default_value_t = DEFAULT_MAX_EDGE_REQUESTS_PER_CARRIER,
        value_parser = parse_max_edge_requests_per_carrier,
    )]
    max_edge_requests_per_carrier: usize,

    /// Maximum 1-RTT Edge HTTP response size in bytes (capped at protocol frame limit)
    #[arg(
        long,
        env = "SKYMUX_MAX_EDGE_RESPONSE_BYTES",
        default_value_t = DEFAULT_MAX_EDGE_RESPONSE_BYTES,
        value_parser = parse_max_edge_response_bytes,
    )]
    max_edge_response_bytes: usize,

    /// Maximum entries retained in the relay DNS cache (when DNS caching is enabled)
    #[arg(
        long,
        env = "SKYMUX_DNS_CACHE_MAX_ENTRIES",
        default_value_t = DEFAULT_DNS_CACHE_MAX_ENTRIES,
        value_parser = parse_dns_cache_max_entries,
    )]
    dns_cache_max_entries: usize,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
enum Cmd {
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

    /// Transactional macOS Wi-Fi proxy snapshot & restore (never wipes pre-existing proxies)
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
enum MacosProxyAction {
    /// Snapshot existing macOS proxy settings and enable SkyMux
    On {
        #[arg(long, default_value = "Wi-Fi")]
        service: String,
        #[arg(long, default_value_t = 1080)]
        socks_port: u16,
        #[arg(long, default_value_t = 8080)]
        http_port: u16,
        #[arg(long)]
        relay_host: Option<String>,
        #[arg(long)]
        snapshot_file: Option<PathBuf>,
    },
    /// Restore exact pre-SkyMux macOS proxy snapshot
    Off {
        #[arg(long, default_value = "Wi-Fi")]
        service: String,
        #[arg(long)]
        snapshot_file: Option<PathBuf>,
    },
    /// Inspect current snapshot and macOS proxy state
    Status {
        #[arg(long, default_value = "Wi-Fi")]
        service: String,
        #[arg(long)]
        snapshot_file: Option<PathBuf>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProxyEndpointState {
    pub enabled: bool,
    pub server: String,
    pub port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MacosProxySnapshot {
    pub service: String,
    pub socks: ProxyEndpointState,
    pub web: ProxyEndpointState,
    pub secure_web: ProxyEndpointState,
    pub bypass_domains: Vec<String>,
}

const DEFAULT_REPLIT_RUN_PORT: u16 = 5000;
const DEFAULT_RELAY_WS_LISTEN: &str = "0.0.0.0:8080";

fn parse_nonzero_port(raw: &str) -> std::result::Result<u16, String> {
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

fn parse_port_env_var(
    env_var: std::result::Result<String, std::env::VarError>,
) -> Result<Option<u16>> {
    match env_var {
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(anyhow!(
            "invalid PORT environment variable: value is not valid UTF-8; expected an integer in 1..=65535"
        )),
        Ok(raw) => parse_nonzero_port(&raw)
            .map(Some)
            .map_err(|msg| anyhow!("invalid PORT environment variable: {msg}")),
    }
}

fn resolve_replit_run_port(
    port_arg: Option<u16>,
    port_env: std::result::Result<String, std::env::VarError>,
) -> Result<u16> {
    if let Some(port) = port_arg {
        if port == 0 {
            return Err(anyhow!(
                "invalid --port value: port 0 is not allowed; expected an integer in 1..=65535"
            ));
        }
        return Ok(port);
    }
    Ok(parse_port_env_var(port_env)?.unwrap_or(DEFAULT_REPLIT_RUN_PORT))
}

fn resolve_relay_ws_listen(
    listen_arg: Option<String>,
    port_env: std::result::Result<String, std::env::VarError>,
) -> Result<String> {
    if let Some(listen) = listen_arg {
        return Ok(listen);
    }
    match parse_port_env_var(port_env)? {
        Some(port) => Ok(format!("0.0.0.0:{port}")),
        None => Ok(DEFAULT_RELAY_WS_LISTEN.to_string()),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_relay_config(
    listen_addr: String,
    allow_loopback: bool,
    allow_private: bool,
    dns_cache_ttl: u64,
    priority_scheduling: bool,
    mss: u32,
    edge_ca_cert: Option<PathBuf>,
    allow_edge_tls: bool,
    zero_knowledge: bool,
    limits: RelayLimitsArgs,
) -> RelayConfig {
    let effective_zero_knowledge = zero_knowledge || !allow_edge_tls;
    RelayConfig {
        listen_addr,
        egress_policy: EgressPolicy {
            allow_loopback,
            allow_private,
            allowed_ports: if effective_zero_knowledge {
                Some(vec![443])
            } else {
                None
            },
        },
        mss: Some(mss),
        dns_cache_ttl_secs: if effective_zero_knowledge {
            0
        } else {
            dns_cache_ttl
        },
        dns_cache_max_entries: limits.dns_cache_max_entries,
        priority_scheduling,
        max_streams_per_carrier: 256,
        max_edge_requests_per_carrier: limits.max_edge_requests_per_carrier,
        max_edge_response_bytes: limits.max_edge_response_bytes,
        max_connections: limits.max_connections,
        edge_ca_cert: if effective_zero_knowledge {
            None
        } else {
            edge_ca_cert
        },
        zero_knowledge: effective_zero_knowledge,
        ..RelayConfig::default()
    }
}

fn resolve_secret_value(
    inline: Option<String>,
    file: Option<PathBuf>,
    flag_name: &str,
) -> Result<Option<String>> {
    if inline.is_some() && file.is_some() {
        return Err(anyhow!(
            "cannot specify both --{flag_name} and --{flag_name}-file; choose one"
        ));
    }
    if let Some(path) = file {
        let raw = fs::read_to_string(&path)
            .map_err(|e| anyhow!("failed to read --{flag_name}-file {}: {e}", path.display()))?;
        let trimmed = raw.trim_end_matches(['\r', '\n']).to_string();
        if trimmed.trim().is_empty() {
            return Err(anyhow!("--{flag_name}-file {} is empty", path.display()));
        }
        return Ok(Some(trimmed));
    }
    if let Some(val) = inline {
        let trimmed = val.trim().to_string();
        if trimmed.is_empty() {
            return Err(anyhow!("--{flag_name} must not be empty"));
        }
        return Ok(Some(trimmed));
    }
    Ok(None)
}

fn is_loopback_host_str(host: &str) -> bool {
    let bare = host
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host.trim());
    if bare.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => v4.is_loopback(),
            IpAddr::V6(v6) => {
                v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
            }
        };
    }
    false
}

fn is_non_loopback_listen_addr(addr: &str) -> bool {
    let trimmed = addr.trim();
    if let Ok(sa) = trimmed.parse::<SocketAddr>() {
        return match sa.ip() {
            IpAddr::V4(v4) => !v4.is_loopback(),
            IpAddr::V6(v6) => {
                !(v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()))
            }
        };
    }
    if let Some(after_open) = trimmed.strip_prefix('[') {
        if let Some(close_idx) = after_open.find(']') {
            return !is_loopback_host_str(&after_open[..close_idx]);
        }
    }
    if let Some((host, _port)) = trimmed.rsplit_once(':') {
        return !is_loopback_host_str(host);
    }
    // Fail closed if address cannot be verified as loopback.
    true
}

fn random_temp_suffix() -> Result<String> {
    use ring::rand::{SecureRandom, SystemRandom};
    let rng = SystemRandom::new();
    let mut bytes = [0u8; 16];
    rng.fill(&mut bytes)
        .map_err(|_| anyhow!("failed to generate random temp-file suffix"))?;
    let mut hex = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

fn write_private_file_with_suffix_gen(
    path: &Path,
    contents: &[u8],
    mut next_suffix: impl FnMut() -> Result<String>,
) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            fs::create_dir_all(parent)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
        }
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("skymux");

    const MAX_ATTEMPTS: usize = 16;
    let mut opened: Option<(PathBuf, fs::File)> = None;
    for _ in 0..MAX_ATTEMPTS {
        let suffix = next_suffix()?;
        let candidate = path.with_file_name(format!(".{file_name}.tmp.{suffix}"));
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&candidate) {
            Ok(file) => {
                opened = Some((candidate, file));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }

    let (tmp_path, mut file) = opened.ok_or_else(|| {
        anyhow!(
            "failed to create exclusive temporary file for {} after {} attempts",
            path.display(),
            MAX_ATTEMPTS
        )
    })?;

    let write_res: Result<()> = (|| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(contents)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(())
}

fn write_private_file(path: &Path, contents: &[u8]) -> Result<()> {
    write_private_file_with_suffix_gen(path, contents, random_temp_suffix)
}

fn write_macos_proxy_snapshot(path: &Path, snap: &MacosProxySnapshot) -> Result<()> {
    let json = serde_json::to_string_pretty(snap)?;
    write_private_file(path, json.as_bytes())
}

fn write_pairing_bundle(path: &Path, bundle: &serde_json::Value) -> Result<()> {
    let json = serde_json::to_string(bundle)?;
    write_private_file(path, format!("{json}\n").as_bytes())
}

async fn run_pair_code(relay_raw: &str, auth_token: &str) -> Result<()> {
    use std::sync::Arc;
    use tokio::io::AsyncReadExt;

    let trimmed = relay_raw.trim();
    let (use_tls, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix("wss://") {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        (false, r)
    } else if let Some(r) = trimmed.strip_prefix("ws://") {
        (false, r)
    } else {
        (true, trimmed)
    };

    let authority = rest.split('/').next().unwrap_or(rest).trim();
    if authority.is_empty() {
        return Err(anyhow!("invalid relay host: {relay_raw:?}"));
    }
    let (host, port) = if let Some((h, p)) = authority.rsplit_once(':') {
        if let Ok(port_num) = p.parse::<u16>() {
            (h.to_string(), port_num)
        } else {
            (authority.to_string(), if use_tls { 443 } else { 80 })
        }
    } else {
        (authority.to_string(), if use_tls { 443 } else { 80 })
    };

    if !use_tls && host != "127.0.0.1" && host != "localhost" && host != "::1" {
        return Err(anyhow!(
            "refusing plaintext http:// pairing against non-loopback host {host:?}; use https://"
        ));
    }

    let req = format!(
        "POST /pair/issue HTTP/1.1\r\nHost: {authority}\r\nAuthorization: Bearer {auth_token}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );

    let tcp = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::net::TcpStream::connect((host.as_str(), port)),
    )
    .await
    .map_err(|_| anyhow!("timed out connecting to {authority}"))??;

    let mut raw_resp = Vec::new();
    if use_tls {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let tls_cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(tls_cfg));
        let server_name = rustls_pki_types::ServerName::try_from(host.clone())
            .map_err(|_| anyhow!("invalid TLS server name: {host:?}"))?;
        let mut stream =
            tokio::time::timeout(Duration::from_secs(10), connector.connect(server_name, tcp))
                .await
                .map_err(|_| anyhow!("TLS handshake timed out for {authority}"))??;
        stream.write_all(req.as_bytes()).await?;
        stream.flush().await?;
        let _ = tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut raw_resp))
            .await?;
    } else {
        let mut stream = tcp;
        stream.write_all(req.as_bytes()).await?;
        stream.flush().await?;
        let _ = tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut raw_resp))
            .await?;
    }

    let resp_str = String::from_utf8_lossy(&raw_resp);
    let (head, body) = resp_str
        .split_once("\r\n\r\n")
        .ok_or_else(|| anyhow!("malformed HTTP response from {authority}"))?;
    let status_line = head.lines().next().unwrap_or("");
    if !status_line.contains(" 200 ") {
        return Err(anyhow!(
            "relay rejected /pair/issue ({status_line}): {}",
            body.trim()
        ));
    }

    let parsed: serde_json::Value = serde_json::from_str(body.trim())?;
    let formatted = parsed
        .get("code")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("missing code in /pair/issue response"))?;
    let raw_code = parsed
        .get("raw_code")
        .and_then(|v| v.as_str())
        .unwrap_or(formatted);
    let ttl = parsed
        .get("expires_in_secs")
        .and_then(|v| v.as_u64())
        .unwrap_or(300);

    println!(
        "SkyMux One-Time Pairing Code (valid for {} min):\n",
        ttl / 60
    );
    println!("  Code:        {formatted}");
    println!("  Magic Link:  skymux://pair?relay={authority}&code={raw_code}");
    Ok(())
}

fn validate_networksetup_service(service: &str) -> Result<()> {
    if service.is_empty() || service.len() > 128 {
        return Err(anyhow!(
            "invalid networksetup service name: must be 1..=128 bytes"
        ));
    }
    if service != service.trim() {
        return Err(anyhow!(
            "invalid networksetup service name: must not have leading or trailing whitespace"
        ));
    }
    if service.starts_with('-') {
        return Err(anyhow!(
            "invalid networksetup service name {service:?}: must not start with '-'"
        ));
    }
    if service.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(anyhow!(
            "invalid networksetup service name: must not contain control characters"
        ));
    }
    if !service.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b' ' | b'-' | b'_' | b'.' | b'/' | b'(' | b')')
    }) {
        return Err(anyhow!(
            "invalid networksetup service name {service:?}: contains disallowed characters"
        ));
    }
    Ok(())
}

fn validate_networksetup_host_or_bypass(value: &str, label: &str) -> Result<()> {
    if value.is_empty() || value.len() > 255 {
        return Err(anyhow!(
            "invalid networksetup {label}: must be 1..=255 bytes"
        ));
    }
    if value.starts_with('-') {
        return Err(anyhow!(
            "invalid networksetup {label} {value:?}: must not start with '-'"
        ));
    }
    if value.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(anyhow!(
            "invalid networksetup {label}: must not contain whitespace or control characters"
        ));
    }
    if !value.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'/' | b'*' | b'[' | b']')
    }) {
        return Err(anyhow!(
            "invalid networksetup {label} {value:?}: contains disallowed characters"
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn build_client_listen_config(
    socks_listen: String,
    http_listen: String,
    accel_listen: Option<String>,
    control_listen: Option<String>,
    proxy_auth: Option<String>,
    proxy_auth_file: Option<PathBuf>,
    control_auth_token: Option<String>,
    control_auth_token_file: Option<PathBuf>,
    control_tls_cert: Option<PathBuf>,
    control_tls_key: Option<PathBuf>,
    allow_insecure_control_http: bool,
    lan_share: bool,
) -> Result<(ClientListenConfig, bool)> {
    let control_tls = match (control_tls_cert, control_tls_key) {
        (Some(cert), Some(key)) => Some(build_https_server_tls_config(&cert, &key)?),
        (Some(_), None) | (None, Some(_)) => {
            return Err(anyhow!(
                "--control-tls-cert and --control-tls-key must be provided together"
            ));
        }
        (None, None) => None,
    };
    let resolved_control_token = resolve_secret_value(
        control_auth_token,
        control_auth_token_file,
        "control-auth-token",
    )?;
    let resolved_proxy_auth_raw = resolve_secret_value(proxy_auth, proxy_auth_file, "proxy-auth")?;

    let rewrite_lan = |addr: String| -> String {
        if lan_share {
            addr.replacen("127.0.0.1:", "0.0.0.0:", 1)
        } else {
            addr
        }
    };
    let socks_listen = rewrite_lan(socks_listen);
    let http_listen = rewrite_lan(http_listen);
    let accel_listen = accel_listen.map(rewrite_lan);
    let ctrl = match control_listen {
        Some(c) => Some(rewrite_lan(c)),
        None if lan_share => Some("0.0.0.0:19840".to_string()),
        None => None,
    };

    let requires_proxy_auth = lan_share
        || is_non_loopback_listen_addr(&socks_listen)
        || is_non_loopback_listen_addr(&http_listen)
        || accel_listen
            .as_deref()
            .is_some_and(is_non_loopback_listen_addr);

    let (parsed_proxy_auth, generated_session_auth) = match resolved_proxy_auth_raw {
        Some(raw) => (Some(ProxyAuth::parse_colon_pair(&raw)?), false),
        None if requires_proxy_auth => (Some(ProxyAuth::generate_session()?), true),
        None => (None, false),
    };

    Ok((
        ClientListenConfig {
            socks_listen,
            http_listen,
            accel_listen,
            control_listen: ctrl,
            proxy_auth: parsed_proxy_auth,
            lan_share,
            control_auth_token: resolved_control_token,
            control_tls,
            allow_insecure_control_http,
            ..ClientListenConfig::default()
        },
        generated_session_auth,
    ))
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Keygen { out_dir, sans } => {
            generate_mtls_pki(&out_dir, &sans)?;
            println!("Generated mTLS PKI in {}", out_dir.display());
            println!("  CA cert:     {}/ca.crt", out_dir.display());
            println!(
                "  Relay pair:  {}/relay.crt + relay.key (0600)",
                out_dir.display()
            );
            println!(
                "  Client pair: {}/client.crt + client.key (0600)",
                out_dir.display()
            );
        }
        Cmd::Relay {
            listen,
            ca_cert,
            cert,
            key,
            allow_loopback,
            allow_private,
            dns_cache_ttl,
            priority_scheduling,
            mss,
            edge_ca_cert,
            allow_edge_tls,
            zero_knowledge,
            limits,
        } => {
            let tls_cfg = build_server_tls_config(&ca_cert, &cert, &key)?;
            let relay_cfg = build_relay_config(
                listen,
                allow_loopback,
                allow_private,
                dns_cache_ttl,
                priority_scheduling,
                mss,
                edge_ca_cert,
                allow_edge_tls,
                zero_knowledge,
                limits,
            );
            run_relay(relay_cfg, tls_cfg).await?;
        }
        Cmd::RelayWs {
            listen,
            auth_token,
            auth_token_file,
            allow_loopback,
            allow_private,
            dns_cache_ttl,
            priority_scheduling,
            mss,
            edge_ca_cert,
            allow_edge_tls,
            zero_knowledge,
            limits,
        } => {
            let resolved_auth_token =
                resolve_secret_value(auth_token, auth_token_file, "auth-token")?.ok_or_else(
                    || {
                        anyhow!(
                            "missing relay auth token: set SKYMUX_AUTH_TOKEN, --auth-token-file, or --auth-token"
                        )
                    },
                )?;
            let listen_addr = resolve_relay_ws_listen(listen, std::env::var("PORT"))?;
            let relay_cfg = build_relay_config(
                listen_addr,
                allow_loopback,
                allow_private,
                dns_cache_ttl,
                priority_scheduling,
                mss,
                edge_ca_cert,
                allow_edge_tls,
                zero_knowledge,
                limits,
            );
            run_ws_relay(relay_cfg, resolved_auth_token).await?;
        }
        Cmd::Client {
            relay,
            server_name,
            ca_cert,
            cert,
            key,
            auth_token,
            auth_token_file,
            allow_insecure_ws,
            carriers,
            socks_listen,
            http_listen,
            accel_listen,
            control_listen,
            proxy_auth,
            proxy_auth_file,
            control_auth_token,
            control_auth_token_file,
            control_tls_cert,
            control_tls_key,
            allow_insecure_control_http,
            lan_share,
            optimistic_open,
            priority_scheduling,
            blackhole_watchdog,
        } => {
            let resolved_auth_token =
                resolve_secret_value(auth_token, auth_token_file, "auth-token")?;
            let (listen_cfg, generated_session_auth) = build_client_listen_config(
                socks_listen,
                http_listen,
                accel_listen,
                control_listen,
                proxy_auth,
                proxy_auth_file,
                control_auth_token,
                control_auth_token_file,
                control_tls_cert,
                control_tls_key,
                allow_insecure_control_http,
                lan_share,
            )?;
            let is_ws = relay.starts_with("ws://") || relay.starts_with("wss://");
            let pool_cfg = PoolConfig {
                relay_addr: relay,
                server_name,
                num_carriers: carriers,
                optimistic_open,
                priority_scheduling,
                blackhole_watchdog,
                mss: Some(1280),
                auth_token: resolved_auth_token,
                allow_insecure_ws,
                relay_spki_pin_sha256: None,
            };
            let pool = if is_ws {
                CarrierPool::start_ws(pool_cfg)?
            } else {
                let ca = ca_cert.ok_or_else(|| anyhow!("--ca-cert required for mTLS relay"))?;
                let c = cert.ok_or_else(|| anyhow!("--cert required for mTLS relay"))?;
                let k = key.ok_or_else(|| anyhow!("--key required for mTLS relay"))?;
                let tls_cfg = build_client_tls_config(&ca, &c, &k)?;
                CarrierPool::start(pool_cfg, tls_cfg)?
            };
            if generated_session_auth {
                if let Some(ref auth) = listen_cfg.proxy_auth {
                    eprintln!(
                        "SkyMux LAN proxy authentication enabled (generated per-session credentials): username={} password={}",
                        auth.username, auth.password
                    );
                }
            }
            run_client_listeners(pool, listen_cfg).await?;
        }
        Cmd::Doctor {
            relay,
            server_name,
            ca_cert,
            cert,
            key,
        } => {
            run_doctor(&relay, &server_name, &ca_cert, &cert, &key).await?;
        }
        Cmd::MacosProxy { action } => {
            handle_macos_proxy(action)?;
        }
        Cmd::Pair {
            relay,
            server_name,
            pki_dir,
            auth_token,
            auth_token_file,
            carriers,
            out,
        } => {
            let resolved_auth_token =
                resolve_secret_value(auth_token, auth_token_file, "auth-token")?;
            let bundle = if relay.starts_with("ws://") || relay.starts_with("wss://") {
                let tok = resolved_auth_token.ok_or_else(|| {
                    anyhow!(
                        "SKYMUX_AUTH_TOKEN, --auth-token-file, or --auth-token required for ws:// or wss:// pairing"
                    )
                })?;
                serde_json::json!({
                    "schema": "skymux-pair-v1",
                    "relay": relay,
                    "server_name": server_name,
                    "carriers": carriers,
                    "auth_token": tok,
                })
            } else {
                let ca_pem = std::fs::read_to_string(pki_dir.join("ca.crt"))?;
                let cert_pem = std::fs::read_to_string(pki_dir.join("client.crt"))?;
                let key_pem = std::fs::read_to_string(pki_dir.join("client.key"))?;
                serde_json::json!({
                    "schema": "skymux-pair-v1",
                    "relay": relay,
                    "server_name": server_name,
                    "carriers": carriers,
                    "ca_cert_pem": ca_pem,
                    "client_cert_pem": cert_pem,
                    "client_key_pem": key_pem,
                })
            };
            if let Some(out_path) = out {
                write_pairing_bundle(&out_path, &bundle)?;
                println!(
                    "Wrote SkyMux pairing bundle to {} (0600)",
                    out_path.display()
                );
            } else {
                println!("{}", serde_json::to_string(&bundle)?);
            }
        }
        Cmd::PairCode {
            relay,
            auth_token,
            auth_token_file,
        } => {
            let tok = resolve_secret_value(auth_token, auth_token_file, "auth-token")?.ok_or_else(
                || {
                    anyhow!(
                        "SKYMUX_AUTH_TOKEN, --auth-token-file, or --auth-token required to issue a pairing code"
                    )
                },
            )?;
            run_pair_code(&relay, &tok).await?;
        }
        Cmd::BenchOrigin { listen } => run_bench_origin(&listen).await?,
        Cmd::BenchLoad {
            socks,
            origin_host,
            origin_port,
            path,
            concurrency,
            requests,
        } => {
            run_bench_load(
                &socks,
                &origin_host,
                origin_port,
                &path,
                concurrency,
                requests,
            )
            .await?
        }
        Cmd::ReplitRun { port, mode } => {
            let resolved_port = resolve_replit_run_port(port, std::env::var("PORT"))?;
            skymux_eval::preview::run_replit_supervisor(resolved_port, mode).await?;
        }
        Cmd::SecurityCheck => {
            skymux_eval::security_check::run_security_check().await?;
        }
        Cmd::FfiCheck { harness } => {
            skymux_eval::ffi_check::run_ffi_check(&harness).await?;
        }
        Cmd::EvalGeo { out } => {
            skymux_eval::bench::run_geo_eval(&out).await?;
        }
    }
    Ok(())
}

async fn run_bench_origin(listen: &str) -> Result<()> {
    use tokio::io::AsyncReadExt;
    let listener = tokio::net::TcpListener::bind(listen).await?;
    // Incompressible pseudo-random 8 MiB payload (realistic HTTPS/TLS ciphertext & media)
    let mut rng_buf = vec![0u8; 8 * 1024 * 1024];
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    for chunk in rng_buf.as_chunks_mut::<8>().0 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        chunk.copy_from_slice(&state.to_le_bytes());
    }
    let bulk8m = std::sync::Arc::new(rng_buf);
    let html2m = std::sync::Arc::new(
        "<html><body><article><h1>SkyMux Satellite Benchmark</h1><p>Structured HTML/JSON payload for wire compression proof.</p></article></body></html>\n"
            .repeat(14_000)
            .into_bytes(),
    );
    let api_body = std::sync::Arc::new(b"{\"ok\":true,\"service\":\"skymux-bench\"}\n".to_vec());

    loop {
        let (mut s, _) = listener.accept().await?;
        let _ = s.set_nodelay(true);
        let b8 = bulk8m.clone();
        let h2 = html2m.clone();
        let api = api_body.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            let Ok(n) = s.read(&mut buf).await else {
                return;
            };
            if n == 0 {
                return;
            }
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/api");
            let body: &[u8] = match path {
                "/bulk8m" => &b8,
                "/html2m" => &h2,
                _ => &api,
            };
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = s.write_all(hdr.as_bytes()).await;
            let _ = s.write_all(body).await;
            let _ = s.shutdown().await;
        });
    }
}

async fn socks5_http_get(socks: &str, host: &str, port: u16, path: &str) -> Result<usize> {
    use tokio::io::AsyncReadExt;
    let mut s = TcpStream::connect(socks).await?;
    let _ = s.set_nodelay(true);
    s.write_all(&[0x05, 0x01, 0x00]).await?;
    let mut rep = [0u8; 2];
    s.read_exact(&mut rep).await?;
    if rep != [0x05, 0x00] {
        return Err(anyhow!("socks5 auth rejected"));
    }
    let mut req = Vec::with_capacity(7 + host.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00, 0x03, host.len() as u8]);
    req.extend_from_slice(host.as_bytes());
    req.extend_from_slice(&port.to_be_bytes());
    s.write_all(&req).await?;
    let mut hdr = [0u8; 4];
    s.read_exact(&mut hdr).await?;
    if hdr[1] != 0x00 {
        return Err(anyhow!("socks5 connect failed: {}", hdr[1]));
    }
    match hdr[3] {
        0x01 => {
            let mut skip = [0u8; 6];
            s.read_exact(&mut skip).await?;
        }
        0x03 => {
            let mut l = [0u8; 1];
            s.read_exact(&mut l).await?;
            let mut skip = vec![0u8; l[0] as usize + 2];
            s.read_exact(&mut skip).await?;
        }
        0x04 => {
            let mut skip = [0u8; 18];
            s.read_exact(&mut skip).await?;
        }
        _ => return Err(anyhow!("bad socks5 atyp")),
    }
    let http_req =
        format!("GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n");
    s.write_all(http_req.as_bytes()).await?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0usize;
    loop {
        let n = s.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        total += n;
    }
    Ok(total)
}

async fn run_bench_load(
    socks: &str,
    origin_host: &str,
    origin_port: u16,
    path: &str,
    concurrency: usize,
    requests: usize,
) -> Result<()> {
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(concurrency.max(1)));
    let t0 = Instant::now();
    let mut handles = Vec::with_capacity(requests);
    for _ in 0..requests {
        let permit = sem.clone().acquire_owned().await?;
        let s = socks.to_string();
        let h = origin_host.to_string();
        let p = path.to_string();
        handles.push(tokio::spawn(async move {
            let _permit = permit;
            let st = Instant::now();
            let res = socks5_http_get(&s, &h, origin_port, &p).await;
            (res, st.elapsed().as_secs_f64() * 1000.0)
        }));
    }
    let mut ok = 0usize;
    let mut bytes = 0usize;
    let mut lats = Vec::new();
    for jh in handles {
        if let Ok((Ok(n), ms)) = jh.await {
            ok += 1;
            bytes += n;
            lats.push(ms);
        }
    }
    let wall_s = t0.elapsed().as_secs_f64();
    lats.sort_by(|a, b| a.total_cmp(b));
    let p50 = lats.get(lats.len() / 2).copied().unwrap_or(0.0);
    let p95 = lats
        .get(((lats.len().saturating_sub(1)) * 95) / 100)
        .copied()
        .unwrap_or(0.0);
    let mb_s = (bytes as f64 / (1024.0 * 1024.0)) / wall_s.max(1e-6);
    let rps = ok as f64 / wall_s.max(1e-6);
    let out = serde_json::json!({
        "ok": ok,
        "total": requests,
        "bytes": bytes,
        "wall_ms": (wall_s * 1000.0 * 10.0).round() / 10.0,
        "mb_per_sec": (mb_s * 10.0).round() / 10.0,
        "req_per_sec": (rps * 10.0).round() / 10.0,
        "p50_ms": (p50 * 10.0).round() / 10.0,
        "p95_ms": (p95 * 10.0).round() / 10.0,
    });
    println!("{out}");
    Ok(())
}

async fn run_doctor(
    relay: &str,
    server_name: &str,
    ca_cert: &Path,
    cert: &Path,
    key: &Path,
) -> Result<()> {
    let tls_cfg = build_client_tls_config(ca_cert, cert, key)?;
    let sname = parse_server_name(server_name)?;
    let t0 = Instant::now();
    let tcp = tokio::time::timeout(Duration::from_secs(8), TcpStream::connect(relay)).await??;
    let tcp_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let tune = tune_tcp_stream(&tcp, Some(1280));

    let t1 = Instant::now();
    let connector = TlsConnector::from(tls_cfg);
    let mut tls =
        tokio::time::timeout(Duration::from_secs(8), connector.connect(sname, tcp)).await??;
    let tls_ms = t1.elapsed().as_secs_f64() * 1000.0;

    tls.write_all(PROTO_MAGIC).await?;
    let ping = skymux_proto::Frame::ping(1, 12345);
    let t2 = Instant::now();
    skymux_proto::write_frame(&mut tls, &ping).await?;
    tls.flush().await?;
    let pong =
        tokio::time::timeout(Duration::from_secs(8), skymux_proto::read_frame(&mut tls)).await??;
    let ping_ms = t2.elapsed().as_secs_f64() * 1000.0;

    let report = serde_json::json!({
        "ok": pong.frame_type == skymux_proto::FrameType::Pong,
        "relay": relay,
        "server_name": server_name,
        "tcp_connect_ms": (tcp_ms * 10.0).round() / 10.0,
        "mtls_handshake_ms": (tls_ms * 10.0).round() / 10.0,
        "frame_ping_rtt_ms": (ping_ms * 10.0).round() / 10.0,
        "socket_tuning": tune,
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

fn default_snapshot_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(home).join(".config/skymux/proxy-snapshot.json")
}

fn parse_networksetup_proxy(output: &str) -> ProxyEndpointState {
    let mut enabled = false;
    let mut server = String::new();
    let mut port = 0u16;
    for line in output.lines() {
        if let Some((k, v)) = line.split_once(':') {
            let v = v.trim();
            match k.trim() {
                "Enabled" => enabled = v.eq_ignore_ascii_case("yes"),
                "Server" => server = v.to_string(),
                "Port" => port = v.parse().unwrap_or(0),
                _ => {}
            }
        }
    }
    ProxyEndpointState {
        enabled,
        server,
        port,
    }
}

fn run_networksetup(args: &[&str]) -> Result<String> {
    let out = Command::new("networksetup").args(args).output()?;
    if !out.status.success() {
        return Err(anyhow!(
            "networksetup {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

fn validate_macos_proxy_action(action: &MacosProxyAction) -> Result<()> {
    match action {
        MacosProxyAction::On {
            service,
            relay_host,
            ..
        } => {
            validate_networksetup_service(service)?;
            if let Some(ref rh) = relay_host {
                validate_networksetup_host_or_bypass(rh, "relay_host")?;
            }
        }
        MacosProxyAction::Off { service, .. } | MacosProxyAction::Status { service, .. } => {
            validate_networksetup_service(service)?;
        }
    }
    Ok(())
}

fn validate_macos_proxy_snapshot(snap: &MacosProxySnapshot) -> Result<()> {
    validate_networksetup_service(&snap.service)?;
    if snap.socks.enabled {
        validate_networksetup_host_or_bypass(&snap.socks.server, "socks.server")?;
    }
    if snap.web.enabled {
        validate_networksetup_host_or_bypass(&snap.web.server, "web.server")?;
    }
    if snap.secure_web.enabled {
        validate_networksetup_host_or_bypass(&snap.secure_web.server, "secure_web.server")?;
    }
    for b in &snap.bypass_domains {
        validate_networksetup_host_or_bypass(b, "bypass_domain")?;
    }
    Ok(())
}

fn handle_macos_proxy(action: MacosProxyAction) -> Result<()> {
    // Always validate arguments against flag/control-character injection regardless of OS.
    validate_macos_proxy_action(&action)?;
    if !cfg!(target_os = "macos") {
        return Err(anyhow!(
            "macos-proxy requires macOS (networksetup); snapshot parser and input validation are unit-tested on all platforms"
        ));
    }
    match action {
        MacosProxyAction::On {
            service,
            socks_port,
            http_port,
            relay_host,
            snapshot_file,
        } => {
            let snap_path = snapshot_file.unwrap_or_else(default_snapshot_path);
            if !snap_path.exists() {
                let socks = parse_networksetup_proxy(&run_networksetup(&[
                    "-getsocksfirewallproxy",
                    &service,
                ])?);
                let web = parse_networksetup_proxy(&run_networksetup(&["-getwebproxy", &service])?);
                let secure_web =
                    parse_networksetup_proxy(&run_networksetup(&["-getsecurewebproxy", &service])?);
                let bypass_raw = run_networksetup(&["-getproxybypassdomains", &service])?;
                let bypass_domains: Vec<String> = bypass_raw
                    .lines()
                    .map(|l| l.trim().to_string())
                    .filter(|l| !l.is_empty() && !l.starts_with("There aren't any"))
                    .collect();
                let snap = MacosProxySnapshot {
                    service: service.clone(),
                    socks,
                    web,
                    secure_web,
                    bypass_domains,
                };
                write_macos_proxy_snapshot(&snap_path, &snap)?;
            }

            let mut bypass = vec![
                "127.0.0.1".to_string(),
                "localhost".to_string(),
                "*.local".to_string(),
                "169.254/16".to_string(),
            ];
            if let Some(rh) = relay_host {
                bypass.push(rh);
            }
            let mut bypass_args: Vec<&str> = vec!["-setproxybypassdomains", &service];
            for b in &bypass {
                bypass_args.push(b.as_str());
            }
            run_networksetup(&bypass_args)?;
            let sp = socks_port.to_string();
            let hp = http_port.to_string();
            run_networksetup(&["-setsocksfirewallproxy", &service, "127.0.0.1", &sp])?;
            run_networksetup(&["-setsocksfirewallproxystate", &service, "on"])?;
            run_networksetup(&["-setwebproxy", &service, "127.0.0.1", &hp])?;
            run_networksetup(&["-setwebproxystate", &service, "on"])?;
            run_networksetup(&["-setsecurewebproxy", &service, "127.0.0.1", &hp])?;
            run_networksetup(&["-setsecurewebproxystate", &service, "on"])?;
            println!(
                "SkyMux proxy enabled on {service} (pre-existing settings snapshotted to {})",
                snap_path.display()
            );
        }
        MacosProxyAction::Off {
            service,
            snapshot_file,
        } => {
            let snap_path = snapshot_file.unwrap_or_else(default_snapshot_path);
            if !snap_path.exists() {
                return Err(anyhow!(
                    "no snapshot found at {}; refusing to wipe unknown proxy settings",
                    snap_path.display()
                ));
            }
            let snap: MacosProxySnapshot = serde_json::from_str(&fs::read_to_string(&snap_path)?)?;
            validate_macos_proxy_snapshot(&snap)?;
            let svc = &snap.service;
            if snap.socks.enabled {
                let p = snap.socks.port.to_string();
                run_networksetup(&["-setsocksfirewallproxy", svc, &snap.socks.server, &p])?;
                run_networksetup(&["-setsocksfirewallproxystate", svc, "on"])?;
            } else {
                run_networksetup(&["-setsocksfirewallproxystate", svc, "off"])?;
            }
            if snap.web.enabled {
                let p = snap.web.port.to_string();
                run_networksetup(&["-setwebproxy", svc, &snap.web.server, &p])?;
                run_networksetup(&["-setwebproxystate", svc, "on"])?;
            } else {
                run_networksetup(&["-setwebproxystate", svc, "off"])?;
            }
            if snap.secure_web.enabled {
                let p = snap.secure_web.port.to_string();
                run_networksetup(&["-setsecurewebproxy", svc, &snap.secure_web.server, &p])?;
                run_networksetup(&["-setsecurewebproxystate", svc, "on"])?;
            } else {
                run_networksetup(&["-setsecurewebproxystate", svc, "off"])?;
            }
            let mut bypass_args: Vec<&str> = vec!["-setproxybypassdomains", svc];
            if snap.bypass_domains.is_empty() {
                bypass_args.push("Empty");
            } else {
                for b in &snap.bypass_domains {
                    bypass_args.push(b.as_str());
                }
            }
            run_networksetup(&bypass_args)?;
            fs::remove_file(&snap_path)?;
            println!("Restored exact pre-SkyMux proxy snapshot on {service}");
        }
        MacosProxyAction::Status {
            service,
            snapshot_file,
        } => {
            let snap_path = snapshot_file.unwrap_or_else(default_snapshot_path);
            println!(
                "Snapshot present: {} ({})",
                snap_path.exists(),
                snap_path.display()
            );
            println!(
                "SOCKS:\n{}",
                run_networksetup(&["-getsocksfirewallproxy", &service])?
            );
            println!(
                "HTTPS:\n{}",
                run_networksetup(&["-getsecurewebproxy", &service])?
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct EnvGuard {
        saved: Vec<(&'static str, Option<String>)>,
    }

    impl EnvGuard {
        fn set(vars: &[(&'static str, &str)]) -> Self {
            let mut saved = Vec::with_capacity(vars.len());
            for &(k, v) in vars {
                saved.push((k, std::env::var(k).ok()));
                std::env::set_var(k, v);
            }
            Self { saved }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (k, prev) in self.saved.iter().rev() {
                match prev {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    #[test]
    fn parses_networksetup_output_accurately() {
        let sample = "Enabled: Yes\nServer: proxy.corp.internal\nPort: 8888\nAuthenticated Proxy Enabled: 0\n";
        let st = parse_networksetup_proxy(sample);
        assert_eq!(
            st,
            ProxyEndpointState {
                enabled: true,
                server: "proxy.corp.internal".to_string(),
                port: 8888,
            }
        );
    }

    #[test]
    fn relay_and_relay_ws_cli_default_to_zero_knowledge_until_explicit_edge_opt_in() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cli = Cli::try_parse_from([
            "skymux",
            "relay",
            "--ca-cert",
            "ca.crt",
            "--cert",
            "relay.crt",
            "--key",
            "relay.key",
            "--edge-ca-cert",
            "edge.crt",
        ])
        .unwrap();
        match cli.cmd {
            Cmd::Relay {
                listen,
                allow_loopback,
                allow_private,
                dns_cache_ttl,
                priority_scheduling,
                mss,
                edge_ca_cert,
                allow_edge_tls,
                zero_knowledge,
                limits,
                ..
            } => {
                assert!(!allow_edge_tls);
                let cfg = build_relay_config(
                    listen,
                    allow_loopback,
                    allow_private,
                    dns_cache_ttl,
                    priority_scheduling,
                    mss,
                    edge_ca_cert,
                    allow_edge_tls,
                    zero_knowledge,
                    limits,
                );
                assert!(cfg.zero_knowledge);
                assert_eq!(cfg.dns_cache_ttl_secs, 0);
                assert_eq!(cfg.egress_policy.allowed_ports, Some(vec![443]));
                assert!(cfg.edge_ca_cert.is_none());
                assert_eq!(cfg.max_connections, DEFAULT_MAX_CONNECTIONS);
                assert_eq!(
                    cfg.max_edge_requests_per_carrier,
                    DEFAULT_MAX_EDGE_REQUESTS_PER_CARRIER
                );
                assert_eq!(cfg.max_edge_response_bytes, DEFAULT_MAX_EDGE_RESPONSE_BYTES);
                assert_eq!(cfg.dns_cache_max_entries, DEFAULT_DNS_CACHE_MAX_ENTRIES);
            }
            _ => panic!("unexpected command"),
        }

        let cli_opt_in = Cli::try_parse_from([
            "skymux",
            "relay",
            "--ca-cert",
            "ca.crt",
            "--cert",
            "relay.crt",
            "--key",
            "relay.key",
            "--edge-ca-cert",
            "edge.crt",
            "--allow-edge-tls",
        ])
        .unwrap();
        match cli_opt_in.cmd {
            Cmd::Relay {
                listen,
                allow_loopback,
                allow_private,
                dns_cache_ttl,
                priority_scheduling,
                mss,
                edge_ca_cert,
                allow_edge_tls,
                zero_knowledge,
                limits,
                ..
            } => {
                assert!(allow_edge_tls);
                let cfg = build_relay_config(
                    listen,
                    allow_loopback,
                    allow_private,
                    dns_cache_ttl,
                    priority_scheduling,
                    mss,
                    edge_ca_cert,
                    allow_edge_tls,
                    zero_knowledge,
                    limits,
                );
                assert!(!cfg.zero_knowledge);
                assert_eq!(cfg.dns_cache_ttl_secs, 60);
                assert_eq!(cfg.egress_policy.allowed_ports, None);
                assert_eq!(cfg.edge_ca_cert, Some(PathBuf::from("edge.crt")));
            }
            _ => panic!("unexpected command"),
        }

        let cli_ws = Cli::try_parse_from([
            "skymux",
            "relay-ws",
            "--auth-token",
            "9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e",
        ])
        .unwrap();
        match cli_ws.cmd {
            Cmd::RelayWs {
                listen,
                allow_loopback,
                allow_private,
                dns_cache_ttl,
                priority_scheduling,
                mss,
                edge_ca_cert,
                allow_edge_tls,
                zero_knowledge,
                limits,
                ..
            } => {
                let listen_addr =
                    resolve_relay_ws_listen(listen, Err(std::env::VarError::NotPresent)).unwrap();
                assert_eq!(listen_addr, DEFAULT_RELAY_WS_LISTEN);
                let cfg = build_relay_config(
                    listen_addr,
                    allow_loopback,
                    allow_private,
                    dns_cache_ttl,
                    priority_scheduling,
                    mss,
                    edge_ca_cert,
                    allow_edge_tls,
                    zero_knowledge,
                    limits,
                );
                assert!(cfg.zero_knowledge);
                assert_eq!(cfg.dns_cache_ttl_secs, 0);
                assert_eq!(cfg.egress_policy.allowed_ports, Some(vec![443]));
                assert_eq!(cfg.max_connections, DEFAULT_MAX_CONNECTIONS);
                assert_eq!(
                    cfg.max_edge_requests_per_carrier,
                    DEFAULT_MAX_EDGE_REQUESTS_PER_CARRIER
                );
                assert_eq!(cfg.max_edge_response_bytes, DEFAULT_MAX_EDGE_RESPONSE_BYTES);
                assert_eq!(cfg.dns_cache_max_entries, DEFAULT_DNS_CACHE_MAX_ENTRIES);
            }
            _ => panic!("unexpected command"),
        }
    }

    #[test]
    fn client_cli_parses_control_tls_flags_and_validates_cert_key_pair() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("skymux-cli-tls-{}-{unique}", std::process::id()));
        generate_mtls_pki(&dir, &["localhost".to_string(), "127.0.0.1".to_string()]).unwrap();
        let cert_path = dir.join("relay.crt");
        let key_path = dir.join("relay.key");

        let cli = Cli::try_parse_from([
            "skymux",
            "client",
            "--relay",
            "wss://relay.example.com/ws",
            "--lan-share",
            "--control-auth-token",
            "secret-token",
            "--control-tls-cert",
            cert_path.to_str().unwrap(),
            "--control-tls-key",
            key_path.to_str().unwrap(),
        ])
        .unwrap();
        match cli.cmd {
            Cmd::Client {
                socks_listen,
                http_listen,
                accel_listen,
                control_listen,
                proxy_auth,
                proxy_auth_file,
                control_auth_token,
                control_auth_token_file,
                control_tls_cert,
                control_tls_key,
                allow_insecure_control_http,
                lan_share,
                ..
            } => {
                assert!(!allow_insecure_control_http);
                let (cfg, generated) = build_client_listen_config(
                    socks_listen,
                    http_listen,
                    accel_listen,
                    control_listen,
                    proxy_auth,
                    proxy_auth_file,
                    control_auth_token,
                    control_auth_token_file,
                    control_tls_cert,
                    control_tls_key,
                    allow_insecure_control_http,
                    lan_share,
                )
                .unwrap();
                if std::env::var_os("SKYMUX_PROXY_AUTH").is_none()
                    && std::env::var_os("SKYMUX_PROXY_AUTH_FILE").is_none()
                {
                    assert!(generated);
                }
                assert!(cfg.proxy_auth.is_some());
                assert_eq!(cfg.control_listen.as_deref(), Some("0.0.0.0:19840"));
                assert_eq!(cfg.control_auth_token.as_deref(), Some("secret-token"));
                assert!(cfg.control_tls.is_some());
                assert!(!cfg.allow_insecure_control_http);
            }
            _ => panic!("unexpected command"),
        }

        // Passing only --control-tls-cert without --control-tls-key must fail cleanly.
        let err = build_client_listen_config(
            "127.0.0.1:1080".to_string(),
            "127.0.0.1:8080".to_string(),
            None,
            Some("0.0.0.0:19840".to_string()),
            None,
            None,
            Some("secret-token".to_string()),
            None,
            Some(cert_path),
            None,
            false,
            false,
        )
        .unwrap_err();
        assert!(err.to_string().contains("--control-tls-cert"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn relay_and_relay_ws_accept_custom_limit_flags() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cli = Cli::try_parse_from([
            "skymux",
            "relay",
            "--ca-cert",
            "ca.crt",
            "--cert",
            "relay.crt",
            "--key",
            "relay.key",
            "--max-connections",
            "512",
            "--max-edge-requests-per-carrier",
            "32",
            "--max-edge-response-bytes",
            "1048576",
            "--dns-cache-max-entries",
            "2048",
        ])
        .unwrap();
        match cli.cmd {
            Cmd::Relay {
                listen,
                allow_loopback,
                allow_private,
                dns_cache_ttl,
                priority_scheduling,
                mss,
                edge_ca_cert,
                allow_edge_tls,
                zero_knowledge,
                limits,
                ..
            } => {
                let cfg = build_relay_config(
                    listen,
                    allow_loopback,
                    allow_private,
                    dns_cache_ttl,
                    priority_scheduling,
                    mss,
                    edge_ca_cert,
                    allow_edge_tls,
                    zero_knowledge,
                    limits,
                );
                assert_eq!(cfg.max_connections, 512);
                assert_eq!(cfg.max_edge_requests_per_carrier, 32);
                assert_eq!(cfg.max_edge_response_bytes, 1_048_576);
                assert_eq!(cfg.dns_cache_max_entries, 2048);
            }
            _ => panic!("unexpected command"),
        }

        let cli_ws = Cli::try_parse_from([
            "skymux",
            "relay-ws",
            "--auth-token",
            "9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e",
            "--max-connections",
            "128",
            "--max-edge-requests-per-carrier",
            "16",
            "--max-edge-response-bytes",
            "524288",
            "--dns-cache-max-entries",
            "512",
        ])
        .unwrap();
        match cli_ws.cmd {
            Cmd::RelayWs {
                listen,
                allow_loopback,
                allow_private,
                dns_cache_ttl,
                priority_scheduling,
                mss,
                edge_ca_cert,
                allow_edge_tls,
                zero_knowledge,
                limits,
                ..
            } => {
                let listen_addr =
                    resolve_relay_ws_listen(listen, Err(std::env::VarError::NotPresent)).unwrap();
                let cfg = build_relay_config(
                    listen_addr,
                    allow_loopback,
                    allow_private,
                    dns_cache_ttl,
                    priority_scheduling,
                    mss,
                    edge_ca_cert,
                    allow_edge_tls,
                    zero_knowledge,
                    limits,
                );
                assert_eq!(cfg.max_connections, 128);
                assert_eq!(cfg.max_edge_requests_per_carrier, 16);
                assert_eq!(cfg.max_edge_response_bytes, 524_288);
                assert_eq!(cfg.dns_cache_max_entries, 512);
            }
            _ => panic!("unexpected command"),
        }
    }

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

    #[test]
    fn replit_run_port_validation_rejects_invalid_and_allows_explicit_override() {
        // Default when PORT is unset and --port is omitted.
        assert_eq!(
            resolve_replit_run_port(None, Err(std::env::VarError::NotPresent)).unwrap(),
            5000
        );

        // Valid PORT boundaries.
        assert_eq!(
            resolve_replit_run_port(None, Ok("1".to_string())).unwrap(),
            1
        );
        assert_eq!(
            resolve_replit_run_port(None, Ok("65535".to_string())).unwrap(),
            65535
        );
        assert_eq!(
            resolve_replit_run_port(None, Ok(" 8081 ".to_string())).unwrap(),
            8081
        );

        // Invalid PORT values fail with actionable errors mentioning PORT.
        for bad in [
            "", "   ", "0", "000", "-1", "+5000", "abc", "65536", "70000",
        ] {
            let err = resolve_replit_run_port(None, Ok(bad.to_string())).unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains("PORT") && msg.contains("1..=65535"),
                "expected clear PORT error for {bad:?}, got: {msg}"
            );
        }

        // Explicit valid --port overrides invalid or empty PORT.
        for bad in ["", "0", "not-a-port", "70000"] {
            assert_eq!(
                resolve_replit_run_port(Some(6123), Ok(bad.to_string())).unwrap(),
                6123
            );
        }

        // CLI rejects --port 0 and accepts valid --port.
        assert!(Cli::try_parse_from(["skymux", "replit-run", "--port", "0"]).is_err());
        assert!(Cli::try_parse_from(["skymux", "replit-run", "--port", "abc"]).is_err());
        let parsed = Cli::try_parse_from(["skymux", "replit-run", "--port", "6123"]).unwrap();
        match parsed.cmd {
            Cmd::ReplitRun { port, .. } => assert_eq!(port, Some(6123)),
            _ => panic!("unexpected command"),
        }
    }

    #[test]
    fn relay_ws_listen_validates_port_fallback_and_honors_explicit_listen() {
        // Default when both --listen and PORT are unset.
        assert_eq!(
            resolve_relay_ws_listen(None, Err(std::env::VarError::NotPresent)).unwrap(),
            "0.0.0.0:8080"
        );

        // Valid PORT fallback.
        assert_eq!(
            resolve_relay_ws_listen(None, Ok("1".to_string())).unwrap(),
            "0.0.0.0:1"
        );
        assert_eq!(
            resolve_relay_ws_listen(None, Ok("9443".to_string())).unwrap(),
            "0.0.0.0:9443"
        );
        assert_eq!(
            resolve_relay_ws_listen(None, Ok("65535".to_string())).unwrap(),
            "0.0.0.0:65535"
        );

        // Invalid PORT values fail cleanly with clear error when falling back.
        for bad in ["", "   ", "0", "-5", "+8080", "not-a-port", "65536"] {
            let err = resolve_relay_ws_listen(None, Ok(bad.to_string())).unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains("PORT") && msg.contains("1..=65535"),
                "expected clear PORT error for {bad:?}, got: {msg}"
            );
        }

        // Explicit --listen overrides PORT even if PORT is invalid or listen matches default.
        assert_eq!(
            resolve_relay_ws_listen(Some("127.0.0.1:9000".to_string()), Ok("0".to_string()))
                .unwrap(),
            "127.0.0.1:9000"
        );
        assert_eq!(
            resolve_relay_ws_listen(Some("0.0.0.0:8080".to_string()), Ok("bad".to_string()))
                .unwrap(),
            "0.0.0.0:8080"
        );
    }

    #[test]
    fn lan_share_and_non_loopback_proxies_auto_generate_or_load_proxy_auth() {
        // Loopback-only without --proxy-auth does not require proxy auth.
        let (cfg, generated) = build_client_listen_config(
            "127.0.0.1:1080".to_string(),
            "127.0.0.1:8080".to_string(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            false,
        )
        .unwrap();
        assert!(!generated);
        assert!(!cfg.lan_share);
        assert!(cfg.proxy_auth.is_none());

        // --lan-share without --proxy-auth auto-generates a high-entropy per-session credential.
        let (cfg, generated) = build_client_listen_config(
            "127.0.0.1:1080".to_string(),
            "127.0.0.1:8080".to_string(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            true,
        )
        .unwrap();
        assert!(generated);
        assert!(cfg.lan_share);
        let auth = cfg.proxy_auth.expect("expected generated ProxyAuth");
        assert_eq!(auth.username, "skymux");
        assert!(auth.password.len() >= 32);

        // Non-loopback SOCKS5 without --lan-share also auto-generates credentials.
        let (cfg2, generated2) = build_client_listen_config(
            "0.0.0.0:1080".to_string(),
            "127.0.0.1:8080".to_string(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            false,
        )
        .unwrap();
        assert!(generated2);
        assert!(cfg2.proxy_auth.is_some());

        // Explicit --proxy-auth-file loads credentials cleanly without argv exposure.
        let dir = std::env::temp_dir().join(format!("skymux-cli-auth-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let auth_file = dir.join("proxy.auth");
        fs::write(&auth_file, "pilot:super-secret-cabin-pass\n").unwrap();

        let (cfg3, generated3) = build_client_listen_config(
            "0.0.0.0:1080".to_string(),
            "0.0.0.0:8080".to_string(),
            None,
            None,
            None,
            Some(auth_file.clone()),
            None,
            None,
            None,
            None,
            false,
            true,
        )
        .unwrap();
        assert!(!generated3);
        let auth3 = cfg3.proxy_auth.unwrap();
        assert_eq!(auth3.username, "pilot");
        assert_eq!(auth3.password, "super-secret-cabin-pass");

        // Specifying both inline and file secrets must fail cleanly.
        let err = resolve_secret_value(Some("inline".to_string()), Some(auth_file), "auth-token")
            .unwrap_err();
        assert!(err.to_string().contains("cannot specify both"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_and_pairing_files_enforce_0600_permissions() {
        let dir = std::env::temp_dir().join(format!("skymux-cli-perms-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let snap_path = dir.join("nested/proxy-snapshot.json");
        let pair_path = dir.join("nested/pair.json");

        let snap = MacosProxySnapshot {
            service: "Wi-Fi".to_string(),
            socks: ProxyEndpointState {
                enabled: false,
                server: String::new(),
                port: 0,
            },
            web: ProxyEndpointState {
                enabled: false,
                server: String::new(),
                port: 0,
            },
            secure_web: ProxyEndpointState {
                enabled: false,
                server: String::new(),
                port: 0,
            },
            bypass_domains: vec!["*.local".to_string()],
        };
        write_macos_proxy_snapshot(&snap_path, &snap).unwrap();

        let bundle = serde_json::json!({
            "schema": "skymux-pair-v1",
            "relay": "wss://relay.example.com/mux",
            "auth_token": "secret-token-value",
        });
        write_pairing_bundle(&pair_path, &bundle).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let snap_mode = fs::metadata(&snap_path).unwrap().permissions().mode() & 0o777;
            let pair_mode = fs::metadata(&pair_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(snap_mode, 0o600, "snapshot must be 0600, got {snap_mode:o}");
            assert_eq!(
                pair_mode, 0o600,
                "pairing file must be 0600, got {pair_mode:o}"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn write_private_file_skips_preexisting_temp_symlink_without_truncating_target() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = std::env::temp_dir().join(format!("skymux-cli-symlink-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let victim = dir.join("victim.txt");
        fs::write(&victim, b"ORIGINAL-VICTIM-CONTENT").unwrap();

        let dest = dir.join("pair.json");
        let colliding_tmp = dir.join(".pair.json.tmp.colliding");
        symlink(&victim, &colliding_tmp).unwrap();

        let mut suffixes = ["colliding", "fresh9999"].into_iter();
        write_private_file_with_suffix_gen(&dest, b"{\"ok\":true}", || {
            Ok(suffixes.next().unwrap().to_string())
        })
        .unwrap();

        assert_eq!(
            fs::read(&victim).unwrap(),
            b"ORIGINAL-VICTIM-CONTENT",
            "preexisting temp symlink target must never be truncated or modified"
        );
        assert_eq!(fs::read(&dest).unwrap(), b"{\"ok\":true}");
        assert_eq!(
            fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // If every candidate collides with a symlink, write must fail without touching victim.
        let err = write_private_file_with_suffix_gen(&dest, b"{\"overwrite\":true}", || {
            Ok("colliding".to_string())
        })
        .unwrap_err();
        assert!(err.to_string().contains("exclusive temporary file"));
        assert_eq!(fs::read(&victim).unwrap(), b"ORIGINAL-VICTIM-CONTENT");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn networksetup_validators_reject_flag_and_control_char_injection() {
        // Legitimate macOS network service names and hosts.
        for ok_svc in [
            "Wi-Fi",
            "USB 10/100/1000 LAN",
            "Thunderbolt Bridge",
            "iPhone USB (2)",
        ] {
            assert!(
                validate_networksetup_service(ok_svc).is_ok(),
                "expected valid service {ok_svc:?}"
            );
        }
        for ok_host in [
            "127.0.0.1",
            "localhost",
            "*.local",
            "169.254/16",
            "relay.example.com",
            "[::1]",
        ] {
            assert!(
                validate_networksetup_host_or_bypass(ok_host, "relay_host").is_ok(),
                "expected valid host {ok_host:?}"
            );
        }

        // Flag injection and control characters must be rejected.
        for bad_svc in [
            "",
            "-setwebproxy",
            "--help",
            "Wi-Fi\n-setwebproxy",
            "Wi-Fi\0evil",
            " Wi-Fi",
            "Wi-Fi;rm -rf /",
        ] {
            assert!(
                validate_networksetup_service(bad_svc).is_err(),
                "expected invalid service {bad_svc:?} to be rejected"
            );
        }
        for bad_host in [
            "",
            "-setproxybypassdomains",
            "evil.com\nfoo",
            "evil.com bar",
            "evil.com;id",
            "evil.com\0",
        ] {
            assert!(
                validate_networksetup_host_or_bypass(bad_host, "relay_host").is_err(),
                "expected invalid host {bad_host:?} to be rejected"
            );
        }
    }
}
