//! `skymux connect --whole-mac`: the Mac's proxy setting lasts exactly as long as SkyMux runs.

use crate::macos_proxy::turn_on_pac;
use anyhow::{Context, Result};
use std::process::{Child, Command, Stdio};

/// While this lives, the Mac sends its traffic through SkyMux. Dropping it restores the settings.
pub(crate) struct WholeMac {
    _guard: Guard,
    pub(crate) service: String,
}

impl WholeMac {
    pub(crate) fn turn_on(pac_url: &str) -> Result<Self> {
        let exe = std::env::current_exe().context("can't find the skymux program")?;
        let mut guard = Command::new(exe);
        guard.args(["macos-proxy", "guard"]);
        // Started before the first change, so even a kill in between is undone.
        let guard = Guard::start(guard)?;
        let service = turn_on_pac(pac_url)?;
        Ok(Self {
            _guard: guard,
            service,
        })
    }
}

/// A helper process that cleans up once its input closes. The system closes it however SkyMux
/// ends, including a closed terminal or `kill -9`.
struct Guard(Child);

impl Guard {
    fn start(mut command: Command) -> Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Ctrl-C reaches the terminal's whole process group and must not stop the helper.
            command.process_group(0);
        }
        command
            .stdin(Stdio::piped())
            .spawn()
            .map(Self)
            .context("can't start the helper that restores your proxy settings")
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let _ = self.0.wait();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn dropping_the_guard_waits_for_its_cleanup() {
        let done = std::env::temp_dir().join(format!("skymux-guard-{}", std::process::id()));
        let _ = std::fs::remove_file(&done);
        let mut command = Command::new("sh");
        command
            .args(["-c", "cat; sleep 0.1; touch \"$0\""])
            .arg(&done);
        let guard = Guard::start(command).unwrap();
        assert!(!done.exists());
        drop(guard);
        assert!(done.exists());
        std::fs::remove_file(&done).unwrap();
    }
}
