//! What the running program tells `status`, in a small file that disappears at a restart.

use crate::control::Limits;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const FILE: &str = "/var/run/skymux-home.json";
/// The file is written every two seconds.
const STALE: u64 = 15;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct State {
    pub written_at: u64,
    pub started_at: u64,
    pub interface: String,
    /// Whether other devices' traffic passes through this machine.
    pub router: bool,
    pub down_mbps: Option<f64>,
    pub up_mbps: Option<f64>,
    /// Milliseconds that waiting in line adds now. None if nothing answers.
    pub added_ms: Option<f64>,
    /// The most it added before SkyMux knew the line's speed.
    pub worst_before_ms: Option<f64>,
}

impl State {
    pub fn set_limits(&mut self, limits: Limits) {
        let mbps = |rate: Option<f64>| rate.map(|r| (r * 8.0 / 1e5).round() / 10.0);
        (self.down_mbps, self.up_mbps) = (mbps(limits.down), mbps(limits.up));
    }

    pub fn save(&mut self) {
        self.written_at = unix_time();
        let new = format!("{FILE}.new");
        // Status is a convenience. Failing to write it must not stop the work.
        if let Ok(text) = serde_json::to_string(self) {
            if std::fs::write(&new, text).is_ok() {
                let _ = std::fs::rename(&new, FILE);
            }
        }
    }

    pub fn load() -> Option<Self> {
        let state: Self = serde_json::from_str(&std::fs::read_to_string(FILE).ok()?).ok()?;
        (unix_time().saturating_sub(state.written_at) < STALE).then_some(state)
    }

    pub fn clear() {
        let _ = std::fs::remove_file(FILE);
    }

    fn lines(&self, now: u64) -> Vec<String> {
        let mut lines = vec![format!(
            "On for {}, on {}",
            duration(now.saturating_sub(self.started_at)),
            self.interface
        )];
        let speed = |mbps: Option<f64>| match mbps {
            Some(v) => format!("{v} Mbps"),
            None => "no limit needed so far".to_string(),
        };
        lines.push(format!("Download  {}", speed(self.down_mbps)));
        lines.push(format!("Upload    {}", speed(self.up_mbps)));
        lines.push(match self.added_ms {
            Some(ms) => format!("Waiting   {ms:.0} ms"),
            None => {
                "Waiting   unknown: nothing answers pings, so the speed can't be adjusted. Try --ping \
                 with other addresses"
                    .to_string()
            }
        });
        if let Some(ms) = self.worst_before_ms {
            lines.push(format!(
                "Before SkyMux knew this line's speed, waiting rose to {ms:.0} ms."
            ));
        }
        if !self.router {
            lines.push(
                "Only this computer's own traffic passes through here, so other devices can still \
                 fill the line."
                    .to_string(),
            );
        }
        lines
    }
}

pub fn unix_time() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs()
}

fn duration(seconds: u64) -> String {
    match seconds {
        0..=119 => format!("{seconds} seconds"),
        120..=7199 => format!("{} minutes", seconds / 60),
        7200..=172_799 => format!("{} hours", seconds / 3600),
        _ => format!("{} days", seconds / 86_400),
    }
}

pub fn print() -> Result<()> {
    let state = State::load().context("skymux-home is off. Turn it on with `skymux-home on`")?;
    println!("{}", state.lines(unix_time()).join("\n"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_says_what_a_person_needs() {
        let mut state = State {
            started_at: 1000,
            interface: "wan".into(),
            router: true,
            added_ms: Some(3.2),
            worst_before_ms: Some(812.4),
            ..State::default()
        };
        state.set_limits(Limits {
            down: None,
            up: Some(2_412_000.0),
        });
        assert_eq!(
            state.lines(1000 + 7300),
            [
                "On for 2 hours, on wan",
                "Download  no limit needed so far",
                "Upload    19.3 Mbps",
                "Waiting   3 ms",
                "Before SkyMux knew this line's speed, waiting rose to 812 ms.",
            ]
        );
    }
}
