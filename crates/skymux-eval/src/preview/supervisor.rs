//! Child-process supervision, shutdown signals, and top-level Replit mode dispatcher.

use super::demo::{run_geo_demo, run_local_demo};
use super::policy::{resolve_mode, PreviewExposure, RunMode};
use crate::skymux_path;
use anyhow::{anyhow, Result};
use std::future::Future;
use std::process::ExitStatus;
use std::time::Duration;
use tokio::process::Command;
use tokio::time::Instant;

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

/// A relay that ends sooner has a wrong setting, which no restart repairs.
const WORKS_AFTER: Duration = Duration::from_secs(10);
/// Pause before the next start, in case what made it crash goes on. Doubles each time.
const FIRST_PAUSE: Duration = Duration::from_millis(500);
const MAX_PAUSE: Duration = Duration::from_secs(30);

/// Starts the relay again whenever it crashes, or the system kills it for want of memory. Everyone's
/// devices connect again by themselves, but only once there is a relay.
async fn keep_running<F>(mut start: impl FnMut() -> F) -> Result<()>
where
    F: Future<Output = std::io::Result<ExitStatus>>,
{
    let mut has_worked = false;
    let mut pause = FIRST_PAUSE;
    loop {
        let started = Instant::now();
        let status = start().await?;
        if status.success() {
            return Ok(());
        }
        if started.elapsed() >= WORKS_AFTER {
            has_worked = true;
            pause = FIRST_PAUSE;
        }
        if !has_worked {
            return Err(anyhow!("skymux relay exited with {status}"));
        }
        eprintln!("skymux relay exited with {status}. Starting it again");
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(MAX_PAUSE);
    }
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
            keep_running(|| {
                Command::new(&exe)
                    .args(&args)
                    // The flag has said it, and the relay may read other words in here.
                    .env_remove("SKYMUX_EXPRESS_PAGES")
                    .env("SKYMUX_AUTH_TOKEN", &token)
                    .status()
            })
            .await
        }
        RunMode::Demo => run_local_demo(&exe, port, exposure, control_auth_token).await,
        RunMode::GeoDemo => run_geo_demo(&exe, port, exposure, control_auth_token).await,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    /// Runs a relay that ends after so many seconds with these statuses. Returns when each began.
    async fn starts(runs: &[(u64, i32)]) -> (Vec<u64>, bool) {
        let begin = Instant::now();
        let mut starts = Vec::new();
        let ended = keep_running(|| {
            let (seconds, status) = runs[starts.len()];
            starts.push(begin.elapsed().as_secs());
            async move {
                tokio::time::sleep(Duration::from_secs(seconds)).await;
                Ok(ExitStatus::from_raw(status))
            }
        })
        .await;
        (starts, ended.is_ok())
    }

    #[tokio::test(start_paused = true)]
    async fn a_relay_that_worked_is_started_again() {
        const KILLED: i32 = 9;
        const WRONG_SETTING: i32 = 1 << 8;
        assert_eq!(starts(&[(0, WRONG_SETTING)]).await, (vec![0], false));
        assert_eq!(starts(&[(60, 0)]).await, (vec![0], true));

        // It crashes at once a few times, as long as whatever killed it goes on.
        let crashes = [(60, KILLED), (0, KILLED), (0, KILLED), (0, KILLED), (60, 0)];
        assert_eq!(starts(&crashes).await, (vec![0, 60, 61, 63, 67], true));
    }
}
