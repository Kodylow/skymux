mod args;
mod bench_doctor;
mod config;
mod direct;
mod macos_proxy;
mod pairing;
mod private_file;

use anyhow::{anyhow, Result};
use args::{Cli, Cmd};
use bench_doctor::{run_bench_load, run_bench_origin, run_doctor};
use clap::Parser;
use config::{
    build_client_listen_config, build_relay_config, resolve_relay_ws_listen,
    resolve_replit_run_port, resolve_secret_value,
};
use macos_proxy::handle_macos_proxy;
use pairing::{run_pair, run_pair_code};
use skymux_client::run_client_listeners;
use skymux_core::{CarrierPool, PoolConfig};
use skymux_proto::{build_client_tls_config, build_server_tls_config, generate_mtls_pki};
use skymux_relay::{run_relay, run_ws_relay};
use tracing_subscriber::EnvFilter;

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
        Cmd::Direct {
            socks_listen,
            http_listen,
            control_listen,
        } => direct::run_direct(socks_listen, http_listen, control_listen).await?,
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
