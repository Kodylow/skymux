//! `skymux connect`: the one command that turns SkyMux on.

use crate::args::ConnectArgs;
use crate::config::build_client_listen_config;
use crate::listen_error;
use crate::pairing::{claim_code, is_pair_code, parse_pair_link, DEFAULT_RELAY};
use crate::relay_http::{check_token, validate_token, HttpError, RelayUrl, TokenVerdict};
use crate::saved::{self, SavedRelay};
use crate::whole_mac::WholeMac;
use anyhow::{anyhow, Context, Result};
use skymux_client::direct::DirectAccelerator;
use skymux_client::doctor::PUBLIC_NAME_SERVER;
use skymux_client::{ClientListenConfig, Engine, Trouble};
use skymux_core::{CarrierPool, ConnectFailureReason, ExtraNetwork, PoolConfig};
use skymux_net::{build_client_tls_config, raise_open_file_limit, DeviceNetwork};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

const POLL: Duration = Duration::from_millis(100);
const WATCH: Duration = Duration::from_secs(1);

enum Plan {
    Direct,
    Relay {
        url: RelayUrl,
        token: String,
        /// The relay hasn't accepted this token on this computer before.
        is_new: bool,
    },
    /// A relay that uses certificates instead of a token.
    CertRelay {
        address: String,
        tls: Arc<rustls::ClientConfig>,
    },
}

pub(crate) async fn run_connect(args: ConnectArgs) -> Result<()> {
    if args.whole_mac && !cfg!(target_os = "macos") {
        return Err(anyhow!("--whole-mac only works on a Mac"));
    }
    let plan = choose(&args).await?;
    let mut listen = build_client_listen_config(&args)?;
    listen.open_files = raise_open_file_limit();
    let control = listen.control_listen.clone().unwrap_or_default();
    let (socks, http) = (listen.socks_listen.clone(), listen.http_listen.clone());
    let listens = [
        ("--socks-listen", socks.as_str()),
        ("--http-listen", http.as_str()),
        ("--control-listen", control.as_str()),
    ];

    let running = async {
        match plan {
            Plan::Direct => {
                let accel = Arc::new(if args.fast_names {
                    DirectAccelerator::with_name_server(PUBLIC_NAME_SERVER)
                } else {
                    DirectAccelerator::new()
                });
                let mut engine = Engine::start(accel, listen).await?;
                engine.watch_device();
                if is_quiet() {
                    engine.follow_trouble(say_trouble);
                }
                tokio::select! {
                    err = engine.stopped() => Err(err),
                    never = announce_direct(&args) => match never {},
                }
            }
            Plan::Relay { url, token, is_new } => {
                run_token_relay(&args, listen, url, token, is_new).await
            }
            Plan::CertRelay { address, tls } => {
                let pool = CarrierPool::start(
                    pool_config(
                        args.carriers,
                        args.server_name.clone(),
                        address.clone(),
                        None,
                        args.relay_ports.clone(),
                    ),
                    tls,
                )?;
                let mut engine = Engine::start(pool.clone(), listen).await?;
                engine.watch_device();
                if is_quiet() {
                    engine.follow_trouble(say_trouble);
                }
                engine.follow_sharing(saved::shares);
                use_extra_network(&args, &pool).await;
                let announce = async {
                    println!("Connecting to {address}…");
                    if !connected(&pool).await {
                        return refused_certificates(&address);
                    }
                    match announce_on(&args, &pool, &address).await {}
                };
                tokio::select! {
                    err = engine.stopped() => Err(err),
                    err = announce => Err(err),
                }
            }
        }
    };
    tokio::select! {
        res = running => match res {
            Ok(never) => match never {},
            Err(e) => Err(listen_error::explain(e, &listens).await),
        },
        () = asked_to_stop() => {
            println!("\nSkyMux is off.");
            Ok(())
        }
    }
}

/// Starts using the second network that was asked for.
async fn use_extra_network(args: &ConnectArgs, pool: &CarrierPool) {
    if let Some(name) = &args.also_use {
        let network = DeviceNetwork::Interface(name.clone());
        let allowance = args.also_use_limit.saturating_mul(1_000_000);
        pool.set_extra_network(Some(ExtraNetwork { network, allowance }))
            .await;
    }
}

