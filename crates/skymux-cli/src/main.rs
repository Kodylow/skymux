mod args;
mod config;
mod connect;
mod doctor;
mod fix;
mod listen_error;
mod macos_proxy;
mod pairing;
mod private_file;
mod record;
mod relay_http;
mod run;
mod saved;
mod secret;
mod whole_mac;

use anyhow::{anyhow, Context, Result};
use args::{Choice, Cli, Cmd, RelayArgs, SealedBridgeArgs, SealedExpressArgs};
use clap::Parser;
use config::{build_relay_config, resolve_relay_ws_listen, DEFAULT_CERT_RELAY_LISTEN};
use macos_proxy::handle_macos_proxy;
use pairing::run_pair;
use secret::resolve_secret_value;
use skymux_net::{build_server_tls_config, generate_mtls_pki};
use skymux_relay::{
    prepare_express, run_relay, run_ws_relay, AnswersConfig, SisterKey, TrustedProxies,
};
use skymux_service::Service;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use tracing_subscriber::EnvFilter;

/// Most relays run here. Alpine's own allocator takes one lock for all threads and makes a busy
/// relay about three times slower. This one costs about 8 MB more memory.
#[cfg(target_os = "linux")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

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
        Cmd::Connect(_) | Cmd::Relay(_) | Cmd::SealedExpress(_) | Cmd::SealedBridge(_)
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

/// `None` without a key, so that a relay answers questions only if its owner set that up.
fn read_answers_config(args: &RelayArgs) -> Result<Option<AnswersConfig>> {
    let (inline, file) = (args.answers_key.clone(), args.answers_key_file.clone());
    let Some(key) = resolve_secret_value(inline, file, "answers-key")? else {
        return Ok(None);
    };
    let (model, url) = (args.answers_model.clone(), args.answers_url.clone());
    AnswersConfig::new(key, model, args.answers_per_day, url).map(Some)
}

async fn run_relay_command(args: &RelayArgs) -> Result<()> {
    let (listen, served) = if let Some(certs) = args.certs.get() {
        let listen = args
            .listen
            .clone()
            .unwrap_or_else(|| DEFAULT_CERT_RELAY_LISTEN.to_string());
        let tls = build_server_tls_config(certs.ca_cert, certs.cert, certs.key)?;
        let mut config = build_relay_config(args, listen.clone())?;
        config.answers = read_answers_config(args)?;
        (listen, run_relay(prepare_express(config).await, tls).await)
    } else {
        let token = args.token.resolve()?.ok_or_else(|| {
            anyhow!(
                "a relay needs a secret token. Create one with: \
                 export SKYMUX_AUTH_TOKEN=\"$(openssl rand -hex 32)\""
            )
        })?;
        let listen = resolve_relay_ws_listen(args.listen.clone(), std::env::var("PORT"))?;
        let mut config = build_relay_config(args, listen.clone())?;
        config.answers = read_answers_config(args)?;
        config.trusted_proxies = TrustedProxies::from_env()?;
        let key = resolve_secret_value(None, args.sister_key_file.clone(), "sister-key")?;
        config.sister_key = key.map(|key| SisterKey::new(key, &token)).transpose()?;
        (listen, {
            let service = Service::from_env(&token, config.has_visitors());
            run_ws_relay(prepare_express(config).await, token, service).await
        })
    };
    match served {
        Ok(()) => Ok(()),
        Err(e) => Err(listen_error::explain(e, &[("--listen", &listen)]).await),
    }
}

#[cfg(target_os = "linux")]
async fn run_sealed_express(args: SealedExpressArgs) -> Result<()> {
    let enclave = skymux_relay::NitroEnclave::start().await?;
    let config = skymux_relay::RelayConfig {
        in_enclave: true,
        // Like a blind relay, so that addresses without `https://` become encrypted ones.
        egress_policy: https_policy(false),
        express_browser: args.express_browser,
        edge_ca_cert: args.edge_ca_cert,
        max_connections: skymux_relay::MAX_ALLOWED_CONNECTIONS,
        ..Default::default()
    };
    skymux_relay::run_sealed(prepare_express(config).await, enclave).await
}

#[cfg(target_os = "linux")]
async fn run_sealed_bridge(args: SealedBridgeArgs) -> Result<()> {
    skymux_relay::run_bridge(skymux_relay::BridgeConfig {
        enclave_cid: args.enclave,
        listen_addr: args.listen,
        egress_policy: https_policy(args.allow_private),
    })
    .await
}

#[cfg(target_os = "linux")]
fn https_policy(allow_private: bool) -> skymux_net::EgressPolicy {
    skymux_net::EgressPolicy {
        allowed_ports: Some(vec![443]),
        allow_private,
        ..Default::default()
    }
}

#[cfg(not(target_os = "linux"))]
async fn run_sealed_express(_: SealedExpressArgs) -> Result<()> {
    Err(anyhow!(
        "sealed Express runs only on Linux, inside a Nitro Enclave"
    ))
}

#[cfg(not(target_os = "linux"))]
async fn run_sealed_bridge(_: SealedBridgeArgs) -> Result<()> {
    Err(anyhow!(
        "the bridge runs only on the Linux server around an enclave"
    ))
}

async fn run(cmd: Cmd) -> Result<()> {
    match cmd {
        Cmd::Connect(args) => connect::run_connect(args).await?,
        Cmd::Record {
            note,
            list: false,
            json,
        } => record::run_record(note, json).await?,
        Cmd::Record { json, .. } => record::list_records(json)?,
        Cmd::Run(args) => return run::run_command(args).await,
        Cmd::Fix(args) => fix::run_fix(&args).await?,
        Cmd::Forget => {
            if saved::forget()? {
                println!("Removed the saved relay. `skymux connect` now goes without one.");
            } else {
                println!("No relay was saved.");
            }
        }
        Cmd::Share { choice } => {
            if let Some(choice) = choice {
                saved::set_sharing(choice == Choice::On)?;
            }
            println!(
                "Sharing is {}. {}",
                if saved::shares() { "on" } else { "off" },
                if choice.is_some() {
                    "A running SkyMux follows within seconds."
                } else {
                    "Change it with `skymux share on` or `skymux share off`."
                }
            );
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
        Cmd::Relay(args) => run_relay_command(&args).await?,
        Cmd::SealedExpress(args) => run_sealed_express(args).await?,
        Cmd::SealedBridge(args) => run_sealed_bridge(args).await?,
        Cmd::Doctor(args) => doctor::run_doctor(&args).await?,
        Cmd::MacosProxy { action } => {
            handle_macos_proxy(action)?;
        }
        Cmd::Pair(args) => run_pair(args).await?,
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
