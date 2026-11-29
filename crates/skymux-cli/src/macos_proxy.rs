use crate::args::MacosProxyAction;
use crate::private_file::write_private_file;
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProxyEndpointState {
    pub enabled: bool,
    pub server: String,
    pub port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MacosProxySnapshot {
    pub service: String,
    pub socks: ProxyEndpointState,
    pub web: ProxyEndpointState,
    pub secure_web: ProxyEndpointState,
    pub bypass_domains: Vec<String>,
}

pub(crate) fn write_macos_proxy_snapshot(path: &Path, snap: &MacosProxySnapshot) -> Result<()> {
    let json = serde_json::to_string_pretty(snap)?;
    write_private_file(path, json.as_bytes())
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
    if service.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(anyhow!(
            "invalid networksetup service name: must not contain control characters"
        ));
    }
    if !service.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b' ' | b'-' | b'_' | b'.' | b'/' | b'(' | b')')
    }) {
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
        b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'/' | b'*' | b'[' | b']')
    }) {
        return Err(anyhow!(
            "invalid networksetup {label} {value:?}: contains disallowed characters"
        ));
    }
    Ok(())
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

fn run_networksetup(args: &[&str]) -> Result<String> {
    let out = Command::new("networksetup").args(args).output()?;
    if !out.status.success() {
        return Err(anyhow!(
            "networksetup {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

fn validate_macos_proxy_action(action: &MacosProxyAction) -> Result<()> {
    match action {
        MacosProxyAction::On {
            service,
            relay_host,
            ..
        } => {
            validate_networksetup_service(service)?;
            if let Some(ref rh) = relay_host {
                validate_networksetup_host_or_bypass(rh, "relay_host")?;
            }
        }
        MacosProxyAction::Off { service, .. } | MacosProxyAction::Status { service, .. } => {
            validate_networksetup_service(service)?;
        }
    }
    Ok(())
}

fn validate_macos_proxy_snapshot(snap: &MacosProxySnapshot) -> Result<()> {
    validate_networksetup_service(&snap.service)?;
    if snap.socks.enabled {
        validate_networksetup_host_or_bypass(&snap.socks.server, "socks.server")?;
    }
    if snap.web.enabled {
        validate_networksetup_host_or_bypass(&snap.web.server, "web.server")?;
    }
    if snap.secure_web.enabled {
        validate_networksetup_host_or_bypass(&snap.secure_web.server, "secure_web.server")?;
    }
    for b in &snap.bypass_domains {
        validate_networksetup_host_or_bypass(b, "bypass_domain")?;
    }
    Ok(())
}

pub(crate) fn handle_macos_proxy(action: MacosProxyAction) -> Result<()> {
    // Always validate arguments against flag/control-character injection regardless of OS.
    validate_macos_proxy_action(&action)?;
    if !cfg!(target_os = "macos") {
        return Err(anyhow!(
            "macos-proxy requires macOS (networksetup); snapshot parser and input validation are unit-tested on all platforms"
        ));
    }
    match action {
        MacosProxyAction::On {
            service,
            socks_port,
            http_port,
            relay_host,
            snapshot_file,
        } => {
            let snap_path = snapshot_file.unwrap_or_else(default_snapshot_path);
            if !snap_path.exists() {
                let socks = parse_networksetup_proxy(&run_networksetup(&[
                    "-getsocksfirewallproxy",
                    &service,
                ])?);
                let web = parse_networksetup_proxy(&run_networksetup(&["-getwebproxy", &service])?);
                let secure_web =
                    parse_networksetup_proxy(&run_networksetup(&["-getsecurewebproxy", &service])?);
                let bypass_raw = run_networksetup(&["-getproxybypassdomains", &service])?;
                let bypass_domains: Vec<String> = bypass_raw
                    .lines()
                    .map(|l| l.trim().to_string())
                    .filter(|l| !l.is_empty() && !l.starts_with("There aren't any"))
                    .collect();
                let snap = MacosProxySnapshot {
                    service: service.clone(),
                    socks,
                    web,
                    secure_web,
                    bypass_domains,
                };
                write_macos_proxy_snapshot(&snap_path, &snap)?;
            }

            let mut bypass = vec![
                "127.0.0.1".to_string(),
                "localhost".to_string(),
                "*.local".to_string(),
                "169.254/16".to_string(),
            ];
            if let Some(rh) = relay_host {
                bypass.push(rh);
            }
            let mut bypass_args: Vec<&str> = vec!["-setproxybypassdomains", &service];
            for b in &bypass {
                bypass_args.push(b.as_str());
            }
            run_networksetup(&bypass_args)?;
            let sp = socks_port.to_string();
            let hp = http_port.to_string();
            run_networksetup(&["-setsocksfirewallproxy", &service, "127.0.0.1", &sp])?;
            run_networksetup(&["-setsocksfirewallproxystate", &service, "on"])?;
            run_networksetup(&["-setwebproxy", &service, "127.0.0.1", &hp])?;
            run_networksetup(&["-setwebproxystate", &service, "on"])?;
            run_networksetup(&["-setsecurewebproxy", &service, "127.0.0.1", &hp])?;
            run_networksetup(&["-setsecurewebproxystate", &service, "on"])?;
            println!(
                "SkyMux proxy enabled on {service} (pre-existing settings snapshotted to {})",
                snap_path.display()
            );
        }
        MacosProxyAction::Off {
            service,
            snapshot_file,
        } => {
            let snap_path = snapshot_file.unwrap_or_else(default_snapshot_path);
            if !snap_path.exists() {
                return Err(anyhow!(
                    "no snapshot found at {}; refusing to wipe unknown proxy settings",
                    snap_path.display()
                ));
            }
            let snap: MacosProxySnapshot = serde_json::from_str(&fs::read_to_string(&snap_path)?)?;
            validate_macos_proxy_snapshot(&snap)?;
            let svc = &snap.service;
            if snap.socks.enabled {
                let p = snap.socks.port.to_string();
                run_networksetup(&["-setsocksfirewallproxy", svc, &snap.socks.server, &p])?;
                run_networksetup(&["-setsocksfirewallproxystate", svc, "on"])?;
            } else {
                run_networksetup(&["-setsocksfirewallproxystate", svc, "off"])?;
            }
            if snap.web.enabled {
                let p = snap.web.port.to_string();
                run_networksetup(&["-setwebproxy", svc, &snap.web.server, &p])?;
                run_networksetup(&["-setwebproxystate", svc, "on"])?;
            } else {
                run_networksetup(&["-setwebproxystate", svc, "off"])?;
            }
            if snap.secure_web.enabled {
                let p = snap.secure_web.port.to_string();
                run_networksetup(&["-setsecurewebproxy", svc, &snap.secure_web.server, &p])?;
                run_networksetup(&["-setsecurewebproxystate", svc, "on"])?;
            } else {
                run_networksetup(&["-setsecurewebproxystate", svc, "off"])?;
            }
            let mut bypass_args: Vec<&str> = vec!["-setproxybypassdomains", svc];
            if snap.bypass_domains.is_empty() {
                bypass_args.push("Empty");
            } else {
                for b in &snap.bypass_domains {
                    bypass_args.push(b.as_str());
                }
            }
            run_networksetup(&bypass_args)?;
            fs::remove_file(&snap_path)?;
            println!("Restored exact pre-SkyMux proxy snapshot on {service}");
        }
        MacosProxyAction::Status {
            service,
            snapshot_file,
        } => {
            let snap_path = snapshot_file.unwrap_or_else(default_snapshot_path);
            println!(
                "Snapshot present: {} ({})",
                snap_path.exists(),
                snap_path.display()
            );
            println!(
                "SOCKS:\n{}",
                run_networksetup(&["-getsocksfirewallproxy", &service])?
            );
            println!(
                "HTTPS:\n{}",
                run_networksetup(&["-getsecurewebproxy", &service])?
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
