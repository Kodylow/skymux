mod networksetup;
#[cfg(test)]
mod tests;

pub(crate) use networksetup::ProxyEndpointState;

use crate::args::MacosProxyAction;
use crate::private_file::write_private_file;
use anyhow::{anyhow, Context, Result};
use networksetup::*;
use serde::{Deserialize, Serialize};
use skymux_client::pac::SIGN_IN_HOSTS;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};

const DEFAULT_SOCKS_PORT: u16 = 1080;
const DEFAULT_HTTP_PORT: u16 = 8080;
const FALLBACK_SERVICE: &str = "Wi-Fi";
const BYPASS_DOMAINS: [&str; 4] = ["127.0.0.1", "localhost", "*.local", "169.254/16"];

/// What one network service looked like before SkyMux touched it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MacosProxySnapshot {
    pub service: String,
    pub socks: ProxyEndpointState,
    pub web: ProxyEndpointState,
    pub secure_web: ProxyEndpointState,
    pub bypass_domains: Vec<String>,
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
    auto_proxy_before: AutoProxyState,
    applied: Applied,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct SnapshotFile {
    services: Vec<SavedService>,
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
    serde_json::from_str(&raw)
        .with_context(|| format!("cannot read saved proxy settings in {}", path.display()))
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

fn default_snapshot_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(home).join(".config/skymux/proxy-snapshot.json")
}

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
                let sign_in = SIGN_IN_HOSTS
                    .iter()
                    .flat_map(|h| [h.to_string(), format!("*.{h}")]);
                let extra = BYPASS_DOMAINS
                    .map(String::from)
                    .into_iter()
                    .chain(sign_in)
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

/// Points the network in use at SkyMux's proxy.pac, and returns that network's name.
pub(crate) fn turn_on_pac(pac_url: &str) -> Result<String> {
    validate_pac_url(pac_url)?;
    let manager = ProxyManager {
        net: &SystemNetwork,
        snapshot_path: default_snapshot_path(),
    };
    let service = manager.active_service();
    validate_networksetup_service(&service)?;
    manager.turn_on(
        &service,
        (DEFAULT_SOCKS_PORT, DEFAULT_HTTP_PORT),
        None,
        Some(pac_url.to_string()),
    )?;
    Ok(service)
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
