mod args;
mod bench_doctor;
mod config;
mod connect;
mod direct;
mod doctor;
mod listen_error;
mod macos_proxy;
mod pairing;
mod private_file;
mod relay_http;
mod saved;

use anyhow::{anyhow, Context, Result};
use args::{Cli, Cmd};
use bench_doctor::{run_bench_load, run_bench_origin, run_mtls_doctor};
use clap::Parser;
use config::{
    build_client_listen_config, build_relay_config, resolve_relay_ws_listen,
    resolve_replit_run_port, resolve_secret_value,
};
use macos_proxy::handle_macos_proxy;
use pairing::{run_pair, run_pair_code};
use relay_http::RelayUrl;
use skymux_client::run_client_listeners;
use skymux_core::{CarrierPool, PoolConfig};
use skymux_proto::{build_client_tls_config, build_server_tls_config, generate_mtls_pki};
use skymux_relay::{run_relay, run_ws_relay, TrustedProxies};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use tracing_subscriber::EnvFilter;

fn main() -> ExitCode {
    let cli = Cli::parse();
    init_logging(&cli.cmd);
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: can't start SkyMux: {e}");
            return ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(run(cli.cmd));
    // Don't make the person wait for a stuck DNS lookup.
    runtime.shutdown_background();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // One line, because the Mac app shows the last line of stderr.
            eprintln!("error: {}", format!("{e:#}").replace('\n', " "));
            ExitCode::FAILURE
        }
    }
}

fn init_logging(cmd: &Cmd) {
    // The servers log to stdout, as they always have: the Mac app doesn't drain stderr while
    // SkyMux runs, so logging there could fill the pipe and stall it.
    let is_server = matches!(
        cmd,
        Cmd::Client { .. }
            | Cmd::Direct { .. }
            | Cmd::Relay { .. }
            | Cmd::RelayWs { .. }
            | Cmd::ReplitRun { .. }
    );
    let default_level = if matches!(cmd, Cmd::Connect(_)) {
        "error"
    } else {
        "info"
    };
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_level));
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false);
    if is_server {
        builder.with_ansi(use_color(std::io::stdout())).init();
    } else {
        builder
            .with_ansi(use_color(std::io::stderr()))
            .with_writer(std::io::stderr)
            .init();
    }
}

