//! Environment variables for the tool that `skymux run` starts.

use std::ffi::OsString;

/// Addresses on this computer and its network, which a relay can't reach.
const NOT_THROUGH: &str = "localhost,127.0.0.1,::1,10.0.0.0/8,172.16.0.0/12,192.168.0.0/16,.local";

/// What the tool gets to know.
pub(super) type Settings = Vec<(&'static str, OsString)>;

pub(super) fn proxy_settings(proxy: &str) -> Settings {
    let url = format!("http://{proxy}");
    let mut not_through = NOT_THROUGH.to_string();
    if let Some(own) = ["no_proxy", "NO_PROXY"]
        .iter()
        .find_map(|k| std::env::var(k).ok())
    {
        not_through = format!("{own},{not_through}");
    }
    let mut settings = Settings::new();
    // Tools disagree about the capitals.
    for name in ["https_proxy", "HTTPS_PROXY", "http_proxy", "HTTP_PROXY"] {
        settings.push((name, url.clone().into()));
    }
    for name in ["no_proxy", "NO_PROXY", "npm_config_noproxy"] {
        settings.push((name, not_through.clone().into()));
    }
    settings
}
