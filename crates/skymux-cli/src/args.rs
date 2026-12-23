use crate::config::resolve_secret_value;
use clap::{Parser, Subcommand};
use skymux_relay::{
    DEFAULT_DNS_CACHE_MAX_ENTRIES, DEFAULT_MAX_CONNECTIONS, DEFAULT_MAX_EDGE_REQUESTS_PER_CARRIER,
    DEFAULT_MAX_EDGE_RESPONSE_BYTES, MAX_ALLOWED_CONNECTIONS, MAX_ALLOWED_DNS_CACHE_ENTRIES,
    MAX_ALLOWED_EDGE_REQUESTS_PER_CARRIER, MAX_ALLOWED_EDGE_RESPONSE_BYTES,
};
use std::path::{Path, PathBuf};

macro_rules! everyday_commands {
    () => {
        "Use SkyMux
  connect         Turn SkyMux on. Start here
  doctor          Find out why it isn't working
  record          Measure this Wi-Fi: delay, lost packets, speed and open ports
  macos-proxy     Use SkyMux for the whole Mac, and undo it
  forget          Remove the saved relay from this computer

Run your own relay
  relay           Start a relay that phones and laptops can use
  pair            Get a 6-digit code to connect a device
"
    };
}

const EVERYDAY_HELP: &str = concat!(
    everyday_commands!(),
    "
Run `skymux help` for every command, and `skymux connect --help` for every option."
);

const FULL_HELP: &str = concat!(
    everyday_commands!(),
    "
Advanced
  keygen          Create certificates, for a relay that uses them instead of a token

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

#[derive(clap::Args)]
#[command(next_help_heading = "Limits")]
pub(crate) struct RelayLimitsArgs {
    /// Maximum concurrent client carrier connections accepted by the relay
    #[arg(
        long,
        env = "SKYMUX_MAX_CONNECTIONS",
        default_value_t = DEFAULT_MAX_CONNECTIONS,
        value_parser = parse_max_connections,
        hide_short_help = true,
    )]
    pub(crate) max_connections: usize,

    /// Maximum concurrent 1-RTT Edge HTTP requests per carrier
    #[arg(
        long,
        env = "SKYMUX_MAX_EDGE_REQUESTS_PER_CARRIER",
        default_value_t = DEFAULT_MAX_EDGE_REQUESTS_PER_CARRIER,
        value_parser = parse_max_edge_requests_per_carrier,
        hide_short_help = true,
    )]
    pub(crate) max_edge_requests_per_carrier: usize,

    /// Maximum 1-RTT Edge HTTP response size in bytes (capped at protocol frame limit)
    #[arg(
        long,
        env = "SKYMUX_MAX_EDGE_RESPONSE_BYTES",
        default_value_t = DEFAULT_MAX_EDGE_RESPONSE_BYTES,
        value_parser = parse_max_edge_response_bytes,
        hide_short_help = true,
    )]
    pub(crate) max_edge_response_bytes: usize,

    /// Maximum entries retained in the relay DNS cache (when DNS caching is enabled)
    #[arg(
        long,
        env = "SKYMUX_DNS_CACHE_MAX_ENTRIES",
        default_value_t = DEFAULT_DNS_CACHE_MAX_ENTRIES,
        value_parser = parse_dns_cache_max_entries,
        hide_short_help = true,
    )]
    pub(crate) dns_cache_max_entries: usize,
}

/// The relay's shared secret.
#[derive(clap::Args)]
pub(crate) struct TokenArgs {
    /// The relay's token, or a pass code (the variable or the file keep it out of your shell history)
    #[arg(long, env = "SKYMUX_AUTH_TOKEN", hide_env_values = true)]
    pub(crate) auth_token: Option<String>,
    /// Read the token from a file
    #[arg(long, env = "SKYMUX_AUTH_TOKEN_FILE")]
    pub(crate) auth_token_file: Option<PathBuf>,
}

impl TokenArgs {
    pub(crate) fn resolve(&self) -> anyhow::Result<Option<String>> {
        resolve_secret_value(
            self.auth_token.clone(),
            self.auth_token_file.clone(),
            "auth-token",
        )
    }
}

/// Certificates from `skymux keygen`, for relays that use them instead of a token.
#[derive(clap::Args)]
#[command(next_help_heading = "Certificates instead of a token")]
pub(crate) struct CertArgs {
    /// Certificate authority file, ca.crt
    #[arg(long, requires_all = ["cert", "key"], hide_short_help = true)]
    ca_cert: Option<PathBuf>,
    /// This side's certificate: relay.crt on the relay, client.crt on a device
    #[arg(long, requires_all = ["ca_cert", "key"], hide_short_help = true)]
    cert: Option<PathBuf>,
    /// This side's key: relay.key on the relay, client.key on a device
    #[arg(long, requires_all = ["ca_cert", "cert"], hide_short_help = true)]
    key: Option<PathBuf>,
}

