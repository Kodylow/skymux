//! Talks to macOS's `networksetup`: checks what goes in, parses what comes out.

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::process::Command;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ProxyEndpointState {
    pub(crate) enabled: bool,
    pub(crate) server: String,
    pub(crate) port: u16,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct AutoProxyState {
    pub(super) enabled: bool,
    pub(super) url: String,
}

pub(super) fn validate_networksetup_service(service: &str) -> Result<()> {
    if service.is_empty() || service.len() > 128 {
        return Err(anyhow!(
            "invalid networksetup service name: must be 1..=128 bytes"
        ));
    }
    if service != service.trim() {
        return Err(anyhow!(
            "invalid networksetup service name: must not have leading or trailing whitespace"
        ));
    }
    if service.starts_with('-') {
        return Err(anyhow!(
            "invalid networksetup service name {service:?}: must not start with '-'"
        ));
    }
    if service.chars().any(char::is_control) {
        return Err(anyhow!(
            "invalid networksetup service name: must not contain control characters"
        ));
    }
    // Arguments never reach a shell, and people rename services ("Kody's Wi-Fi", "無線LAN"),
    // so allow any printable name apart from shell metacharacters.
    if service
        .chars()
        .any(|c| matches!(c, ';' | '|' | '&' | '$' | '`' | '<' | '>' | '"' | '\\'))
    {
        return Err(anyhow!(
            "invalid networksetup service name {service:?}: contains disallowed characters"
        ));
    }
    Ok(())
}

pub(super) fn validate_networksetup_host_or_bypass(value: &str, label: &str) -> Result<()> {
    if value.is_empty() || value.len() > 255 {
        return Err(anyhow!(
            "invalid networksetup {label}: must be 1..=255 bytes"
        ));
    }
    if value.starts_with('-') {
        return Err(anyhow!(
            "invalid networksetup {label} {value:?}: must not start with '-'"
        ));
    }
    if value.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(anyhow!(
            "invalid networksetup {label}: must not contain whitespace or control characters"
        ));
    }
    if !value.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(b, b'.' | b'-' | b'_' | b':' | b'/' | b'*' | b'[' | b']')
    }) {
        return Err(anyhow!(
            "invalid networksetup {label} {value:?}: contains disallowed characters"
        ));
    }
    Ok(())
}

/// SkyMux only ever points a Mac at its own PAC file on this machine.
pub(super) fn validate_pac_url(url: &str) -> Result<()> {
    let port = url
        .strip_prefix("http://127.0.0.1:")
        .and_then(|rest| rest.strip_suffix("/proxy.pac"))
        .and_then(|port| port.parse::<u16>().ok());
    match port {
        Some(p) if p != 0 => Ok(()),
        _ => Err(anyhow!(
            "invalid --pac-url {url:?}: expected http://127.0.0.1:PORT/proxy.pac"
        )),
    }
}

pub(super) fn is_restorable_url(url: &str) -> bool {
    !url.is_empty()
        && url.len() <= 2048
        && !url.starts_with('-')
        && !url.chars().any(|c| c.is_control() || c == ' ')
}

pub(super) fn parse_networksetup_proxy(output: &str) -> ProxyEndpointState {
    let mut enabled = false;
    let mut server = String::new();
    let mut port = 0u16;
    for line in output.lines() {
        if let Some((k, v)) = line.split_once(':') {
            let v = v.trim();
            match k.trim() {
                "Enabled" => enabled = v.eq_ignore_ascii_case("yes"),
                "Server" => server = v.to_string(),
                "Port" => port = v.parse().unwrap_or(0),
                _ => {}
            }
        }
    }
    ProxyEndpointState {
        enabled,
        server,
        port,
    }
}

pub(super) fn needs_password(output: &str) -> bool {
    output.lines().any(|line| {
        line.split_once(':').is_some_and(|(k, v)| {
            k.trim() == "Authenticated Proxy Enabled" && matches!(v.trim(), "1" | "Yes")
        })
    })
}

pub(super) fn parse_auto_proxy(output: &str) -> AutoProxyState {
    let mut state = AutoProxyState::default();
    for line in output.lines() {
        if let Some((k, v)) = line.split_once(':') {
            match k.trim() {
                "URL" if v.trim() != "(null)" => state.url = v.trim().to_string(),
                "Enabled" => state.enabled = v.trim().eq_ignore_ascii_case("yes"),
                _ => {}
            }
        }
    }
    state
}

pub(super) fn parse_bypass_domains(output: &str) -> Vec<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("There aren't any"))
        .map(String::from)
        .collect()
}

/// `(service, hardware port, device)` for every enabled service, in priority order.
pub(super) fn parse_service_order(output: &str) -> Vec<(String, String, String)> {
    let mut services = Vec::new();
    let mut name: Option<String> = None;
    for line in output.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("(Hardware Port: ") {
            let detail = rest.strip_suffix(')').unwrap_or(rest);
            if let (Some(name), Some((port, device))) =
                (name.take(), detail.rsplit_once(", Device: "))
            {
                services.push((name, port.to_string(), device.to_string()));
            }
        } else if let Some((index, rest)) = line.strip_prefix('(').and_then(|l| l.split_once(')')) {
            // Disabled services are listed as "(*) Name".
            name = index
                .chars()
                .all(|c| c.is_ascii_digit())
                .then(|| rest.trim().to_string());
        }
    }
    services
}

pub(super) fn parse_default_interface(output: &str) -> Option<String> {
    output
        .lines()
        .find_map(|l| l.trim().strip_prefix("interface:"))
        .map(|v| v.trim().to_string())
}

/// The two system tools this module drives, so tests can stand in for a Mac.
pub(super) trait MacNetwork {
    fn networksetup(&self, args: &[&str]) -> Result<String>;
    fn default_route(&self) -> Result<String>;
}

pub(super) struct SystemNetwork;

pub(super) fn run_tool(program: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("cannot run {program}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    if !out.status.success() {
        // networksetup reports most errors on stdout.
        let stderr = String::from_utf8_lossy(&out.stderr);
        let detail = [stderr.trim(), stdout.trim()]
            .into_iter()
            .find(|text| !text.is_empty())
            .unwrap_or("no details")
            .to_string();
        return Err(anyhow!("{program} {args:?} failed: {detail}"));
    }
    Ok(stdout)
}

impl MacNetwork for SystemNetwork {
    fn networksetup(&self, args: &[&str]) -> Result<String> {
        run_tool("/usr/sbin/networksetup", args)
    }

    fn default_route(&self) -> Result<String> {
        run_tool("/sbin/route", &["-n", "get", "default"])
    }
}

/// `networksetup` verbs for one of the three fixed-proxy slots.
pub(super) struct Slot {
    pub(super) get: &'static str,
    pub(super) set: &'static str,
    pub(super) set_state: &'static str,
}

pub(super) const SOCKS: Slot = Slot {
    get: "-getsocksfirewallproxy",
    set: "-setsocksfirewallproxy",
    set_state: "-setsocksfirewallproxystate",
};
pub(super) const WEB: Slot = Slot {
    get: "-getwebproxy",
    set: "-setwebproxy",
    set_state: "-setwebproxystate",
};
pub(super) const SECURE_WEB: Slot = Slot {
    get: "-getsecurewebproxy",
    set: "-setsecurewebproxy",
    set_state: "-setsecurewebproxystate",
};
