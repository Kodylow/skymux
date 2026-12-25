use crate::secret::resolve_secret_value;
use clap::{Parser, Subcommand};
use skymux_relay::{
    DEFAULT_ANSWERS_MODEL, DEFAULT_ANSWERS_PER_DAY, DEFAULT_DNS_CACHE_MAX_ENTRIES,
    DEFAULT_MAX_CONNECTIONS, DEFAULT_MAX_EDGE_REQUESTS_PER_CARRIER,
    DEFAULT_MAX_EDGE_RESPONSE_BYTES, MAX_ALLOWED_CONNECTIONS, MAX_ALLOWED_DNS_CACHE_ENTRIES,
    MAX_ALLOWED_EDGE_REQUESTS_PER_CARRIER, MAX_ALLOWED_EDGE_RESPONSE_BYTES,
};
use std::path::{Path, PathBuf};

mod ports;
mod run;

pub(crate) use ports::PortArgs;
pub(crate) use run::RunArgs;

macro_rules! everyday_commands {
    () => {
        "Use SkyMux
  connect         Turn SkyMux on. Start here
  run             Run a developer tool, such as npm, pip or ssh, faster
  fix             Find out why the internet is slow, and fix what can be fixed
  doctor          Find out why SkyMux isn't working
  record          Measure this Wi-Fi: delay, lost packets, speed and open ports
  macos-proxy     Use SkyMux for the whole Mac, and undo it
  share           Help make SkyMux faster for everyone, or stop helping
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
  sealed-express  Load Express pages where even the server's owner can't read them (test version)
  sealed-bridge   Connect that locked part of a server to the internet (test version)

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
    /// Other ports the relay can be reached on, separated by commas. A relay with a token names
    /// them itself
    #[arg(
        long,
        value_name = "PORTS",
        value_delimiter = ',',
        requires = "relay",
        hide_short_help = true
    )]
    pub(crate) relay_ports: Vec<u16>,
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
    /// Look websites up at Cloudflare (1.1.1.1), for networks that are slow at it. Cloudflare learns
    /// which sites you open, and filters in your router are skipped. Boost doesn't need it, because the server looks them up
    #[arg(long, conflicts_with_all = ["relay", "ca_cert", "also_use"])]
    pub(crate) fast_names: bool,
    /// Also use this second network, such as a phone on a cable, by its interface name (en7, usb0)
    #[arg(long, value_name = "INTERFACE", conflicts_with = "direct")]
    pub(crate) also_use: Option<String>,
    /// Most data to use on the second network, in megabytes, until SkyMux is started again
    #[arg(long, value_name = "MB", default_value_t = 500, requires = "also_use")]
    pub(crate) also_use_limit: u64,
    /// Open this site without the relay, for one that turns visitors through a relay away. It then
    /// sees this device's own address. Repeat it for more sites
    #[arg(long, value_name = "SITE", conflicts_with = "direct", value_parser = skymux_client::site_of)]
    pub(crate) without_relay: Vec<String>,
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
    /// Load Express pages only through a sealed service that proves to run a program listed in this
    /// file (test version)
    #[arg(long, value_name = "TRUST.json", hide_short_help = true)]
    pub(crate) sealed_express: Option<PathBuf>,
    /// Extra certificate authority for package registries (testing only)
    #[arg(long, hide = true)]
    pub(crate) packages_ca_cert: Option<PathBuf>,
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
    pub(crate) ports: PortArgs,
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
    /// The `chrome-headless-shell` that runs the scripts of Express pages which are blank without
    /// them (Linux only)
    #[arg(
        long,
        env = "SKYMUX_EXPRESS_BROWSER",
        help_heading = "Access",
        value_name = "PROGRAM",
        requires = "express_pages"
    )]
    pub(crate) express_browser: Option<PathBuf>,
    /// The `ffmpeg` that shrinks videos of Express pages while they are watched (Linux only, test
    /// version). Each viewer keeps most of a core busy
    #[arg(
        long,
        env = "SKYMUX_EXPRESS_VIDEO_ENCODER",
        help_heading = "Access",
        value_name = "PROGRAM",
        requires = "express_pages"
    )]
    pub(crate) express_video_encoder: Option<PathBuf>,
    /// Pages that anyone may read on this relay's website in a day (UTC), at /read, without
    /// SkyMux or a pass. One address gets at most a quarter. Needs --express-pages; 0 is off
    #[arg(
        long,
        env = "SKYMUX_VISITOR_PAGES_PER_DAY",
        help_heading = "Access",
        value_name = "COUNT",
        default_value_t = 0
    )]
    pub(crate) visitor_pages_per_day: u32,
    /// UDP address to carry calls on, such as 0.0.0.0:8446. Open that port in the firewall too
    #[arg(
        long,
        env = "SKYMUX_CALLS_LISTEN",
        help_heading = "Access",
        value_name = "ADDRESS"
    )]
    pub(crate) calls_listen: Option<String>,
    /// This server's public IP address or domain name, so that calls can't reach its other services
    #[arg(
        long,
        env = "SKYMUX_ADDRESS",
        help_heading = "Access",
        value_name = "ADDRESS"
    )]
    pub(crate) public_address: Option<String>,
    /// Read the key for relays in several places from a file. All of them have the same key and the
    /// same token. Create it as you create a token, and never give it to a device
    #[arg(
        long,
        env = "SKYMUX_SISTER_KEY_FILE",
        help_heading = "Access",
        conflicts_with = "ca_cert"
    )]
    pub(crate) sister_key_file: Option<PathBuf>,
    /// Relays elsewhere that have the same key, separated by commas. Devices use the nearest one,
    /// and websites far from this relay are reached through the one close to them
    #[arg(
        long,
        env = "SKYMUX_SISTERS",
        help_heading = "Access",
        value_name = "ADDRESSES",
        value_delimiter = ',',
        requires = "sister_key_file"
    )]
    pub(crate) sisters: Vec<String>,
    /// Answer questions with an AI model that searches the web. Reads the key for Anthropic's API
    /// from a file. Whoever owns the key pays for every question, so set a spend limit there too
    #[arg(
        long,
        env = "SKYMUX_ANSWERS_KEY_FILE",
        help_heading = "Access",
        value_name = "FILE",
        hide_short_help = true
    )]
    pub(crate) answers_key_file: Option<PathBuf>,
    /// The key itself, for hosts that hand out secrets as variables
    #[arg(long, env = "SKYMUX_ANSWERS_KEY", hide = true, hide_env_values = true)]
    pub(crate) answers_key: Option<String>,
    /// The model that answers. A smaller one costs less and makes more mistakes
    #[arg(
        long,
        env = "SKYMUX_ANSWERS_MODEL",
        help_heading = "Access",
        value_name = "MODEL",
        default_value = DEFAULT_ANSWERS_MODEL,
        hide_short_help = true
    )]
    pub(crate) answers_model: String,
    /// Most questions to answer in a day (UTC), for everyone together. One person with a pass gets
    /// at most a quarter
    #[arg(
        long,
        env = "SKYMUX_ANSWERS_PER_DAY",
        help_heading = "Access",
        value_name = "COUNT",
        default_value_t = DEFAULT_ANSWERS_PER_DAY,
        hide_short_help = true
    )]
    pub(crate) answers_per_day: u32,
    /// Send questions here instead of to Anthropic (testing only)
    #[arg(long, hide = true)]
    pub(crate) answers_url: Option<String>,
    /// Address of a sealed Express service, which loads pages that this relay can't read (test
    /// version)
    #[arg(
        long,
        help_heading = "Access",
        value_name = "HOST:PORT",
        hide_short_help = true
    )]
    pub(crate) sealed_express: Option<String>,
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
    #[command(flatten)]
    pub(crate) limits: RelayLimitsArgs,
}