pub(crate) struct Certs<'a> {
    pub(crate) ca_cert: &'a Path,
    pub(crate) cert: &'a Path,
    pub(crate) key: &'a Path,
}

impl CertArgs {
    pub(crate) fn get(&self) -> Option<Certs<'_>> {
        Some(Certs {
            ca_cert: self.ca_cert.as_deref()?,
            cert: self.cert.as_deref()?,
            key: self.key.as_deref()?,
        })
    }
}

/// Options of `skymux connect`.
#[derive(clap::Args)]
pub(crate) struct ConnectArgs {
    /// A 6-digit code, a skymux://pair link in quotes, or a relay address
    #[arg(value_name = "CODE|LINK|RELAY")]
    pub(crate) target: Option<String>,
    /// Relay address, such as https://relay.example.com (host:port with certificates)
    #[arg(long)]
    pub(crate) relay: Option<String>,
    #[command(flatten)]
    pub(crate) token: TokenArgs,
    /// Remember --relay and its token for next time (codes and links are always remembered)
    #[arg(long, conflicts_with = "ca_cert")]
    pub(crate) save: bool,
    /// Go without a relay, even if one is saved
    #[arg(long, conflicts_with_all = ["target", "relay", "save", "ca_cert"])]
    pub(crate) direct: bool,
    /// Send this whole Mac's traffic through SkyMux, and put its proxy settings back at the end
    #[arg(long, conflicts_with_all = ["lan_share", "proxy_auth", "proxy_auth_file", "control_tls_cert"])]
    pub(crate) whole_mac: bool,
    /// Address for the SOCKS5 proxy
    #[arg(long, default_value = "127.0.0.1:1080")]
    pub(crate) socks_listen: String,
    /// Address for the HTTP proxy
    #[arg(long, default_value = "127.0.0.1:8080")]
    pub(crate) http_listen: String,
    /// Address for the dashboard and automatic proxy setup
    #[arg(long, default_value = "127.0.0.1:19840")]
    pub(crate) control_listen: String,
    /// How many connections to keep open to the relay
    #[arg(long, default_value_t = 8, value_parser = parse_carriers, hide_short_help = true)]
    pub(crate) carriers: usize,
    /// Address for the edge proxy, which lets the relay read plain requests (off by default)
    #[arg(long, hide_short_help = true)]
    pub(crate) accel_listen: Option<String>,
    #[command(flatten)]
    pub(crate) sharing: SharingArgs,
    #[command(flatten)]
    pub(crate) certs: CertArgs,
    /// Name in the relay's certificate
    #[arg(long, default_value = "localhost", hide_short_help = true)]
    pub(crate) server_name: String,
}

/// Options for letting other devices use this computer's SkyMux.
#[derive(clap::Args)]
#[command(next_help_heading = "Sharing with other devices")]
pub(crate) struct SharingArgs {
    /// Listen on every network address, with a proxy password
    #[arg(long, hide_short_help = true)]
    pub(crate) lan_share: bool,
    /// Proxy login as username:password (created for you when sharing)
    #[arg(
        long,
        env = "SKYMUX_PROXY_AUTH",
        hide_env_values = true,
        hide_short_help = true
    )]
    pub(crate) proxy_auth: Option<String>,
    /// Read the proxy login from a file
    #[arg(long, env = "SKYMUX_PROXY_AUTH_FILE", hide_short_help = true)]
    pub(crate) proxy_auth_file: Option<PathBuf>,
    /// Token for the dashboard, required when it is shared
    #[arg(
        long,
        env = "SKYMUX_CONTROL_TOKEN",
        hide_env_values = true,
        hide_short_help = true
    )]
    pub(crate) control_auth_token: Option<String>,
    /// Read the dashboard token from a file
    #[arg(long, env = "SKYMUX_CONTROL_TOKEN_FILE", hide_short_help = true)]
    pub(crate) control_auth_token_file: Option<PathBuf>,
    /// Certificate for serving the dashboard over HTTPS
    #[arg(
        long,
        env = "SKYMUX_CONTROL_TLS_CERT",
        requires = "control_tls_key",
        hide_short_help = true
    )]
    pub(crate) control_tls_cert: Option<PathBuf>,
    /// Key for serving the dashboard over HTTPS
    #[arg(
        long,
        env = "SKYMUX_CONTROL_TLS_KEY",
        requires = "control_tls_cert",
        hide_short_help = true
    )]
    pub(crate) control_tls_key: Option<PathBuf>,
    /// Share the dashboard without HTTPS, for example behind an HTTPS proxy
    #[arg(long, hide_short_help = true)]
    pub(crate) allow_insecure_control_http: bool,
}

