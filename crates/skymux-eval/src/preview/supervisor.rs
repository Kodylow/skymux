//! Child-process supervision, shutdown signals, and top-level Replit mode dispatcher.

use super::demo::{run_geo_demo, run_local_demo};
use super::policy::{resolve_mode, PreviewExposure, RunMode};
use crate::current_exe_path;
use anyhow::{anyhow, Result};
use std::time::Duration;
use tokio::process::{Child, Command};

pub(crate) async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

pub(crate) struct ChildGuard(Vec<Child>);

impl ChildGuard {
    pub(crate) fn new() -> Self {
        Self(Vec::new())
    }

    pub(crate) fn push(&mut self, child: Child) {
        self.0.push(child);
    }

    pub(crate) fn any_exited(&mut self) -> bool {
        self.0
            .iter_mut()
            .any(|c| matches!(c.try_wait(), Ok(Some(_))))
    }

    pub(crate) async fn terminate_all(&mut self) {
        for child in self.0.iter_mut().rev() {
            let _ = child.start_kill();
        }
        for child in self.0.iter_mut() {
            let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
        }
        self.0.clear();
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        for child in self.0.iter_mut().rev() {
            let _ = child.start_kill();
        }
    }
}

/// Arguments for the supervised relay. The auth token is deliberately not among them: any
/// local user can read a process's arguments, so it travels in the environment instead.
pub(crate) fn build_relay_ws_args(port: u16, allow_edge_tls: bool) -> Vec<String> {
    let mut args = vec![
        "relay-ws".to_string(),
        "--listen".to_string(),
        format!("0.0.0.0:{port}"),
    ];
    if allow_edge_tls {
        args.push("--allow-edge-tls".to_string());
    } else {
        args.push("--zero-knowledge".to_string());
    }
    args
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
        .or_else(|| std::env::var("SKYMUX_CONTROL_AUTH_TOKEN").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let exposure = if is_deployment {
        PreviewExposure::PublicDeployment
    } else {
        PreviewExposure::DevPreview
    };

    let mode = resolve_mode(mode_env.as_deref(), is_deployment, auth_token.is_some())?;
    let exe = current_exe_path()?;

    match mode {
        RunMode::RelayWs => {
            let token = auth_token.ok_or_else(|| {
                anyhow!("SKYMUX_MODE=relay-ws requires SKYMUX_AUTH_TOKEN in Replit Secrets")
            })?;
            skymux_relay::validate_auth_token(&token)?;
            let allow_edge_tls = std::env::var("SKYMUX_ALLOW_EDGE_TLS")
                .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
                .unwrap_or(false);
            let args = build_relay_ws_args(port, allow_edge_tls);
            if allow_edge_tls {
                println!(
                    "SkyMux WebSocket relay listening on 0.0.0.0:{port} (Edge TLS opt-in enabled)"
                );
            } else {
                println!(
                    "SkyMux WebSocket relay listening on 0.0.0.0:{port} (zero-knowledge mode)"
                );
            }
            let status = Command::new(&exe)
                .args(&args)
                .env("SKYMUX_AUTH_TOKEN", &token)
                .status()
                .await?;
            if !status.success() {
                return Err(anyhow!("skymux relay-ws exited with {status}"));
            }
            Ok(())
        }
        RunMode::Demo => run_local_demo(&exe, port, exposure, control_auth_token).await,
        RunMode::GeoDemo => run_geo_demo(&exe, port, exposure, control_auth_token).await,
    }
}