/// Options of `skymux sealed-express`.
#[derive(clap::Args)]
pub(crate) struct SealedExpressArgs {
    /// The `chrome-headless-shell` that runs the scripts of pages which are blank without them
    #[arg(long, value_name = "PROGRAM")]
    pub(crate) express_browser: Option<PathBuf>,
    /// Extra certificate authority for websites (testing only)
    #[arg(long)]
    pub(crate) edge_ca_cert: Option<PathBuf>,
}

/// Options of `skymux sealed-bridge`.
#[derive(clap::Args)]
pub(crate) struct SealedBridgeArgs {
    /// The enclave's number (CID), as `nitro-cli describe-enclaves` shows it
    #[arg(long, value_name = "NUMBER")]
    pub(crate) enclave: u32,
    /// Address for the relay to connect to. Whoever reaches it can load pages
    #[arg(long, default_value = "127.0.0.1:8445")]
    pub(crate) listen: String,
    /// Let pages load from this server's own network (testing only)
    #[arg(long)]
    pub(crate) allow_private: bool,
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

/// Options of `skymux fix`.
#[derive(clap::Args)]
pub(crate) struct FixArgs {
    /// A website that is slow, such as example.com
    pub(crate) website: Option<String>,
    /// Try Boost with this relay instead of the saved one
    #[arg(long)]
    pub(crate) relay: Option<String>,
    #[command(flatten)]
    pub(crate) token: TokenArgs,
    /// Only look for the cause, and try nothing
    #[arg(long)]
    pub(crate) check_only: bool,
    /// What the Wi-Fi radio says, from the Mac app: the command can't ask it there
    #[arg(long, hide = true, allow_negative_numbers = true)]
    pub(crate) signal_dbm: Option<i32>,
    /// The frequency of the Wi-Fi channel, from the Mac app as well
    #[arg(long, hide = true)]
    pub(crate) frequency_mhz: Option<u32>,
    /// Print the results as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

fn parse_carriers(raw: &str) -> std::result::Result<usize, String> {
    parse_bounded_usize(raw, "--carriers", 64)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, clap::ValueEnum)]
pub(crate) enum Choice {
    On,
    Off,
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