/// Options of `skymux relay`.
#[derive(clap::Args)]
pub(crate) struct RelayArgs {
    /// Address to listen on (default: port $PORT or 8080 with a token, 8444 with certificates)
    #[arg(long, env = "SKYMUX_LISTEN")]
    pub(crate) listen: Option<String>,
    #[command(flatten)]
    pub(crate) token: TokenArgs,
    #[command(flatten)]
    pub(crate) certs: CertArgs,
    /// Let the relay read edge requests, log hosts, and reach ports other than 443
    #[arg(
        long,
        env = "SKYMUX_ALLOW_EDGE_TLS",
        help_heading = "Access",
        hide_short_help = true
    )]
    pub(crate) allow_edge_tls: bool,
    /// Load Express pages for devices that ask. The relay can read those pages, and only those
    #[arg(
        long,
        env = "SKYMUX_EXPRESS_PAGES",
        help_heading = "Access",
        value_parser = clap::builder::FalseyValueParser::new()
    )]
    pub(crate) express_pages: bool,
    /// Chromium that runs the scripts of Express pages which are blank without them (Linux only)
    #[arg(
        long,
        env = "SKYMUX_EXPRESS_BROWSER",
        help_heading = "Access",
        value_name = "PROGRAM",
        requires = "express_pages"
    )]
    pub(crate) express_browser: Option<PathBuf>,
    /// Extra certificate authority for edge requests (needs --allow-edge-tls)
    #[arg(long, help_heading = "Access", hide_short_help = true)]
    pub(crate) edge_ca_cert: Option<PathBuf>,
    /// Let devices reach the relay's private network
    #[arg(long, help_heading = "Access", hide_short_help = true)]
    pub(crate) allow_private: bool,
    /// Let devices reach the relay's own localhost (testing only)
    #[arg(long, help_heading = "Access", hide_short_help = true)]
    pub(crate) allow_loopback: bool,
    /// Seconds to remember DNS answers (needs --allow-edge-tls)
    #[arg(
        long,
        default_value_t = 60,
        help_heading = "Limits",
        hide_short_help = true
    )]
    pub(crate) dns_cache_ttl: u64,
    /// Largest TCP segment to send, in bytes
    #[arg(
        long,
        default_value_t = 1280,
        help_heading = "Limits",
        hide_short_help = true
    )]
    pub(crate) mss: u32,
    #[command(flatten)]
    pub(crate) limits: RelayLimitsArgs,
}

/// Options of `skymux pair`.
#[derive(clap::Args)]
pub(crate) struct PairArgs {
    /// Relay address, such as https://relay.example.com (default: the relay on this computer)
    #[arg(long)]
    pub(crate) relay: Option<String>,
    #[command(flatten)]
    pub(crate) token: TokenArgs,
    /// Address that devices use, when it isn't the one in --relay
    #[arg(long, conflicts_with = "bundle")]
    pub(crate) address: Option<String>,
    /// Print a JSON setup file instead of a code. It holds the token or certificates
    #[arg(long, requires = "relay")]
    pub(crate) bundle: bool,
    /// Write the setup file here, readable only by you
    #[arg(long, requires = "bundle")]
    pub(crate) out: Option<PathBuf>,
    /// Folder with the certificates from `skymux keygen`
    #[arg(
        long,
        default_value = "./pki",
        requires = "bundle",
        hide_short_help = true
    )]
    pub(crate) pki_dir: PathBuf,
    /// Name in the relay's certificate
    #[arg(
        long,
        default_value = "localhost",
        requires = "bundle",
        hide_short_help = true
    )]
    pub(crate) server_name: String,
    /// How many connections the device should keep open
    #[arg(long, default_value_t = 8, value_parser = parse_carriers, requires = "bundle", hide_short_help = true)]
    pub(crate) carriers: usize,
}

/// Options of `skymux doctor`.
#[derive(clap::Args)]
pub(crate) struct DoctorArgs {
    /// Relay to check instead of the saved one
    #[arg(long)]
    pub(crate) relay: Option<String>,
    #[command(flatten)]
    pub(crate) token: TokenArgs,
    /// Print the results as JSON
    #[arg(long)]
    pub(crate) json: bool,
    #[command(flatten)]
    pub(crate) certs: CertArgs,
    /// Name in the relay's certificate
    #[arg(long, default_value = "localhost", hide_short_help = true)]
    pub(crate) server_name: String,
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

