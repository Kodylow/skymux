//! `skymux connect`: the one command that turns SkyMux on.

use crate::args::ConnectArgs;
use crate::config::resolve_secret_value;
use crate::direct::run_direct;
use crate::listen_error;
use crate::pairing::{claim_code, is_pair_code, parse_pair_link, DEFAULT_RELAY};
use crate::relay_http::{check_token, validate_token, HttpError, RelayUrl, TokenVerdict};
use crate::saved::{self, SavedRelay};
use anyhow::{anyhow, Result};
use skymux_client::{run_client_listeners, ClientListenConfig};
use skymux_core::{CarrierPool, PoolConfig};
use std::sync::Arc;
use std::time::Duration;

const POLL: Duration = Duration::from_millis(100);

enum Plan {
    Direct,
    Relay {
        url: RelayUrl,
        token: String,
        /// The relay hasn't accepted this token on this computer before.
        is_new: bool,
    },
}

pub(crate) async fn run_connect(args: ConnectArgs) -> Result<()> {
    let plan = choose(&args).await?;
    let listens = [
        ("--socks-listen", args.socks_listen.as_str()),
        ("--http-listen", args.http_listen.as_str()),
        ("--control-listen", args.control_listen.as_str()),
    ];
    let running = async {
        match plan {
            Plan::Direct => {
                tokio::select! {
                    biased;
                    res = run_direct(
                        args.socks_listen.clone(),
                        args.http_listen.clone(),
                        Some(args.control_listen.clone()),
                    ) => res,
                    never = announce_direct(&args) => match never {},
                }
            }
            Plan::Relay { url, token, is_new } => run_relay_mode(&args, url, token, is_new).await,
        }
    };
    tokio::select! {
        res = running => match res {
            Ok(()) => Err(anyhow!("SkyMux stopped unexpectedly. Run `skymux connect` again")),
            Err(e) => Err(listen_error::explain(e, &listens).await),
        },
        () = asked_to_stop() => {
            println!("\nSkyMux is off.");
            Ok(())
        }
    }
}

/// Works out what the person means from what they typed and what is saved.
async fn choose(args: &ConnectArgs) -> Result<Plan> {
    if args.direct {
        return Ok(Plan::Direct);
    }
    let token = resolve_secret_value(
        args.auth_token.clone(),
        args.auth_token_file.clone(),
        "auth-token",
    )?;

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
        if args.auth_token_file.is_some()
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
            "{} needs a 6-digit code. Run `skymux pair-code` on the relay, then \
             `skymux connect 123-456 --relay {address}`",
            url.authority()
        )),
    }
}

async fn run_relay_mode(
    args: &ConnectArgs,
    url: RelayUrl,
    token: String,
    is_new: bool,
) -> Result<()> {
    url.require_private()?;
    let at = url.authority();
    if is_new {
        // Ask once before starting: many connections with a wrong token would get this address
        // blocked by the relay for a while.
        match check_token(&url, &token).await {
            Ok(TokenVerdict::Rejected) => return Err(rejected(&at)),
            Ok(TokenVerdict::Accepted) if args.save => {
                saved::save(&SavedRelay {
                    relay: url.ws_url(),
                    auth_token: token.clone(),
                })?;
                println!("Saved. Next time, run `skymux connect`.");
            }
            Ok(TokenVerdict::Unexpected(status)) => return Err(not_a_relay(&at, status)),
            Ok(TokenVerdict::Accepted) => {}
            // The Wi-Fi may come back, so keep going and let the engine retry.
            Err(e) if args.save => eprintln!("Not saved yet: {e}."),
            Err(_) => {}
        }
    }

    let pool = CarrierPool::start_ws(PoolConfig {
        relay_addr: url.ws_url(),
        server_name: "localhost".to_string(),
        num_carriers: args.carriers,
        optimistic_open: true,
        priority_scheduling: true,
        blackhole_watchdog: true,
        mss: Some(1280),
        auth_token: Some(token.clone()),
        // `require_private` above already limits plain ws:// to this computer.
        allow_insecure_ws: true,
        relay_spki_pin_sha256: None,
    })?;
    let listeners = run_client_listeners(
        pool.clone(),
        ClientListenConfig {
            socks_listen: args.socks_listen.clone(),
            http_listen: args.http_listen.clone(),
            control_listen: Some(args.control_listen.clone()),
            // Its default port is often taken by a development server, and nothing here mentions it.
            accel_listen: None,
            ..ClientListenConfig::default()
        },
    );
    tokio::select! {
        biased;
        res = listeners => res,
        err = announce_relay(args, &pool, &url, &token) => Err(err),
    }
}

/// Reports when the relay connection is up. Returns only when it can never come up.
async fn announce_relay(
    args: &ConnectArgs,
    pool: &Arc<CarrierPool>,
    url: &RelayUrl,
    token: &str,
) -> anyhow::Error {
    let at = url.authority();
    println!("Connecting to {at}…");
    // Ask alongside the engine. Once it has failed a few times, a relay stops saying why.
    let verdict = tokio::select! {
        biased;
        () = connected(pool) => Ok(TokenVerdict::Accepted),
        verdict = check_token(url, token) => verdict,
    };
    match verdict {
        Ok(TokenVerdict::Accepted) => {}
        Ok(TokenVerdict::Rejected) => return rejected(&at),
        Ok(TokenVerdict::Unexpected(status)) => return not_a_relay(&at, status),
        Err(HttpError::Closed { .. }) => eprintln!(
            "{at} is hanging up. It does that for a while after wrong tokens, so your pass or \
             token may have ended. Still trying…"
        ),
        Err(e) => eprintln!("Still trying: {e}."),
    }
    connected(pool).await;
    let delay = pool.avg_rtt_ms().await;
    println!("SkyMux is on, through {at} ({delay:.0} ms delay).");
    println!("Dashboard: http://{}", args.control_listen);
    print_usage(args);
    std::future::pending().await
}

async fn connected(pool: &CarrierPool) {
    while pool.metrics().await.healthy_carriers == 0 {
        tokio::time::sleep(POLL).await;
    }
}

async fn announce_direct(args: &ConnectArgs) -> std::convert::Infallible {
    while tokio::net::TcpStream::connect(&args.http_listen)
        .await
        .is_err()
    {
        tokio::time::sleep(POLL).await;
    }
    println!("SkyMux is on, without a relay.");
    print_usage(args);
    println!(
        "To go through a relay instead: skymux connect 123-456 --relay https://relay.example.com"
    );
    std::future::pending().await
}

fn print_usage(args: &ConnectArgs) {
    println!();
    println!("  HTTP proxy   {}", args.http_listen);
    println!("  SOCKS5 proxy {}", args.socks_listen);
    println!("  Auto setup   http://{}/proxy.pac", args.control_listen);
    println!();
    if cfg!(target_os = "macos") {
        println!("To use it for the whole Mac: skymux macos-proxy on");
        println!("Before you quit:             skymux macos-proxy off");
    } else {
        println!("Set one of these as the proxy in your browser or system settings.");
    }
    println!("Press Ctrl-C to turn SkyMux off.");
}

fn rejected(at: &str) -> anyhow::Error {
    anyhow!(
        "{at} didn't accept this token, or your pass has ended. Get a new 6-digit code with \
         `skymux pair-code` on the relay, or run `skymux connect --direct` to go without one"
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