fn use_color(out: impl IsTerminal) -> bool {
    out.is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

/// Moves certificates already in `dir` aside, because replacing them disconnects every device.
fn back_up_pki(dir: &Path) -> Result<Option<PathBuf>> {
    const FILES: [&str; 6] = [
        "ca.crt",
        "ca.key",
        "relay.crt",
        "relay.key",
        "client.crt",
        "client.key",
    ];
    let existing: Vec<_> = FILES.iter().filter(|f| dir.join(f).exists()).collect();
    if existing.is_empty() {
        return Ok(None);
    }
    let backup = (1..)
        .map(|n| dir.join(format!("old-{n}")))
        .find(|p| !p.exists())
        .context("no free backup folder name")?;
    std::fs::create_dir(&backup).with_context(|| format!("can't create {}", backup.display()))?;
    for file in existing {
        std::fs::rename(dir.join(file), backup.join(file))
            .with_context(|| format!("can't move {file} to {}", backup.display()))?;
    }
    Ok(Some(backup))
}

/// People paste the relay's web address; the engine wants the WebSocket one.
fn websocket_address(relay: String) -> String {
    if relay.starts_with("https://") || relay.starts_with("http://") {
        RelayUrl::parse(&relay).map_or(relay, |url| url.ws_url())
    } else {
        relay
    }
}

fn missing_certs() -> anyhow::Error {
    anyhow!(
        "a relay given as host:port needs --ca-cert, --cert and --key. \
         If yours uses a token, write it as wss://host/mux"
    )
}

async fn run(cmd: Cmd) -> Result<()> {
    match cmd {
        Cmd::Connect(args) => connect::run_connect(args).await?,
        Cmd::Forget => {
            if saved::forget()? {
                println!("Removed the saved relay. `skymux connect` now goes without one.");
            } else {
                println!("No relay was saved.");
            }
        }
        Cmd::Keygen { out_dir, sans } => {
            let backup = back_up_pki(&out_dir)?;
            generate_mtls_pki(&out_dir, &sans)
                .with_context(|| format!("can't create certificates in {}", out_dir.display()))?;
            if let Some(backup) = backup {
                println!(
                    "Moved the previous certificates to {}. Devices set up with them need new ones.",
                    backup.display()
                );
            }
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
            #[cfg(feature = "quic")]
            quic_listen,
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
            let listen = relay_cfg.listen_addr.clone();
            #[cfg(feature = "quic")]
            if let Some(listen_addr) = quic_listen {
                let quic_cfg = skymux_relay::RelayConfig {
                    listen_addr,
                    ..relay_cfg.clone()
                };
                let quic = skymux_relay::run_quic_relay(
                    quic_cfg,
                    tls_cfg.clone(),
                    skymux_quic::QuicTuning::default(),
                );
                if let Err(e) = tokio::try_join!(run_relay(relay_cfg, tls_cfg), quic) {
                    return Err(listen_error::explain(e, &[("--listen", &listen)]).await);
                }
                return Ok(());
            }
            if let Err(e) = run_relay(relay_cfg, tls_cfg).await {
                return Err(listen_error::explain(e, &[("--listen", &listen)]).await);
            }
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
                            "a relay needs a secret token. Create one with: export SKYMUX_AUTH_TOKEN=\"$(openssl rand -hex 32)\""
                        )
                    },
                )?;
            let listen_addr = resolve_relay_ws_listen(listen, std::env::var("PORT"))?;
            let mut relay_cfg = build_relay_config(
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
            relay_cfg.trusted_proxies = TrustedProxies::from_env()?;
            let listen = relay_cfg.listen_addr.clone();
            if let Err(e) = run_ws_relay(relay_cfg, resolved_auth_token).await {
                return Err(listen_error::explain(e, &[("--listen", &listen)]).await);
            }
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
            #[cfg(feature = "quic")]
            quic,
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
            let relay = websocket_address(relay);
            #[cfg(feature = "quic")]
            let quic_settings = quic.then(|| skymux_quic::QuicSettings {
                relay_addr: relay.clone(),
                connections: 2,
                tuning: skymux_quic::QuicTuning::default(),
            });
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
                #[cfg(feature = "quic")]
                if quic {
                    return Err(anyhow!("--quic needs an mTLS relay, not a WebSocket one"));
                }
                CarrierPool::start_ws(pool_cfg)?
            } else {
                let ca = ca_cert.ok_or_else(missing_certs)?;
                let c = cert.ok_or_else(missing_certs)?;
                let k = key.ok_or_else(missing_certs)?;
                let tls_cfg = build_client_tls_config(&ca, &c, &k)?;
                #[cfg(feature = "quic")]
                let pool = match quic_settings {
                    Some(settings) => CarrierPool::start_with_quic(pool_cfg, tls_cfg, settings)?,
                    None => CarrierPool::start(pool_cfg, tls_cfg)?,
                };
                #[cfg(not(feature = "quic"))]
                let pool = CarrierPool::start(pool_cfg, tls_cfg)?;
                pool
            };
            if generated_session_auth {
                if let Some(ref auth) = listen_cfg.proxy_auth {
                    eprintln!(
                        "SkyMux LAN proxy authentication enabled (generated per-session credentials): username={} password={}",
                        auth.username, auth.password
                    );
                }
            }
            let socks = listen_cfg.socks_listen.clone();
            let http = listen_cfg.http_listen.clone();
            let accel = listen_cfg.accel_listen.clone();
            let control = listen_cfg.control_listen.clone();
            if let Err(e) = run_client_listeners(pool, listen_cfg).await {
                let mut listens = vec![("--socks-listen", &*socks), ("--http-listen", &*http)];
                listens.extend(accel.as_deref().map(|a| ("--accel-listen", a)));
                listens.extend(control.as_deref().map(|c| ("--control-listen", c)));
                return Err(listen_error::explain(e, &listens).await);
            }
        }
        Cmd::Direct {
            socks_listen,
            http_listen,
            control_listen,
        } => {
            let res = direct::run_direct(
                socks_listen.clone(),
                http_listen.clone(),
                control_listen.clone(),
            )
            .await;
            if let Err(e) = res {
                let mut listens = vec![
                    ("--socks-listen", socks_listen.as_str()),
                    ("--http-listen", http_listen.as_str()),
                ];
                listens.extend(control_listen.as_deref().map(|c| ("--control-listen", c)));
                return Err(listen_error::explain(e, &listens).await);
            }
        }
        Cmd::Doctor {
            relay,
            auth_token,
            auth_token_file,
            json,
            server_name,
            ca_cert,
            cert,
            key,
        } => match (relay, ca_cert, cert, key) {
            (Some(relay), Some(ca), Some(cert), Some(key)) => {
                run_mtls_doctor(&relay, &server_name, &ca, &cert, &key).await?;
            }
            (relay, ..) => {
                let token = resolve_secret_value(auth_token, auth_token_file, "auth-token")?;
                doctor::run_doctor(relay, token, json).await?;
            }
        },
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
            run_pair(
                relay,
                server_name,
                pki_dir,
                auth_token,
                auth_token_file,
                carriers,
                out,
            )?;
        }
        Cmd::PairCode {
            relay,
            auth_token,
            auth_token_file,
        } => {
            let tok = resolve_secret_value(auth_token, auth_token_file, "auth-token")?.ok_or_else(
                || {
                    anyhow!(
                        "this needs the token the relay was started with. Set SKYMUX_AUTH_TOKEN, or use --auth-token-file"
                    )
                },
            )?;
            run_pair_code(relay.as_deref(), &tok).await?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_certificates_never_destroy_old_ones() {
        let dir = std::env::temp_dir().join(format!("skymux-cli-pki-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(back_up_pki(&dir).unwrap(), None);
        for expected in ["old-1", "old-2"] {
            generate_mtls_pki(&dir, &[]).unwrap();
            let ca = std::fs::read(dir.join("ca.key")).unwrap();
            let backup = back_up_pki(&dir).unwrap().unwrap();
            assert_eq!(backup, dir.join(expected));
            assert_eq!(std::fs::read(backup.join("ca.key")).unwrap(), ca);
            assert!(!dir.join("ca.key").exists());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn web_addresses_become_websocket_addresses() {
        assert_eq!(
            websocket_address("https://r.example".into()),
            "wss://r.example/mux"
        );
        assert_eq!(websocket_address("r.example:443".into()), "r.example:443");
    }
}

#[cfg(test)]
pub(crate) mod test_env {
    pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    pub(crate) struct EnvGuard {
        saved: Vec<(&'static str, Option<String>)>,
    }

    impl EnvGuard {
        pub(crate) fn set(vars: &[(&'static str, &str)]) -> Self {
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
}
