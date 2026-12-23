//! `skymux connect --window`: a browser window whose encryption ends in SkyMux on this computer.

use crate::saved;
use anyhow::{Context, Result};
use skymux_client::WindowAccess;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::process::{Child, Command};

/// Browsers that accept one more key for a single window. All are built on Chromium.
#[cfg(target_os = "macos")]
const BROWSERS: [&str; 4] = [
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
    "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
    "/Applications/Chromium.app/Contents/MacOS/Chromium",
];
#[cfg(not(target_os = "macos"))]
const BROWSERS: [&str; 6] = [
    "google-chrome",
    "google-chrome-stable",
    "microsoft-edge",
    "brave-browser",
    "chromium",
    "chromium-browser",
];

fn installed() -> Option<PathBuf> {
    let folders: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();
    BROWSERS.iter().find_map(|name| {
        // A full path stays as it is when joined.
        let mut places = folders.iter().map(|folder| folder.join(name));
        places.find(|path| path.is_file())
    })
}

/// The window closes when this is dropped, because nothing would load in it any more.
pub(crate) struct BrowserWindow {
    _browser: Child,
}

impl BrowserWindow {
    pub(crate) fn open(access: &WindowAccess, browser: Option<&Path>) -> Result<Self> {
        let browser = browser.map(Path::to_path_buf).or_else(installed);
        let browser = browser.context(
            "the SkyMux window needs Google Chrome, Microsoft Edge, Brave or Chromium. If you have \
             one, say where with --window-browser",
        )?;
        // Apart from the person's own browser, which must not trust this key.
        let profile = saved::folder()?.join("window");
        std::fs::create_dir_all(&profile)
            .with_context(|| format!("can't create {}", profile.display()))?;
        let browser = Command::new(&browser)
            .args(arguments(access, &profile))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("can't open {}", browser.display()))?;
        Ok(Self { _browser: browser })
    }
}

fn arguments(access: &WindowAccess, profile: &Path) -> Vec<String> {
    vec![
        format!("--user-data-dir={}", profile.display()),
        format!("--proxy-server=http://{}", access.proxy),
        format!("--ignore-certificate-errors-spki-list={}", access.key_hash),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        "--new-window".to_string(),
        "about:blank".to_string(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_browser_trusts_one_key_and_keeps_its_own_profile() {
        let access = WindowAccess {
            proxy: "127.0.0.1:4000".parse().unwrap(),
            key_hash: "abc=".to_string(),
        };
        let arguments = arguments(&access, Path::new("/p"));
        for expected in [
            "--user-data-dir=/p",
            "--proxy-server=http://127.0.0.1:4000",
            "--ignore-certificate-errors-spki-list=abc=",
        ] {
            assert!(arguments.iter().any(|a| a == expected), "{expected}");
        }
        // This one would accept every key.
        assert!(!arguments.iter().any(|a| a == "--ignore-certificate-errors"));
    }
}
