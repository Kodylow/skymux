//! Runs the relay on Replit, with its settings from the project's secrets.

use crate::skymux_path;
use anyhow::{anyhow, Result};
use ring::rand::{SecureRandom, SystemRandom};
use std::future::Future;
use std::process::ExitStatus;
use std::time::Duration;
use tokio::process::Command;
use tokio::time::Instant;

/// Arguments for the supervised relay. The auth token is deliberately not among them: any
/// local user can read a process's arguments, so it travels in the environment instead.
fn build_relay_args(port: u16, allow_all_ports: bool, express_pages: bool) -> Vec<String> {
    let mut args = vec![
        "relay".to_string(),
        "--listen".to_string(),
        format!("0.0.0.0:{port}"),
    ];
    if allow_all_ports {
        args.push("--allow-all-ports".to_string());
    }
    if express_pages {
        args.push("--express-pages".to_string());
    }
    args
}

/// The words that `skymux relay` takes as "no" in the same variable.
fn is_off(value: &str) -> bool {
    let value = value.trim().to_ascii_lowercase();
    matches!(&*value, "" | "0" | "n" | "no" | "f" | "false" | "off")
}

/// A token for this run that nobody knows, so the website works and no device can connect.
fn unknown_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow!("the system gave no random numbers"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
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

pub async fn run(port: u16) -> Result<()> {
    let auth_token = std::env::var("SKYMUX_AUTH_TOKEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let token = match auth_token {
        Some(token) => token,
        None => {
            println!(
                "SKYMUX_AUTH_TOKEN is not set, so your devices can't connect. Add it in Secrets"
            );
            unknown_token()?
        }
    };
    skymux_relay::validate_auth_token(&token)?;
    let allow_all_ports = std::env::var("SKYMUX_ALLOW_ALL_PORTS")
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false);
    // On unless it is turned off, because people choose Express one page at a time.
    let express_pages = std::env::var("SKYMUX_EXPRESS_PAGES").map_or(true, |v| !is_off(&v));
    let args = build_relay_args(port, allow_all_ports, express_pages);
    println!("SkyMux WebSocket relay listening on 0.0.0.0:{port}");
    if express_pages {
        println!("It can read the pages that people open in Express, and no others");
    }
    if allow_all_ports {
        println!("Every port is allowed, and the log names devices and websites");
    }
    let exe = skymux_path()?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_args_allow_only_what_was_asked_for() {
        let default_args = build_relay_args(8080, false, false);
        assert!(!default_args.iter().any(|arg| arg.contains("token")));
        assert!(!default_args.contains(&"--allow-all-ports".to_string()));

        let opt_in_args = build_relay_args(8080, true, false);
        assert!(opt_in_args.contains(&"--allow-all-ports".to_string()));
        assert!(!opt_in_args.contains(&"--express-pages".to_string()));
        assert!(build_relay_args(8080, false, true).contains(&"--express-pages".to_string()));
    }

    #[test]
    fn express_is_off_for_every_word_that_the_relay_takes_as_no() {
        for word in ["", "0", "n", "no", "f", "False", " off "] {
            assert!(is_off(word), "{word:?}");
        }
        assert!(!is_off("true"));
    }

    /// Runs a relay that ends after so many seconds with these statuses. Returns when each began.
    #[cfg(unix)]
    async fn starts(runs: &[(u64, i32)]) -> (Vec<u64>, bool) {
        use std::os::unix::process::ExitStatusExt;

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

    #[cfg(unix)]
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
