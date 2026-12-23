use crate::args::MacosProxyAction;
use crate::private_file::write_private_file;
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Command;

const DEFAULT_SOCKS_PORT: u16 = 1080;
const DEFAULT_HTTP_PORT: u16 = 8080;
const FALLBACK_SERVICE: &str = "Wi-Fi";
const BYPASS_DOMAINS: [&str; 4] = ["127.0.0.1", "localhost", "*.local", "169.254/16"];

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProxyEndpointState {
    pub enabled: bool,
    pub server: String,
    pub port: u16,
}

/// What one network service looked like before SkyMux touched it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MacosProxySnapshot {
    pub service: String,
    pub socks: ProxyEndpointState,
    pub web: ProxyEndpointState,
    pub secure_web: ProxyEndpointState,
    pub bypass_domains: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct AutoProxyState {
    enabled: bool,
    url: String,
}

/// What SkyMux set on a service. `off` only undoes settings that still match this.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Applied {
    Pac {
        url: String,
    },
    Manual {
        socks_port: u16,
        http_port: u16,
        bypass_domains: Vec<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct SavedService {
    before: MacosProxySnapshot,
    #[serde(default)]
    auto_proxy_before: AutoProxyState,
    applied: Applied,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct SnapshotFile {
    services: Vec<SavedService>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum AnySnapshot {
    Current(SnapshotFile),
    /// Written by 0.6.x: one service, always the default ports.
    Legacy(MacosProxySnapshot),
}

pub(crate) fn write_macos_proxy_snapshot<T: Serialize>(path: &Path, snap: &T) -> Result<()> {
    let json = serde_json::to_string_pretty(snap)?;
    write_private_file(path, json.as_bytes())
}

fn read_snapshot(path: &Path) -> Result<SnapshotFile> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(SnapshotFile::default()),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let parsed = serde_json::from_str(&raw)
        .with_context(|| format!("cannot read saved proxy settings in {}", path.display()))?;
    Ok(match parsed {
        AnySnapshot::Current(file) => file,
        AnySnapshot::Legacy(before) => SnapshotFile {
            services: vec![SavedService {
                before,
                auto_proxy_before: AutoProxyState::default(),
                applied: Applied::Manual {
                    socks_port: DEFAULT_SOCKS_PORT,
                    http_port: DEFAULT_HTTP_PORT,
                    bypass_domains: BYPASS_DOMAINS.map(String::from).to_vec(),
                },
            }],
        },
    })
}

fn store_snapshot(path: &Path, file: &SnapshotFile) -> Result<()> {
    if file.services.is_empty() {
        return match fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        };
    }
    write_macos_proxy_snapshot(path, file)
}

fn validate_networksetup_service(service: &str) -> Result<()> {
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

fn validate_networksetup_host_or_bypass(value: &str, label: &str) -> Result<()> {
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
fn validate_pac_url(url: &str) -> Result<()> {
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

fn is_restorable_url(url: &str) -> bool {
    !url.is_empty()
        && url.len() <= 2048
        && !url.starts_with('-')
        && !url.chars().any(|c| c.is_control() || c == ' ')
}

fn default_snapshot_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(home).join(".config/skymux/proxy-snapshot.json")
}

fn parse_networksetup_proxy(output: &str) -> ProxyEndpointState {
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

fn needs_password(output: &str) -> bool {
    output.lines().any(|line| {
        line.split_once(':').is_some_and(|(k, v)| {
            k.trim() == "Authenticated Proxy Enabled" && matches!(v.trim(), "1" | "Yes")
        })
    })
}

fn parse_auto_proxy(output: &str) -> AutoProxyState {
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

fn parse_bypass_domains(output: &str) -> Vec<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("There aren't any"))
        .map(String::from)
        .collect()
}

/// `(service, hardware port, device)` for every enabled service, in priority order.
fn parse_service_order(output: &str) -> Vec<(String, String, String)> {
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

fn parse_default_interface(output: &str) -> Option<String> {
    output
        .lines()
        .find_map(|l| l.trim().strip_prefix("interface:"))
        .map(|v| v.trim().to_string())
}

/// The two system tools this module drives, so tests can stand in for a Mac.
trait MacNetwork {
    fn networksetup(&self, args: &[&str]) -> Result<String>;
    fn default_route(&self) -> Result<String>;
}

struct SystemNetwork;

fn run_tool(program: &str, args: &[&str]) -> Result<String> {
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
struct Slot {
    get: &'static str,
    set: &'static str,
    set_state: &'static str,
}

const SOCKS: Slot = Slot {
    get: "-getsocksfirewallproxy",
    set: "-setsocksfirewallproxy",
    set_state: "-setsocksfirewallproxystate",
};
const WEB: Slot = Slot {
    get: "-getwebproxy",
    set: "-setwebproxy",
    set_state: "-setwebproxystate",
};
const SECURE_WEB: Slot = Slot {
    get: "-getsecurewebproxy",
    set: "-setsecurewebproxy",
    set_state: "-setsecurewebproxystate",
};

struct ProxyManager<'a> {
    net: &'a dyn MacNetwork,
    snapshot_path: PathBuf,
}

impl ProxyManager<'_> {
    /// The service traffic really uses, so Ethernet, tethering and renamed Wi-Fi all work.
    fn active_service(&self) -> String {
        let services = self
            .net
            .networksetup(&["-listnetworkserviceorder"])
            .map(|out| parse_service_order(&out))
            .unwrap_or_default();
        let device = self
            .net
            .default_route()
            .ok()
            .and_then(|out| parse_default_interface(&out));
        services
            .iter()
            .find(|(_, _, dev)| Some(dev) == device.as_ref())
            .or_else(|| services.iter().find(|(_, port, _)| port == "Wi-Fi"))
            .map_or_else(|| FALLBACK_SERVICE.to_string(), |(name, _, _)| name.clone())
    }

    fn endpoint(&self, slot: &Slot, service: &str) -> Result<ProxyEndpointState> {
        Ok(parse_networksetup_proxy(
            &self.net.networksetup(&[slot.get, service])?,
        ))
    }

    fn auto_proxy(&self, service: &str) -> Result<AutoProxyState> {
        Ok(parse_auto_proxy(
            &self.net.networksetup(&["-getautoproxyurl", service])?,
        ))
    }

    fn bypass_domains(&self, service: &str) -> Result<Vec<String>> {
        Ok(parse_bypass_domains(
            &self
                .net
                .networksetup(&["-getproxybypassdomains", service])?,
        ))
    }

    fn set_bypass_domains(&self, service: &str, domains: &[String]) -> Result<()> {
        let mut args = vec!["-setproxybypassdomains", service];
        if domains.is_empty() {
            args.push("Empty");
        }
        args.extend(domains.iter().map(String::as_str));
        self.net.networksetup(&args).map(drop)
    }

    fn save(&self, service: &str, applied: Applied) -> Result<SavedService> {
        let ours = |state: ProxyEndpointState, port: u16| {
            // Never record SkyMux itself as "what was there before": restoring it would
            // point the Mac at a proxy that is no longer running.
            if is_ours(&state, port) {
                ProxyEndpointState::default()
            } else {
                state
            }
        };
        let (socks_port, http_port) = match applied {
            Applied::Manual {
                socks_port,
                http_port,
                ..
            } => (socks_port, http_port),
            Applied::Pac { .. } => (DEFAULT_SOCKS_PORT, DEFAULT_HTTP_PORT),
        };
        let mut auto_proxy_before = self.auto_proxy(service)?;
        if validate_pac_url(&auto_proxy_before.url).is_ok() {
            auto_proxy_before = AutoProxyState::default();
        }
        Ok(SavedService {
            before: MacosProxySnapshot {
                service: service.to_string(),
                socks: ours(self.endpoint(&SOCKS, service)?, socks_port),
                web: ours(self.endpoint(&WEB, service)?, http_port),
                secure_web: ours(self.endpoint(&SECURE_WEB, service)?, http_port),
                bypass_domains: self.bypass_domains(service)?,
            },
            auto_proxy_before,
            applied,
        })
    }

    fn turn_on(
        &self,
        service: &str,
        ports: (u16, u16),
        relay_host: Option<String>,
        pac_url: Option<String>,
    ) -> Result<()> {
        let saved = read_snapshot(&self.snapshot_path)?.services;
        let saved = saved.iter().find(|s| s.before.service == service);

        // Apps call `on` again after every network change, so doing it twice is a no-op.
        if let (Some(url), Some(saved)) = (&pac_url, saved) {
            let current = self.auto_proxy(service)?;
            if saved.applied == (Applied::Pac { url: url.clone() })
                && current.enabled
                && current.url == *url
            {
                return Ok(());
            }
        }

        // A leftover from a crash describes an older session. Undo it first, so the new
        // snapshot records the person's own settings and nothing of ours.
        if saved.is_some() {
            self.turn_off(Some(service))?;
        }

        let applied = match pac_url {
            Some(url) => Applied::Pac { url },
            None => {
                for slot in [&SOCKS, &WEB, &SECURE_WEB] {
                    let current = self.net.networksetup(&[slot.get, service])?;
                    if parse_networksetup_proxy(&current).enabled && needs_password(&current) {
                        return Err(anyhow!(
                            "{service} already uses a proxy with a password, which macOS cannot hand back; use --pac-url instead"
                        ));
                    }
                }
                let mut bypass_domains = self.bypass_domains(service)?;
                let extra = BYPASS_DOMAINS
                    .map(String::from)
                    .into_iter()
                    .chain(relay_host);
                for domain in extra {
                    if !bypass_domains.contains(&domain) {
                        bypass_domains.push(domain);
                    }
                }
                Applied::Manual {
                    socks_port: ports.0,
                    http_port: ports.1,
                    bypass_domains,
                }
            }
        };

        // Saved before the first change: a crash at any later point can be undone.
        let saved = self.save(service, applied)?;
        let mut file = read_snapshot(&self.snapshot_path)?;
        file.services.push(saved.clone());
        store_snapshot(&self.snapshot_path, &file)?;

        if let Err(e) = self.apply(service, &saved.applied) {
            let undone = self.turn_off(Some(service));
            let note = match undone {
                Ok(_) => "your previous settings were put back".to_string(),
                Err(undo) => format!("putting your settings back also failed: {undo:#}"),
            };
            return Err(e.context(format!("could not change {service}; {note}")));
        }
        Ok(())
    }

    fn apply(&self, service: &str, applied: &Applied) -> Result<()> {
        match applied {
            Applied::Pac { url } => {
                self.net.networksetup(&["-setautoproxyurl", service, url])?;
                self.net
                    .networksetup(&["-setautoproxystate", service, "on"])?;
            }
            Applied::Manual {
                socks_port,
                http_port,
                bypass_domains,
            } => {
                self.set_bypass_domains(service, bypass_domains)?;
                for (slot, port) in [
                    (&SOCKS, socks_port),
                    (&WEB, http_port),
                    (&SECURE_WEB, http_port),
                ] {
                    let port = port.to_string();
                    self.net
                        .networksetup(&[slot.set, service, "127.0.0.1", &port])?;
                    self.net.networksetup(&[slot.set_state, service, "on"])?;
                }
            }
        }
        Ok(())
    }

    /// Restores every saved service, or just one. One failure never stops the others, and
    /// whatever could not be restored stays saved so the next `off` can finish.
    /// Returns the services that were restored.
    fn turn_off(&self, only: Option<&str>) -> Result<Vec<String>> {
        let file = read_snapshot(&self.snapshot_path)?;
        let mut remaining = SnapshotFile::default();
        let mut restored = Vec::new();
        let mut errors = Vec::new();
        for saved in file.services {
            let service = saved.before.service.clone();
            if only.is_some_and(|name| name != service) {
                remaining.services.push(saved);
                continue;
            }
            match self.restore(&saved) {
                Ok(()) => restored.push(service),
                Err(_) if self.service_is_gone(&service) => {}
                Err(e) => {
                    errors.push(format!("{service}: {e:#}"));
                    remaining.services.push(saved);
                }
            }
        }
        store_snapshot(&self.snapshot_path, &remaining)?;
        if errors.is_empty() {
            Ok(restored)
        } else {
            Err(anyhow!(
                "could not restore proxy settings ({}); run `skymux macos-proxy off` again, or open System Settings > Network > Proxies",
                errors.join("; ")
            ))
        }
    }

    fn service_is_gone(&self, service: &str) -> bool {
        self.net
            .networksetup(&["-listallnetworkservices"])
            .is_ok_and(|out| {
                !out.lines()
                    .any(|line| line.strip_prefix('*').unwrap_or(line).trim() == service)
            })
    }

    fn restore(&self, saved: &SavedService) -> Result<()> {
        let before = &saved.before;
        let service = before.service.as_str();
        validate_networksetup_service(service)?;
        match &saved.applied {
            Applied::Pac { url } => {
                // Changed by the person since: leave their choice alone.
                if self.auto_proxy(service)?.url != *url {
                    return Ok(());
                }
                self.net
                    .networksetup(&["-setautoproxystate", service, "off"])?;
                let previous = &saved.auto_proxy_before;
                if is_restorable_url(&previous.url) {
                    self.net
                        .networksetup(&["-setautoproxyurl", service, &previous.url])?;
                    let state = if previous.enabled { "on" } else { "off" };
                    self.net
                        .networksetup(&["-setautoproxystate", service, state])?;
                }
            }
            Applied::Manual {
                socks_port,
                http_port,
                bypass_domains,
            } => {
                let slots = [
                    (&SOCKS, *socks_port, &before.socks),
                    (&WEB, *http_port, &before.web),
                    (&SECURE_WEB, *http_port, &before.secure_web),
                ];
                // Switch every dead proxy off before anything that could fail, because
                // that alone brings the internet back.
                let mut ours = Vec::new();
                let mut first_error = None;
                for (slot, port, previous) in slots {
                    let result = self.endpoint(slot, service).and_then(|current| {
                        if is_ours(&current, port) {
                            self.net.networksetup(&[slot.set_state, service, "off"])?;
                            ours.push((slot, previous));
                        }
                        Ok(())
                    });
                    if let Err(e) = result {
                        first_error.get_or_insert(e);
                    }
                }
                if let Some(e) = first_error {
                    return Err(e);
                }
                for (slot, previous) in ours {
                    if validate_networksetup_host_or_bypass(&previous.server, "server").is_err() {
                        continue;
                    }
                    let port = previous.port.to_string();
                    self.net
                        .networksetup(&[slot.set, service, &previous.server, &port])?;
                    let state = if previous.enabled { "on" } else { "off" };
                    self.net.networksetup(&[slot.set_state, service, state])?;
                }
                if self.bypass_domains(service)? == *bypass_domains {
                    // An entry SkyMux would not pass on is dropped rather than left to
                    // block the whole restore.
                    let previous: Vec<String> = before
                        .bypass_domains
                        .iter()
                        .filter(|d| validate_networksetup_host_or_bypass(d, "bypass").is_ok())
                        .cloned()
                        .collect();
                    self.set_bypass_domains(service, &previous)?;
                }
            }
        }
        Ok(())
    }
}

fn is_ours(state: &ProxyEndpointState, port: u16) -> bool {
    state.server == "127.0.0.1" && state.port == port
}

fn validate_macos_proxy_action(action: &MacosProxyAction) -> Result<()> {
    let service = match action {
        MacosProxyAction::On {
            service,
            relay_host,
            pac_url,
            ..
        } => {
            if let Some(host) = relay_host {
                validate_networksetup_host_or_bypass(host, "relay_host")?;
            }
            if let Some(url) = pac_url {
                validate_pac_url(url)?;
            }
            service
        }
        MacosProxyAction::Off { service, .. } | MacosProxyAction::Status { service, .. } => service,
        MacosProxyAction::Guard { .. } => &None,
    };
    service
        .as_deref()
        .map_or(Ok(()), validate_networksetup_service)
}

pub(crate) fn handle_macos_proxy(action: MacosProxyAction) -> Result<()> {
    // Always validate arguments against flag/control-character injection regardless of OS.
    validate_macos_proxy_action(&action)?;
    if !cfg!(target_os = "macos") {
        return Err(anyhow!("macos-proxy only works on macOS"));
    }
    let manager = |snapshot_file: Option<PathBuf>| ProxyManager {
        net: &SystemNetwork,
        snapshot_path: snapshot_file.unwrap_or_else(default_snapshot_path),
    };
    match action {
        MacosProxyAction::On {
            service,
            socks_port,
            http_port,
            relay_host,
            pac_url,
            snapshot_file,
        } => {
            let manager = manager(snapshot_file);
            let service = service.unwrap_or_else(|| manager.active_service());
            validate_networksetup_service(&service)?;
            manager.turn_on(&service, (socks_port, http_port), relay_host, pac_url)?;
            println!("SkyMux is now the proxy for {service}. Undo with: skymux macos-proxy off");
        }
        MacosProxyAction::Off {
            service,
            snapshot_file,
        } => report_restored(&manager(snapshot_file).turn_off(service.as_deref())?),
        MacosProxyAction::Guard {
            stop_pid,
            snapshot_file,
        } => {
            // EOF arrives when the parent exits for any reason, including SIGKILL.
            let mut sink = [0u8; 64];
            let mut stdin = std::io::stdin().lock();
            while !matches!(stdin.read(&mut sink), Ok(0) | Err(_)) {}
            let restored = manager(snapshot_file).turn_off(None);
            if let Some(pid) = stop_pid.filter(|pid| *pid > 1) {
                // Fails harmlessly when the process has already gone.
                let _ = run_tool("/bin/kill", &["-TERM", &pid.to_string()]);
            }
            report_restored(&restored?);
        }
        MacosProxyAction::Status {
            service,
            snapshot_file,
        } => {
            let manager = manager(snapshot_file);
            let service = service.unwrap_or_else(|| manager.active_service());
            println!(
                "Snapshot present: {} ({})",
                manager.snapshot_path.exists(),
                manager.snapshot_path.display()
            );
            println!("Service: {service}");
            for (label, verb) in [
                ("SOCKS", SOCKS.get),
                ("HTTP", WEB.get),
                ("HTTPS", SECURE_WEB.get),
                ("Automatic (PAC)", "-getautoproxyurl"),
            ] {
                println!("{label}:\n{}", manager.net.networksetup(&[verb, &service])?);
            }
        }
    }
    Ok(())
}

fn report_restored(services: &[String]) {
    if services.is_empty() {
        println!("Nothing to restore: SkyMux has no saved proxy settings.");
    } else {
        println!("Restored proxy settings on {}.", services.join(", "));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    const PAC: &str = "http://127.0.0.1:19840/proxy.pac";

    #[derive(Clone, Default, Debug, PartialEq)]
    struct Service {
        slots: BTreeMap<&'static str, ProxyEndpointState>,
        auto_proxy: AutoProxyState,
        bypass: Vec<String>,
    }

    /// An in-memory Mac that answers `networksetup` in its real output format.
    struct FakeMac {
        services: RefCell<BTreeMap<String, Service>>,
        device: &'static str,
        fail_on: RefCell<Option<&'static str>>,
    }

    impl FakeMac {
        fn new() -> Self {
            let names = ["Wi-Fi", "USB 10/100/1000 LAN"];
            Self {
                services: RefCell::new(names.map(|n| (n.to_string(), Service::default())).into()),
                device: "en0",
                fail_on: RefCell::new(None),
            }
        }

        fn edit(&self, service: &str, change: impl FnOnce(&mut Service)) {
            change(self.services.borrow_mut().get_mut(service).unwrap());
        }

        fn state(&self, service: &str) -> Service {
            self.services.borrow()[service].clone()
        }

        /// True when nothing on this service points at SkyMux.
        fn is_clean(&self, service: &str) -> bool {
            let s = self.state(service);
            let slots_clean = s
                .slots
                .values()
                .all(|p| !(p.enabled && p.server == "127.0.0.1"));
            slots_clean && !(s.auto_proxy.enabled && s.auto_proxy.url == PAC)
        }
    }

    fn slot_key(verb: &str) -> &'static str {
        match verb {
            v if v.contains("socks") => "socks",
            v if v.contains("secureweb") => "secure",
            _ => "web",
        }
    }

    impl MacNetwork for FakeMac {
        fn networksetup(&self, args: &[&str]) -> Result<String> {
            if *self.fail_on.borrow() == Some(args[0]) {
                return Err(anyhow!("injected failure in {}", args[0]));
            }
            if args[0] == "-listnetworkserviceorder" {
                return Ok("An asterisk (*) denotes that a network service is disabled.\n\
                    (1) USB 10/100/1000 LAN\n(Hardware Port: USB 10/100/1000 LAN, Device: en7)\n\n\
                    (*) Thunderbolt Bridge\n(Hardware Port: Thunderbolt Bridge, Device: bridge0)\n\n\
                    (2) Wi-Fi\n(Hardware Port: Wi-Fi, Device: en0)\n"
                    .to_string());
            }
            let mut services = self.services.borrow_mut();
            if args[0] == "-listallnetworkservices" {
                let names: Vec<_> = services.keys().cloned().collect();
                return Ok(format!("An asterisk (*) denotes…\n{}\n", names.join("\n")));
            }
            let service = services
                .get_mut(args[1])
                .ok_or_else(|| anyhow!("{} is not a recognized network service.", args[1]))?;
            let yes = |b: bool| if b { "Yes" } else { "No" };
            Ok(match args[0] {
                "-getautoproxyurl" => {
                    let auto = &service.auto_proxy;
                    let url = if auto.url.is_empty() {
                        "(null)"
                    } else {
                        &auto.url
                    };
                    format!("URL: {url}\nEnabled: {}\n", yes(auto.enabled))
                }
                "-setautoproxyurl" => {
                    service.auto_proxy = AutoProxyState {
                        enabled: true,
                        url: args[2].to_string(),
                    };
                    String::new()
                }
                "-setautoproxystate" => {
                    service.auto_proxy.enabled = args[2] == "on";
                    String::new()
                }
                "-getproxybypassdomains" if service.bypass.is_empty() => {
                    "There aren't any bypass domains set on this service.\n".to_string()
                }
                "-getproxybypassdomains" => service.bypass.join("\n"),
                "-setproxybypassdomains" => {
                    let domains = args[2..].iter().filter(|d| **d != "Empty");
                    service.bypass = domains.map(|d| d.to_string()).collect();
                    String::new()
                }
                verb if verb.starts_with("-get") => {
                    let p = service.slots.entry(slot_key(verb)).or_default();
                    format!(
                        "Enabled: {}\nServer: {}\nPort: {}\nAuthenticated Proxy Enabled: 0\n",
                        yes(p.enabled),
                        p.server,
                        p.port
                    )
                }
                verb if verb.ends_with("state") => {
                    service.slots.entry(slot_key(verb)).or_default().enabled = args[2] == "on";
                    String::new()
                }
                verb => {
                    let state = ProxyEndpointState {
                        enabled: true,
                        server: args[2].to_string(),
                        port: args[3].parse()?,
                    };
                    service.slots.insert(slot_key(verb), state);
                    String::new()
                }
            })
        }

        fn default_route(&self) -> Result<String> {
            Ok(format!(
                "   route to: default\n  interface: {}\n",
                self.device
            ))
        }
    }

    fn corporate_proxy() -> ProxyEndpointState {
        ProxyEndpointState {
            enabled: true,
            server: "proxy.corp.internal".to_string(),
            port: 3128,
        }
    }

    fn with_manager<T>(name: &str, mac: &FakeMac, run: impl FnOnce(&ProxyManager) -> T) -> T {
        let dir = std::env::temp_dir().join(format!("skymux-proxy-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let out = run(&ProxyManager {
            net: mac,
            snapshot_path: dir.join("snapshot.json"),
        });
        let _ = fs::remove_dir_all(&dir);
        out
    }

    const PORTS: (u16, u16) = (DEFAULT_SOCKS_PORT, DEFAULT_HTTP_PORT);

    #[test]
    fn pac_round_trip_restores_a_company_pac_file() {
        let mac = FakeMac::new();
        mac.edit("Wi-Fi", |s| {
            s.auto_proxy = AutoProxyState {
                enabled: true,
                url: "http://wpad.corp.example/proxy.pac?site=1&v=2".to_string(),
            };
        });
        let before = mac.state("Wi-Fi");
        with_manager("pac", &mac, |m| {
            m.turn_on("Wi-Fi", PORTS, None, Some(PAC.into())).unwrap();
            assert_eq!(mac.state("Wi-Fi").auto_proxy.url, PAC);
            assert_eq!(m.turn_off(None).unwrap(), ["Wi-Fi"]);
            assert!(!m.snapshot_path.exists());
        });
        assert_eq!(mac.state("Wi-Fi").auto_proxy, before.auto_proxy);
    }

    #[test]
    fn manual_round_trip_restores_proxies_that_were_on_and_off() {
        let mac = FakeMac::new();
        mac.edit("Wi-Fi", |s| {
            s.slots.insert("web", corporate_proxy());
            let saved_but_off = ProxyEndpointState {
                enabled: false,
                ..corporate_proxy()
            };
            s.slots.insert("secure", saved_but_off);
            s.bypass = vec!["*.corp_internal".to_string()];
        });
        let before = mac.state("Wi-Fi");
        with_manager("manual", &mac, |m| {
            m.turn_on("Wi-Fi", PORTS, None, None).unwrap();
            let during = mac.state("Wi-Fi");
            assert_eq!(during.slots["web"].port, 8080);
            assert!(during.bypass.contains(&"*.corp_internal".to_string()));
            m.turn_off(None).unwrap();
        });
        let after = mac.state("Wi-Fi");
        assert_eq!(after.slots["web"], before.slots["web"]);
        assert_eq!(after.slots["secure"], before.slots["secure"]);
        assert!(!after.slots["socks"].enabled);
        assert_eq!(after.bypass, before.bypass);
    }

    #[test]
    fn turning_on_after_a_crash_never_saves_skymux_as_the_original() {
        let mac = FakeMac::new();
        mac.edit("Wi-Fi", |s| {
            s.slots.insert("web", corporate_proxy());
        });
        with_manager("crash", &mac, |m| {
            m.turn_on("Wi-Fi", PORTS, None, None).unwrap();
            // Crash: no turn_off. The next session uses other ports and a PAC file.
            m.turn_on("Wi-Fi", (11080, 18080), None, Some(PAC.into()))
                .unwrap();
            m.turn_off(None).unwrap();
        });
        assert!(mac.is_clean("Wi-Fi"));
        assert_eq!(mac.state("Wi-Fi").slots["web"], corporate_proxy());

        // Same crash, but the snapshot was deleted too.
        mac.edit("Wi-Fi", |s| {
            s.auto_proxy = AutoProxyState {
                enabled: true,
                url: PAC.to_string(),
            };
        });
        with_manager("crash-lost", &mac, |m| {
            m.turn_on("Wi-Fi", PORTS, None, Some(PAC.into())).unwrap();
            m.turn_off(None).unwrap();
        });
        assert!(mac.is_clean("Wi-Fi"));
    }

    #[test]
    fn off_leaves_settings_the_person_changed_meanwhile() {
        let mac = FakeMac::new();
        with_manager("changed", &mac, |m| {
            m.turn_on("Wi-Fi", PORTS, None, None).unwrap();
            mac.edit("Wi-Fi", |s| {
                s.slots.insert("web", corporate_proxy());
            });
            m.turn_off(None).unwrap();
        });
        assert_eq!(mac.state("Wi-Fi").slots["web"], corporate_proxy());
        assert!(mac.is_clean("Wi-Fi"));
    }

    #[test]
    fn a_failed_on_puts_everything_back() {
        let mac = FakeMac::new();
        with_manager("partial", &mac, |m| {
            *mac.fail_on.borrow_mut() = Some("-setsecurewebproxy");
            let err = m.turn_on("Wi-Fi", PORTS, None, None).unwrap_err();
            assert!(format!("{err:#}").contains("previous settings were put back"));
            assert!(!m.snapshot_path.exists());
        });
        assert!(mac.is_clean("Wi-Fi"));
    }

    #[test]
    fn a_failed_off_keeps_the_snapshot_so_it_can_be_retried() {
        let mac = FakeMac::new();
        with_manager("retry", &mac, |m| {
            m.turn_on("Wi-Fi", PORTS, None, None).unwrap();
            *mac.fail_on.borrow_mut() = Some("-setwebproxystate");
            assert!(m.turn_off(None).is_err());
            let state = mac.state("Wi-Fi");
            assert!(!state.slots["socks"].enabled && !state.slots["secure"].enabled);
            *mac.fail_on.borrow_mut() = None;
            m.turn_off(None).unwrap();
            assert!(!m.snapshot_path.exists());
        });
        assert!(mac.is_clean("Wi-Fi"));
    }

    #[test]
    fn off_restores_every_network_used_and_forgets_removed_ones() {
        let mac = FakeMac::new();
        with_manager("networks", &mac, |m| {
            for service in ["Wi-Fi", "USB 10/100/1000 LAN"] {
                m.turn_on(service, PORTS, None, Some(PAC.into())).unwrap();
            }
            mac.services.borrow_mut().remove("USB 10/100/1000 LAN");
            assert_eq!(m.turn_off(None).unwrap(), ["Wi-Fi"]);
            assert!(!m.snapshot_path.exists());
            assert!(m.turn_off(None).unwrap().is_empty());
        });
        assert!(mac.is_clean("Wi-Fi"));
    }

    #[test]
    fn restores_a_snapshot_written_by_0_6() {
        let mac = FakeMac::new();
        with_manager("legacy", &mac, |m| {
            m.turn_on("Wi-Fi", PORTS, None, None).unwrap();
            let before = MacosProxySnapshot {
                service: "Wi-Fi".to_string(),
                socks: ProxyEndpointState::default(),
                web: corporate_proxy(),
                secure_web: ProxyEndpointState::default(),
                bypass_domains: vec![],
            };
            write_macos_proxy_snapshot(&m.snapshot_path, &before).unwrap();
            m.turn_off(None).unwrap();
        });
        assert!(mac.is_clean("Wi-Fi"));
        assert_eq!(mac.state("Wi-Fi").slots["web"], corporate_proxy());
    }

    #[test]
    fn picks_the_service_that_carries_traffic() {
        let mut mac = FakeMac::new();
        for (device, expected) in [
            ("en0", "Wi-Fi"),
            ("en7", "USB 10/100/1000 LAN"),
            ("utun4", "Wi-Fi"),
        ] {
            mac.device = device;
            with_manager("active", &mac, |m| assert_eq!(m.active_service(), expected));
        }
    }

    #[test]
    fn only_accepts_our_own_pac_url() {
        assert!(validate_pac_url(PAC).is_ok());
        for bad in [
            "http://evil.example/proxy.pac",
            "http://127.0.0.1:0/proxy.pac",
            "http://127.0.0.1:19840@evil.example/proxy.pac",
            "-setwebproxy",
        ] {
            assert!(validate_pac_url(bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn parses_networksetup_output_accurately() {
        let sample = "Enabled: Yes\nServer: proxy.corp.internal\nPort: 8888\nAuthenticated Proxy Enabled: 0\n";
        let st = parse_networksetup_proxy(sample);
        assert_eq!(
            st,
            ProxyEndpointState {
                enabled: true,
                server: "proxy.corp.internal".to_string(),
                port: 8888,
            }
        );
    }

    #[test]
    fn networksetup_validators_reject_flag_and_control_char_injection() {
        // Legitimate macOS network service names and hosts.
        for ok_svc in [
            "Wi-Fi",
            "USB 10/100/1000 LAN",
            "Thunderbolt Bridge",
            "iPhone USB (2)",
            "Kody's Wi-Fi",
            "無線LAN",
        ] {
            assert!(
                validate_networksetup_service(ok_svc).is_ok(),
                "expected valid service {ok_svc:?}"
            );
        }
        for ok_host in [
            "127.0.0.1",
            "localhost",
            "*.local",
            "169.254/16",
            "relay.example.com",
            "[::1]",
        ] {
            assert!(
                validate_networksetup_host_or_bypass(ok_host, "relay_host").is_ok(),
                "expected valid host {ok_host:?}"
            );
        }

        // Flag injection and control characters must be rejected.
        for bad_svc in [
            "",
            "-setwebproxy",
            "--help",
            "Wi-Fi\n-setwebproxy",
            "Wi-Fi\0evil",
            " Wi-Fi",
            "Wi-Fi;rm -rf /",
        ] {
            assert!(
                validate_networksetup_service(bad_svc).is_err(),
                "expected invalid service {bad_svc:?} to be rejected"
            );
        }
        for bad_host in [
            "",
            "-setproxybypassdomains",
            "evil.com\nfoo",
            "evil.com bar",
            "evil.com;id",
            "evil.com\0",
        ] {
            assert!(
                validate_networksetup_host_or_bypass(bad_host, "relay_host").is_err(),
                "expected invalid host {bad_host:?} to be rejected"
            );
        }
    }
}