pub(crate) fn pool_config(
    carriers: usize,
    server_name: String,
    relay_addr: String,
    auth_token: Option<String>,
    relay_ports: Vec<u16>,
) -> PoolConfig {
    PoolConfig {
        relay_addr,
        server_name,
        num_carriers: carriers,
        optimistic_open: true,
        priority_scheduling: true,
        blackhole_watchdog: true,
        auth_token,
        // `require_private` already limits plain ws:// to this computer.
        allow_insecure_ws: true,
        relay_spki_pin_sha256: None,
        relay_ports,
        sister_of: None,
        relay_addr_file: saved::relay_addr_file(),
    }
}

/// Works out what the person means from what they typed and what is saved.
async fn choose(args: &ConnectArgs) -> Result<Plan> {
    if args.direct || args.fast_names {
        return Ok(Plan::Direct);
    }
    if let Some(certs) = args.certs.get() {
        let address = args
            .relay
            .clone()
            .or_else(|| args.target.clone())
            .context("certificates need --relay host:port to say which relay they are for")?;
        return Ok(Plan::CertRelay {
            address,
            tls: build_client_tls_config(certs.ca_cert, certs.cert, certs.key)?,
        });
    }
    let token = args.token.resolve()?;

    let mut address = args.relay.clone();
    if let Some(target) = args.target.as_deref() {
        let pairing = if let Some(link) = parse_pair_link(target)? {
            Some(link)
        } else if is_pair_code(target) {
            let relay = args.relay.as_deref().unwrap_or(DEFAULT_RELAY);
            Some((RelayUrl::parse(relay)?, target.to_string()))
        } else {
            None
        };
        if let Some((url, code)) = pairing {
            println!("Connecting this computer to {}…", url.authority());
            let (url, token) = claim_code(url, &code).await?;
            // The code works once, so not saving it would mean pairing again every time.
            saved::save(&SavedRelay {
                relay: url.ws_url(),
                auth_token: token.clone(),
            })?;
            println!("Saved. Next time, run `skymux connect`.");
            return Ok(Plan::Relay {
                url,
                token,
                is_new: false,
            });
        }
        if address.is_some() {
            return Err(anyhow!(
                "{target:?} isn't a 6-digit code or a skymux://pair link, and --relay is already set. \
                 Give the relay once"
            ));
        }
        address = Some(target.to_string());
    }

    let Some(address) = address else {
        // The variable may be set for a relay on this machine, so only an explicit flag is an error.
        if args.token.auth_token_file.is_some()
            || token.is_some() && token != std::env::var("SKYMUX_AUTH_TOKEN").ok()
        {
            return Err(anyhow!(
                "--auth-token needs --relay to say which relay it is for"
            ));
        }
        return Ok(match saved::load()? {
            Some(saved) => Plan::Relay {
                url: RelayUrl::parse(&saved.relay)?,
                token: saved.auth_token,
                is_new: false,
            },
            None => Plan::Direct,
        });
    };

    let url = RelayUrl::parse(&address)?;
    if let Some(token) = token {
        validate_token(&token)?;
        return Ok(Plan::Relay {
            url,
            token,
            is_new: true,
        });
    }
    match saved::load()? {
        Some(saved)
            if RelayUrl::parse(&saved.relay)? == url.clone().with_ws_path(url.ws_path())? =>
        {
            Ok(Plan::Relay {
                url,
                token: saved.auth_token,
                is_new: false,
            })
        }
        _ => Err(anyhow!(
            "{} needs a 6-digit code. Run `skymux pair` on the relay, then \
             `skymux connect 123-456 --relay {address}`",
            url.authority()
        )),
    }
}

async fn run_token_relay(
    args: &ConnectArgs,
    listen: ClientListenConfig,
    url: RelayUrl,
    token: String,
    is_new: bool,
) -> Result<Infallible> {
    url.require_private()?;
    let pool = CarrierPool::start_ws(pool_config(
        args.carriers,
        args.server_name.clone(),
        url.ws_url(),
        Some(token.clone()),
        args.relay_ports.clone(),
    ))?;
    let mut engine = Engine::start(pool.clone(), listen).await?;
    engine.watch_device();
    if is_quiet() {
        engine.follow_trouble(say_trouble);
    }
    engine.follow_sharing(saved::shares);
    use_extra_network(args, &pool).await;
    tokio::select! {
        err = engine.stopped() => Err(err),
        err = announce_relay(args, &pool, &url, &token, is_new && args.save) => Err(err),
    }
}

