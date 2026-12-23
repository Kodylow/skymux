mod client;
mod relay;

pub(crate) use client::build_client_listen_config;
pub(crate) use relay::build_relay_config;

use anyhow::{anyhow, Result};
use std::net::{IpAddr, SocketAddr};

pub(crate) const DEFAULT_CERT_RELAY_LISTEN: &str = "0.0.0.0:8444";
pub(crate) const DEFAULT_RELAY_WS_LISTEN: &str = "0.0.0.0:8080";

fn parse_nonzero_port(raw: &str) -> std::result::Result<u16, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("port must not be empty; expected an integer in 1..=65535".to_string());
    }
    if !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "invalid port {raw:?}; expected an integer in 1..=65535"
        ));
    }
    let port = trimmed
        .parse::<u16>()
        .map_err(|_| format!("invalid port {raw:?}; expected an integer in 1..=65535"))?;
    if port == 0 {
        return Err("port 0 is not allowed; expected an integer in 1..=65535".to_string());
    }
    Ok(port)
}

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
