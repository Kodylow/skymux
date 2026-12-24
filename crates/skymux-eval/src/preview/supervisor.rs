//! Child-process supervision, shutdown signals, and top-level Replit mode dispatcher.

use super::demo::{run_geo_demo, run_local_demo};
use super::policy::{resolve_mode, PreviewExposure, RunMode};
use crate::skymux_path;
use anyhow::{anyhow, Result};
use tokio::process::Command;

/// Arguments for the supervised relay. The auth token is deliberately not among them: any
/// local user can read a process's arguments, so it travels in the environment instead.
pub(crate) fn build_relay_args(
    port: u16,
    allow_edge_tls: bool,
    express_pages: bool,
) -> Vec<String> {
    let mut args = vec![
        "relay".to_string(),
        "--listen".to_string(),
        format!("0.0.0.0:{port}"),
    ];
    if allow_edge_tls {
        args.push("--allow-edge-tls".to_string());
    }
    if express_pages {
        args.push("--express-pages".to_string());
    }
    args
}

/// The words that `skymux relay` takes as "no" in the same variable.
pub(crate) fn is_off(value: &str) -> bool {
    let value = value.trim().to_ascii_lowercase();
    matches!(&*value, "" | "0" | "n" | "no" | "f" | "false" | "off")
}

pub async fn run_replit_supervisor(port: u16, mode_override: Option<String>) -> Result<()> {
    let mode_env = mode_override.or_else(|| std::env::var("SKYMUX_MODE").ok());
    let is_deployment = std::env::var("REPLIT_DEPLOYMENT")
        .map(|v| v == "1")
        .unwrap_or(false);
    let auth_token = std::env::var("SKYMUX_AUTH_TOKEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let control_auth_token = std::env::var("SKYMUX_CONTROL_TOKEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let exposure = if is_deployment {
        PreviewExposure::PublicDeployment
    } else {
        PreviewExposure::DevPreview
    };

    let mode = resolve_mode(mode_env.as_deref(), is_deployment, auth_token.is_some())?;
    let exe = skymux_path()?;

    match mode {
        RunMode::RelayWs => {
            let token = auth_token.ok_or_else(|| {
                anyhow!("SKYMUX_MODE=relay-ws requires SKYMUX_AUTH_TOKEN in Replit Secrets")
            })?;
            skymux_relay::validate_auth_token(&token)?;
            let allow_edge_tls = std::env::var("SKYMUX_ALLOW_EDGE_TLS")
                .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
                .unwrap_or(false);
            // On unless it is turned off, because people choose Express one page at a time.
            let express_pages = std::env::var("SKYMUX_EXPRESS_PAGES").map_or(true, |v| !is_off(&v));
            let args = build_relay_args(port, allow_edge_tls, express_pages);
            println!("SkyMux WebSocket relay listening on 0.0.0.0:{port}");
            if express_pages {
                println!("It can read the pages that people open in Express, and no others");
            }
            if allow_edge_tls {
                println!("Edge TLS is on: it can read requests that come that way");
            }
            let status = Command::new(&exe)
                .args(&args)
                // The flag has said it, and the relay may read other words in here.
                .env_remove("SKYMUX_EXPRESS_PAGES")
                .env("SKYMUX_AUTH_TOKEN", &token)
                .status()
                .await?;
            if !status.success() {
                return Err(anyhow!("skymux relay exited with {status}"));
            }
            Ok(())
        }
        RunMode::Demo => run_local_demo(&exe, port, exposure, control_auth_token).await,
        RunMode::GeoDemo => run_geo_demo(&exe, port, exposure, control_auth_token).await,
    }
}
