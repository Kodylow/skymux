mod client;
mod relay;

pub(crate) use client::build_client_listen_config;
pub(crate) use relay::build_relay_config;

use crate::args::parse_nonzero_port;
use anyhow::{anyhow, Result};
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

pub(crate) const DEFAULT_REPLIT_RUN_PORT: u16 = 5000;
pub(crate) const DEFAULT_CERT_RELAY_LISTEN: &str = "0.0.0.0:8444";
pub(crate) const DEFAULT_RELAY_WS_LISTEN: &str = "0.0.0.0:8080";

pub(crate) fn parse_port_env_var(
    env_var: std::result::Result<String, std::env::VarError>,
) -> Result<Option<u16>> {
    match env_var {
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(anyhow!(
            "invalid PORT environment variable: value is not valid UTF-8; expected an integer in 1..=65535"
        )),
        Ok(raw) => parse_nonzero_port(&raw)
            .map(Some)
            .map_err(|msg| anyhow!("invalid PORT environment variable: {msg}")),
    }
}

pub(crate) fn resolve_replit_run_port(
    port_arg: Option<u16>,
    port_env: std::result::Result<String, std::env::VarError>,
) -> Result<u16> {
    if let Some(port) = port_arg {
        if port == 0 {
            return Err(anyhow!(
                "invalid --port value: port 0 is not allowed; expected an integer in 1..=65535"
            ));
        }
        return Ok(port);
    }
    Ok(parse_port_env_var(port_env)?.unwrap_or(DEFAULT_REPLIT_RUN_PORT))
}

pub(crate) fn resolve_relay_ws_listen(
    listen_arg: Option<String>,
    port_env: std::result::Result<String, std::env::VarError>,
) -> Result<String> {
    if let Some(listen) = listen_arg {
        return Ok(listen);
    }
    match parse_port_env_var(port_env)? {
        Some(port) => Ok(format!("0.0.0.0:{port}")),
        None => Ok(DEFAULT_RELAY_WS_LISTEN.to_string()),
    }
}

pub(crate) fn resolve_secret_value(
    inline: Option<String>,
    file: Option<PathBuf>,
    flag_name: &str,
) -> Result<Option<String>> {
    if inline.is_some() && file.is_some() {
        return Err(anyhow!(
            "cannot specify both --{flag_name} and --{flag_name}-file; choose one"
        ));
    }
    if let Some(path) = file {
        let raw = fs::read_to_string(&path)
            .map_err(|e| anyhow!("failed to read --{flag_name}-file {}: {e}", path.display()))?;
        let trimmed = raw.trim_end_matches(['\r', '\n']).to_string();
        if trimmed.trim().is_empty() {
            return Err(anyhow!("--{flag_name}-file {} is empty", path.display()));
        }
        return Ok(Some(trimmed));
    }
    if let Some(val) = inline {
        let trimmed = val.trim().to_string();
        if trimmed.is_empty() {
            return Err(anyhow!("--{flag_name} must not be empty"));
        }
        return Ok(Some(trimmed));
    }
    Ok(None)
}

fn is_loopback_host_str(host: &str) -> bool {
    let bare = host
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host.trim());
    if bare.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => v4.is_loopback(),
            IpAddr::V6(v6) => {
                v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
            }
        };
    }
    false
}

pub(crate) fn is_non_loopback_listen_addr(addr: &str) -> bool {
    let trimmed = addr.trim();
    if let Ok(sa) = trimmed.parse::<SocketAddr>() {
        return match sa.ip() {
            IpAddr::V4(v4) => !v4.is_loopback(),
            IpAddr::V6(v6) => {
                !(v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()))
            }
        };
    }
    if let Some(after_open) = trimmed.strip_prefix('[') {
        if let Some(close_idx) = after_open.find(']') {
            return !is_loopback_host_str(&after_open[..close_idx]);
        }
    }
    if let Some((host, _port)) = trimmed.rsplit_once(':') {
        return !is_loopback_host_str(host);
    }
    // Fail closed if address cannot be verified as loopback.
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{Cli, Cmd};
    use clap::Parser;

    #[test]
    fn replit_run_port_validation_rejects_invalid_and_allows_explicit_override() {
        // Default when PORT is unset and --port is omitted.
        assert_eq!(
            resolve_replit_run_port(None, Err(std::env::VarError::NotPresent)).unwrap(),
            5000
        );

        // Valid PORT boundaries.
        assert_eq!(
            resolve_replit_run_port(None, Ok("1".to_string())).unwrap(),
            1
        );
        assert_eq!(
            resolve_replit_run_port(None, Ok("65535".to_string())).unwrap(),
            65535
        );
        assert_eq!(
            resolve_replit_run_port(None, Ok(" 8081 ".to_string())).unwrap(),
            8081
        );

        // Invalid PORT values fail with actionable errors mentioning PORT.
        for bad in [
            "", "   ", "0", "000", "-1", "+5000", "abc", "65536", "70000",
        ] {
            let err = resolve_replit_run_port(None, Ok(bad.to_string())).unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains("PORT") && msg.contains("1..=65535"),
                "expected clear PORT error for {bad:?}, got: {msg}"
            );
        }

        // Explicit valid --port overrides invalid or empty PORT.
        for bad in ["", "0", "not-a-port", "70000"] {
            assert_eq!(
                resolve_replit_run_port(Some(6123), Ok(bad.to_string())).unwrap(),
                6123
            );
        }

        // CLI rejects --port 0 and accepts valid --port.
        assert!(Cli::try_parse_from(["skymux", "replit-run", "--port", "0"]).is_err());
        assert!(Cli::try_parse_from(["skymux", "replit-run", "--port", "abc"]).is_err());
        let parsed = Cli::try_parse_from(["skymux", "replit-run", "--port", "6123"]).unwrap();
        match parsed.cmd {
            Cmd::ReplitRun { port, .. } => assert_eq!(port, Some(6123)),
            _ => panic!("unexpected command"),
        }
    }

    #[test]
    fn relay_ws_listen_validates_port_fallback_and_honors_explicit_listen() {
        // Default when both --listen and PORT are unset.
        assert_eq!(
            resolve_relay_ws_listen(None, Err(std::env::VarError::NotPresent)).unwrap(),
            "0.0.0.0:8080"
        );

        // Valid PORT fallback.
        assert_eq!(
            resolve_relay_ws_listen(None, Ok("1".to_string())).unwrap(),
            "0.0.0.0:1"
        );
        assert_eq!(
            resolve_relay_ws_listen(None, Ok("9443".to_string())).unwrap(),
            "0.0.0.0:9443"
        );
        assert_eq!(
            resolve_relay_ws_listen(None, Ok("65535".to_string())).unwrap(),
            "0.0.0.0:65535"
        );

        // Invalid PORT values fail cleanly with clear error when falling back.
        for bad in ["", "   ", "0", "-5", "+8080", "not-a-port", "65536"] {
            let err = resolve_relay_ws_listen(None, Ok(bad.to_string())).unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains("PORT") && msg.contains("1..=65535"),
                "expected clear PORT error for {bad:?}, got: {msg}"
            );
        }

        // Explicit --listen overrides PORT even if PORT is invalid or listen matches default.
        assert_eq!(
            resolve_relay_ws_listen(Some("127.0.0.1:9000".to_string()), Ok("0".to_string()))
                .unwrap(),
            "127.0.0.1:9000"
        );
        assert_eq!(
            resolve_relay_ws_listen(Some("0.0.0.0:8080".to_string()), Ok("bad".to_string()))
                .unwrap(),
            "0.0.0.0:8080"
        );
    }
}