/// Reports when the relay connection is up, and then remembers it if `save` is set. Returns only
/// when it can never come up.
async fn announce_relay(
    args: &ConnectArgs,
    pool: &Arc<CarrierPool>,
    url: &RelayUrl,
    token: &str,
    save: bool,
) -> anyhow::Error {
    let at = url.authority();
    println!("Connecting to {at}…");
    // Ask alongside the engine. Once it has failed a few times, a relay stops saying why.
    let verdict = tokio::select! {
        biased;
        accepted = connected(pool) => Ok(if accepted {
            TokenVerdict::Accepted
        } else {
            TokenVerdict::Rejected
        }),
        verdict = check_token(url, token) => verdict,
    };
    match verdict {
        Ok(TokenVerdict::Accepted) => {}
        Ok(TokenVerdict::Rejected) => return rejected(&at),
        Ok(TokenVerdict::Later(_)) => {
            eprintln!("{at} can't check your pass or token right now. Still trying…");
        }
        Ok(TokenVerdict::Unexpected(status)) => return not_a_relay(&at, status),
        Err(HttpError::Closed { .. }) => eprintln!(
            "{at} is hanging up. It does that for a while after wrong tokens, so your pass or \
             token may have ended. Still trying…"
        ),
        Err(e) => eprintln!("Still trying: {e}."),
    }
    if !connected(pool).await {
        return rejected(&at);
    }
    if save {
        let saved = saved::save(&SavedRelay {
            relay: url.ws_url(),
            auth_token: token.to_string(),
        });
        match saved {
            Ok(()) => println!("Saved. Next time, run `skymux connect`."),
            Err(e) => return e,
        }
    }
    match announce_on(args, pool, &at).await {}
}

async fn announce_on(args: &ConnectArgs, pool: &CarrierPool, at: &str) -> Infallible {
    let delay = pool.avg_rtt_ms().await;
    println!("SkyMux is on, through {at} ({delay:.0} ms delay).");
    if !args.always_relay {
        println!(
            "Sites that are closer than the relay open directly. To find those, SkyMux tries most \
             sites directly, so any site may see this device's own address. \
             To prevent that, add --always-relay."
        );
    }
    if !args.without_relay.is_empty() {
        println!("Without the relay, so they see this device's own address:");
        for site in &args.without_relay {
            println!("  {site} and every site whose name ends in .{site}");
        }
    }
    let whole_mac = turn_on_whole_mac(args);
    print_usage(args, whole_mac.is_some());
    if is_quiet() {
        std::future::pending().await
    }
    report_outages(pool, at).await
}

/// Prototype, with `SKYMUX_PROTOTYPE=quiet`: says only whose fault it is when nothing loads, and when
/// that is over.
fn is_quiet() -> bool {
    std::env::var("SKYMUX_PROTOTYPE").is_ok_and(|name| name == "quiet")
}

fn say_trouble(now: Trouble) {
    println!(
        "{}",
        match now {
            Trouble::None | Trouble::Checking => "Working again.",
            Trouble::NoNetwork => "This computer isn't on any network.",
            Trouble::NoInternet =>
                "This Wi-Fi has no internet right now. Nothing answers, with or without SkyMux.",
            Trouble::SignIn =>
                "This Wi-Fi wants you to sign in: http://connectivitycheck.gstatic.com/generate_204",
            Trouble::Refused => "Your pass or token was refused. Connect again with a new code.",
            Trouble::Server => "The SkyMux server doesn't answer. The internet works without it.",
            Trouble::Unsure => "Something is wrong, and it isn't clear what. Try: skymux fix",
        }
    );
}