    /// Find out why the internet is slow, and fix what can be fixed
    ///
    /// Names the part to blame: the Wi-Fi, the router, the provider, looking up websites, another
    /// device, an app here, one website or SkyMux itself. Takes about half a minute and up to 60 MB. It
    /// contacts test servers run by Cloudflare and Google, and opens connections to well-known
    /// websites. The result stays on this computer.
    Fix(FixArgs),

    /// Run a developer tool through SkyMux
    ///
    /// Works for any program that follows the usual proxy settings, such as git, npm, pip, cargo and
    /// AI coding tools, and for the programs they start. `npm install` downloads a fraction of the data:
    /// the relay reads the long lists of versions, and hears which packages you install. `pip install`
    /// stops waiting for one thing at a time. The packages themselves still come from npm and PyPI,
    /// encrypted up to this computer. In `ssh`, letters show as you type them, before their echo.
    Run(RunArgs),

    /// Remove the saved relay and its token from this computer
    Forget,

    /// Help make SkyMux faster for everyone
    ///
    /// While you browse, SkyMux then takes turns between two ways of sending, and tells the relay
    /// which one opened pages sooner. It shares how fast your network is and how far the relay is,
    /// in broad steps, and what `skymux fix` found slow and whether a fix helped, but no sites, pages
    /// or places. Off until you turn it on. With no argument,
    /// says what you chose.
    Share {
        /// Whether to share from now on
        #[arg(value_enum)]
        choice: Option<Choice>,
    },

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

    /// Load Express pages inside an AWS Nitro Enclave, where not even its owner can read them
    ///
    /// Test version: it has not run on real hardware yet. deploy/enclave builds an image that
    /// starts this, and `skymux sealed-bridge` connects it.
    SealedExpress(SealedExpressArgs),

    /// Connect an enclave that runs `skymux sealed-express` to its relay and to the internet
    ///
    /// Runs on the server around the enclave, and cannot read what it carries. Point a relay at it
    /// with `skymux relay --sealed-express HOST:PORT`.
    SealedBridge(SealedBridgeArgs),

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
#[path = "args_tests.rs"]
mod tests;
