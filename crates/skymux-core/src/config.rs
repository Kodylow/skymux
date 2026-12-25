use std::path::PathBuf;

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use skymux_net::DeviceNetwork;
use zeroize::Zeroize;

/// A second network of this device that helps the main one, such as mobile data beside Wi-Fi.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtraNetwork {
    pub network: DeviceNetwork,
    /// Bytes it may carry from now on, in both directions. It is turned off after that.
    pub allowance: u64,
}

/// Configuration for the carrier pool and scheduler.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PoolConfig {
    pub relay_addr: String,
    pub server_name: String,
    /// Other ports the relay can be reached on. Over TLS it names them itself,
    /// so this only saves finding out. Over plain `ws://` only these count.
    #[serde(default)]
    pub relay_ports: Vec<u16>,
    /// How many connections to open at most. A slow link gets fewer.
    pub num_carriers: usize,
    pub optimistic_open: bool,
    pub priority_scheduling: bool,
    pub blackhole_watchdog: bool,
    #[serde(default)]
    pub auth_token: Option<String>,
    /// Explicitly allow sending a bearer auth token over plaintext `ws://` (local testing only).
    #[serde(default)]
    pub allow_insecure_ws: bool,
    #[serde(default)]
    pub relay_spki_pin_sha256: Option<String>,
    /// Set by a relay that connects to a sister relay: its own address, or nothing if it doesn't
    /// know it. The pool then stays with that sister, which takes only websites close to it.
    #[serde(default)]
    pub sister_of: Option<String>,
    /// Where to keep where the relay was last reached and its ports, for a start without a name lookup.
    #[serde(default)]
    pub relay_addr_file: Option<PathBuf>,
}

impl Drop for PoolConfig {
    fn drop(&mut self) {
        if let Some(ref mut token) = self.auth_token {
            token.zeroize();
        }
    }
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            relay_addr: "127.0.0.1:8444".to_string(),
            server_name: "localhost".to_string(),
            relay_ports: Vec::new(),
            num_carriers: 12,
            // Round 0 baseline defaults:
            optimistic_open: false,
            priority_scheduling: false,
            blackhole_watchdog: false,
            auth_token: None,
            allow_insecure_ws: false,
            relay_spki_pin_sha256: None,
            sister_of: None,
            relay_addr_file: None,
        }
    }
}

pub(crate) fn is_plaintext_ws_url(url: &str) -> bool {
    url.get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case("ws://"))
}

pub(crate) fn is_ws_url(url: &str) -> bool {
    is_plaintext_ws_url(url)
        || url
            .get(..6)
            .is_some_and(|p| p.eq_ignore_ascii_case("wss://"))
}

/// Refuse transmitting bearer tokens over unencrypted `ws://` unless explicitly enabled for local testing.
pub fn validate_ws_transport_security(config: &PoolConfig) -> Result<()> {
    if is_plaintext_ws_url(&config.relay_addr)
        && config.auth_token.as_deref().is_some_and(|t| !t.is_empty())
        && !config.allow_insecure_ws
    {
        return Err(anyhow!(
            "refusing to send bearer auth token over plaintext ws:// (use wss:// or explicitly enable allow_insecure_ws for local testing)"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plaintext_ws_with_bearer_token_is_rejected_by_default() {
        let mut cfg = PoolConfig::default();
        cfg.relay_addr = "ws://relay.example.com/mux".to_string();
        cfg.auth_token = Some("super-secret-token".to_string());
        cfg.allow_insecure_ws = false;
        assert!(validate_ws_transport_security(&cfg).is_err());

        // Case-insensitive scheme check
        let mut upper_cfg = PoolConfig::default();
        upper_cfg.relay_addr = "WS://relay.example.com/mux".to_string();
        upper_cfg.auth_token = Some("super-secret-token".to_string());
        upper_cfg.allow_insecure_ws = false;
        assert!(validate_ws_transport_security(&upper_cfg).is_err());
    }

    #[test]
    fn ws_transport_security_allows_wss_or_explicit_insecure_opt_in() {
        let mut wss_cfg = PoolConfig::default();
        wss_cfg.relay_addr = "wss://relay.example.com/mux".to_string();
        wss_cfg.auth_token = Some("super-secret-token".to_string());
        wss_cfg.allow_insecure_ws = false;
        assert!(validate_ws_transport_security(&wss_cfg).is_ok());

        let mut local_opt_in = PoolConfig::default();
        local_opt_in.relay_addr = "ws://127.0.0.1:8080/mux".to_string();
        local_opt_in.auth_token = Some("local-dev-token".to_string());
        local_opt_in.allow_insecure_ws = true;
        assert!(validate_ws_transport_security(&local_opt_in).is_ok());

        let mut no_token_ws = PoolConfig::default();
        no_token_ws.relay_addr = "ws://127.0.0.1:8080/mux".to_string();
        no_token_ws.auth_token = None;
        no_token_ws.allow_insecure_ws = false;
        assert!(validate_ws_transport_security(&no_token_ws).is_ok());
    }
}