/// Says when the relay stops answering, and when it is back.
async fn report_outages(pool: &CarrierPool, at: &str) -> Infallible {
    let mut reported = None;
    let mut at = at.to_string();
    let mut relay = pool.metrics().await.relay_addr;
    loop {
        tokio::time::sleep(WATCH).await;
        let now = pool.metrics().await;
        if now.relay_addr != relay && now.healthy_carriers > 0 {
            at = RelayUrl::parse(&now.relay_addr).map_or(at, |url| url.authority());
            println!(
                "Now through {at}, which is nearer ({:.0} ms delay).",
                now.avg_rtt_ms
            );
            relay = now.relay_addr;
        }
        let failure = match now.last_failure {
            Some(failure) if now.healthy_carriers == 0 => Some(failure.reason),
            // Between losing the last connection and the first failed try, nothing is certain.
            _ if now.healthy_carriers == 0 => reported,
            _ => None,
        };
        if failure == reported {
            continue;
        }
        reported = failure;
        match failure {
            None => println!("Back on, through {at}."),
            Some(ConnectFailureReason::PassRejected) => println!("{}", rejected(&at)),
            Some(ConnectFailureReason::RelayUnreachable) => {
                println!("Can't reach {at}. Still trying…");
            }
            Some(ConnectFailureReason::TlsFailed) => {
                println!("Can't connect to {at} securely. Still trying…");
            }
        }
    }
}

/// Waits for the relay. False means that it refused the token or certificate.
async fn connected(pool: &CarrierPool) -> bool {
    loop {
        let now = pool.metrics().await;
        if now.healthy_carriers > 0 {
            return true;
        }
        if now
            .last_failure
            .is_some_and(|f| f.reason == ConnectFailureReason::PassRejected)
        {
            return false;
        }
        tokio::time::sleep(POLL).await;
    }
}

async fn announce_direct(args: &ConnectArgs) -> Infallible {
    println!("SkyMux is on, without a relay.");
    let whole_mac = turn_on_whole_mac(args);
    print_usage(args, whole_mac.is_some());
    println!(
        "To go through a relay instead: skymux connect 123-456 --relay https://relay.example.com"
    );
    std::future::pending().await
}

/// Keep the result: dropping it puts the Mac's own settings back.
fn turn_on_whole_mac(args: &ConnectArgs) -> Option<WholeMac> {
    if !args.whole_mac {
        return None;
    }
    let port = args.control_listen.rsplit(':').next().unwrap_or_default();
    match WholeMac::turn_on(&format!("http://127.0.0.1:{port}/proxy.pac")) {
        Ok(on) => {
            println!("This Mac now uses SkyMux on {}.", on.service);
            Some(on)
        }
        Err(e) => {
            eprintln!("Couldn't change this Mac's proxy settings: {e:#}");
            None
        }
    }
}

const EXTENSION: &str = "https://github.com/Kodylow/skymux/blob/main/docs/read-ahead.md#install";

fn print_usage(args: &ConnectArgs, is_whole_mac: bool) {
    println!();
    println!("  HTTP proxy   {}", args.http_listen);
    println!("  SOCKS5 proxy {}", args.socks_listen);
    println!("  Auto setup   http://{}/proxy.pac", args.control_listen);
    println!("  Status       http://{}", args.control_listen);
    println!();
    println!("Chrome and Edge show pages sooner with the SkyMux extension: {EXTENSION}");
    if is_whole_mac {
        println!("Press Ctrl-C to turn SkyMux off and put this Mac's proxy settings back.");
        return;
    }
    if cfg!(target_os = "macos") {
        println!("To use it for the whole Mac: skymux connect --whole-mac");
    } else {
        println!("Set one of these as the proxy in your browser or system settings.");
    }
    println!("Press Ctrl-C to turn SkyMux off.");
}

fn rejected(at: &str) -> anyhow::Error {
    anyhow!(
        "{at} didn't accept this token, or your pass has ended. Get a new 6-digit code with \
         `skymux pair` on the relay, or run `skymux connect --direct` to go without one"
    )
}

fn refused_certificates(at: &str) -> anyhow::Error {
    anyhow!(
        "{at} didn't accept these certificates. Use files from the same `skymux keygen` run as \
         the relay"
    )
}

fn not_a_relay(at: &str, status: u16) -> anyhow::Error {
    anyhow!("{at} answered, but not as a SkyMux relay (HTTP {status}). Check the address")
}

async fn asked_to_stop() {
    let ctrl_c = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                () = ctrl_c => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    ctrl_c.await;
}