    /// Measure this Wi-Fi: delay, lost packets, speed and open ports
    ///
    /// Takes about a minute and up to 35 MB. Works without a relay, and keeps the result only on this
    /// computer. It contacts test servers run by Cloudflare, Google and GitHub.
    Record {
        /// Something to remember it by, such as the airline and flight
        #[arg(long)]
        note: Option<String>,
        /// Show the records you have instead of making one
        #[arg(long, conflicts_with = "note")]
        list: bool,
        /// Print every measurement as JSON
        #[arg(long)]
        json: bool,
    },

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

    /// Start a relay for your devices
    ///
    /// With a token, serves WebSockets over plain HTTP; put an HTTPS proxy or host in front.
    /// With certificates, serves TLS itself. Either way it can't read your traffic unless you
    /// add --allow-edge-tls.
    Relay(RelayArgs),

    /// Get a 6-digit code to connect a device
    Pair(PairArgs),

    /// Find out why SkyMux isn't working
    ///
    /// Checks the Wi-Fi, the relay, how it lets you in, and this computer's ports and proxy.
    Doctor(DoctorArgs),

    /// Turn macOS proxy settings on, and always restore what was there before
    MacosProxy {
        #[command(subcommand)]
        action: MacosProxyAction,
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
    use crate::test_env::{EnvGuard, ENV_LOCK};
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
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for line in [
            // checkout_success.html
            "skymux connect --relay wss://relay.example.com/mux --auth-token CODE",
            // The Mac app
            "skymux connect --direct --socks-listen 127.0.0.1:1080 --http-listen 127.0.0.1:8080 --control-listen 127.0.0.1:19840",
            "skymux connect --relay wss://r.example/mux --carriers 8 --control-listen 127.0.0.1:19840",
            "skymux connect --whole-mac",
            "skymux macos-proxy on",
            // docs/self-hosting.md
            "skymux relay --listen 127.0.0.1:5000 --auth-token-file relay-token",
            "skymux relay --listen 0.0.0.0:443 --ca-cert ca.crt --cert relay.crt --key relay.key",
            "skymux pair --relay https://relay.example.com --auth-token-file relay-token",
            "skymux pair --relay http://127.0.0.1:8000 --address 203.0.113.7",
            "skymux pair --bundle --relay r.example:443 --server-name r.example --pki-dir pki --out pair.json",
            "skymux doctor --relay r.example:443 --server-name r.example --ca-cert a --cert b --key c",
        ] {
            let parsed = Cli::try_parse_from(line.split(' '));
            assert!(parsed.is_ok(), "{line}: {}", parsed.err().unwrap());
        }
    }

    #[test]
    fn half_a_set_of_certificates_is_refused() {
        for cmd in ["connect", "relay", "doctor"] {
            let line = ["skymux", cmd, "--ca-cert", "ca.crt", "--cert", "x.crt"];
            assert!(Cli::try_parse_from(line).is_err(), "{cmd}");
        }
    }

    #[test]
    fn relay_limits_reject_zero_and_out_of_range() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for (flag, max) in [
            ("--max-connections", MAX_ALLOWED_CONNECTIONS),
            (
                "--max-edge-requests-per-carrier",
                MAX_ALLOWED_EDGE_REQUESTS_PER_CARRIER,
            ),
            ("--max-edge-response-bytes", MAX_ALLOWED_EDGE_RESPONSE_BYTES),
            ("--dns-cache-max-entries", MAX_ALLOWED_DNS_CACHE_ENTRIES),
        ] {
            for bad in ["0", "-1", "abc", &(max + 1).to_string()] {
                let res = Cli::try_parse_from(["skymux", "relay", flag, bad]);
                assert!(res.is_err(), "relay should reject {flag}={bad}");
            }
            let res = Cli::try_parse_from(["skymux", "relay", flag, &max.to_string()]);
            assert!(res.is_ok(), "relay should accept {flag}={max}");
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
        let limits = |line: &[&str]| match Cli::try_parse_from(line).unwrap().cmd {
            Cmd::Relay(args) => args.limits,
            _ => panic!("unexpected command"),
        };

        let from_env = limits(&["skymux", "relay"]);
        assert_eq!(from_env.max_connections, 400);
        assert_eq!(from_env.max_edge_requests_per_carrier, 24);
        assert_eq!(from_env.max_edge_response_bytes, 262_144);
        assert_eq!(from_env.dns_cache_max_entries, 256);
        let flag = limits(&["skymux", "relay", "--max-connections", "500"]);
        assert_eq!(flag.max_connections, 500);

        std::env::set_var("SKYMUX_MAX_CONNECTIONS", "0");
        assert!(Cli::try_parse_from(["skymux", "relay"]).is_err());
    }
}
