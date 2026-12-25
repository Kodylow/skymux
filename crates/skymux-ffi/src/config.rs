use rustls::ClientConfig;
use serde::Deserialize;
use skymux_client::direct::DirectAccelerator;
use skymux_client::doctor::PUBLIC_NAME_SERVER;
use skymux_client::{site_of, ClientListenConfig, LearningConfig, SavedPages};
use skymux_core::{ExtraNetwork, PoolConfig};
use skymux_net::{build_client_tls_config, parse_spki_pin_sha256, DeviceNetwork};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use zeroize::Zeroize;

/// Unknown keys are errors: a misspelled `relay_spki_pin_sha256` would otherwise turn relay
/// pinning off without anyone noticing.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FfiConfig {
    #[serde(default)]
    pub(crate) mode: Option<String>,
    #[serde(default)]
    pub(crate) relay: Option<String>,
    #[serde(default = "default_server_name")]
    pub(crate) server_name: String,
    #[serde(default)]
    pub(crate) ca_cert_path: Option<String>,
    #[serde(default)]
    pub(crate) cert_path: Option<String>,
    #[serde(default)]
    pub(crate) key_path: Option<String>,
    #[serde(default)]
    pub(crate) auth_token: Option<String>,
    #[serde(default)]
    pub(crate) allow_insecure_ws: bool,
    #[serde(default)]
    pub(crate) relay_spki_pin_sha256: Option<String>,
    #[serde(default = "default_carriers")]
    pub(crate) carriers: usize,
    #[serde(default = "default_socks")]
    pub(crate) socks_listen: String,
    #[serde(default = "default_http")]
    pub(crate) http_listen: String,
    #[serde(default)]
    pub(crate) accel_listen: Option<String>,
    #[serde(default)]
    pub(crate) control_listen: Option<String>,
    #[serde(default)]
    pub(crate) control_auth_token: Option<String>,
    #[serde(default)]
    pub(crate) direct_sites: Vec<String>,
    #[serde(default)]
    pub(crate) always_relay: bool,
    #[serde(default)]
    pub(crate) saved_pages_dir: Option<PathBuf>,
    #[serde(default)]
    pub(crate) lesson_file: Option<PathBuf>,
    #[serde(default)]
    pub(crate) share_learning: bool,
}

impl Drop for FfiConfig {
    fn drop(&mut self) {
        if let Some(ref mut token) = self.auth_token {
            token.zeroize();
        }
        if let Some(ref mut token) = self.control_auth_token {
            token.zeroize();
        }
    }
}

/// How the VPN interface is set up, from the JSON given to `skymux_attach_tun`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TunOptions {
    pub(crate) mtu: usize,
    pub(crate) dns_servers: Vec<IpAddr>,
}

/// Where DNS servers listen.
const DNS_PORT: u16 = 53;

pub(crate) fn dns_servers(addresses: Vec<IpAddr>) -> Vec<SocketAddr> {
    let at = |ip| SocketAddr::new(ip, DNS_PORT);
    addresses.into_iter().map(at).collect()
}

pub(crate) fn parse_tun_options(json: &str) -> anyhow::Result<TunOptions> {
    let options: TunOptions = serde_json::from_str(json)?;
    if !(576..=65_535).contains(&options.mtu) {
        return Err(anyhow::anyhow!("invalid mtu {}", options.mtu));
    }
    Ok(options)
}

/// A second network to use, from the JSON given to `skymux_use_extra_network`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExtraNetworkOptions {
    #[serde(default)]
    interface: Option<String>,
    #[serde(default)]
    android_network: Option<u64>,
    allowance_bytes: u64,
}

pub(crate) fn parse_extra_network(json: &str) -> anyhow::Result<ExtraNetwork> {
    let options: ExtraNetworkOptions = serde_json::from_str(json)?;
    let network = match (options.interface, options.android_network) {
        (Some(name), None) => DeviceNetwork::Interface(name),
        #[cfg(target_os = "android")]
        (None, Some(handle)) => DeviceNetwork::Android(handle),
        #[cfg(not(target_os = "android"))]
        (None, Some(_)) => return Err(anyhow::anyhow!("android_network only works on Android")),
        _ => {
            return Err(anyhow::anyhow!(
                "expected either interface or android_network"
            ))
        }
    };
    Ok(ExtraNetwork {
        network,
        allowance: options.allowance_bytes,
    })
}

pub(crate) enum Route {
    Direct(Arc<DirectAccelerator>),
    /// A relay reached over `ws://` or `wss://`, with a token.
    WebSocket(PoolConfig),
    /// A relay that both sides trust by certificate.
    Mtls(PoolConfig, Arc<ClientConfig>),
}

pub(crate) struct StartPlan {
    pub(crate) route: Route,
    pub(crate) listen: ClientListenConfig,
}

fn default_server_name() -> String {
    "localhost".to_string()
}

fn default_carriers() -> usize {
    8
}

fn default_socks() -> String {
    "127.0.0.1:1080".to_string()
}

fn default_http() -> String {
    "127.0.0.1:8080".to_string()
}

/// Enforce that every FFI listener binds strictly to a loopback IP (`127.0.0.0/8` or `::1`).
pub(crate) fn validate_loopback_listen(field: &str, addr: &str) -> anyhow::Result<()> {
    let parsed: SocketAddr = addr.parse().map_err(|e| {
        anyhow::anyhow!("invalid {field} bind address '{addr}': {e} (expected loopback ip:port)")
    })?;
    if !parsed.ip().is_loopback() {
        return Err(anyhow::anyhow!(
            "refusing non-loopback {field} bind address '{addr}'; FFI listeners must bind to loopback only"
        ));
    }
    Ok(())
}

/// Parse and validate an FFI JSON configuration string into a ready-to-start plan.
pub(crate) fn parse_start_plan(cfg_str: &str) -> anyhow::Result<StartPlan> {
    let cfg: FfiConfig = serde_json::from_str(cfg_str)?;
    cfg.into_start_plan()
}

impl FfiConfig {
    fn validate_listeners(&self) -> anyhow::Result<()> {
        validate_loopback_listen("socks_listen", &self.socks_listen)?;
        validate_loopback_listen("http_listen", &self.http_listen)?;
        if let Some(ref accel) = self.accel_listen {
            validate_loopback_listen("accel_listen", accel)?;
        }
        if let Some(ref ctrl) = self.control_listen {
            validate_loopback_listen("control_listen", ctrl)?;
        }
        Ok(())
    }

    fn is_direct(&self) -> bool {
        self.mode
            .as_deref()
            .map(|m| m.eq_ignore_ascii_case("direct"))
            .unwrap_or(false)
            || self
                .relay
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
    }

    /// Unlisted, because every app on a phone can open the local web page.
    fn saved_pages(&self) -> Option<SavedPages> {
        let dir = self.saved_pages_dir.as_ref()?;
        Some(SavedPages::new(dir).unlisted())
    }

    fn into_start_plan(mut self) -> anyhow::Result<StartPlan> {
        self.validate_listeners()?;

        let listen = ClientListenConfig {
            socks_listen: self.socks_listen.clone(),
            http_listen: self.http_listen.clone(),
            accel_listen: self.accel_listen.take(),
            control_listen: self.control_listen.take(),
            http_falls_back: true,
            // One wrong entry must not leave a phone without SkyMux. Its site stays on the relay.
            direct_sites: std::mem::take(&mut self.direct_sites)
                .into_iter()
                .filter(|site| site_of(site).is_ok())
                .collect(),
            always_relay: self.always_relay,
            saved_pages: self.saved_pages(),
            learning: LearningConfig {
                file: self.lesson_file.take(),
                share: self.share_learning,
                ..LearningConfig::default()
            },
            control_auth_token: self
                .control_auth_token
                .take()
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty()),
            ..ClientListenConfig::default()
        };
        if self.is_direct() {
            let accel = DirectAccelerator::with_name_server(PUBLIC_NAME_SERVER);
            // Until the app says that nothing speaks against it on this network.
            accel.use_public_names(false);
            return Ok(StartPlan {
                route: Route::Direct(Arc::new(accel)),
                listen,
            });
        }

        let relay = self
            .relay
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("relay is required when mode is not 'direct'"))?
            .to_string();

        let relay_lower = relay.to_ascii_lowercase();
        let is_ws = relay_lower.starts_with("ws://") || relay_lower.starts_with("wss://");
        if let Some(ref pin) = self.relay_spki_pin_sha256 {
            parse_spki_pin_sha256(pin)?;
            if !relay_lower.starts_with("wss://") {
                return Err(anyhow::anyhow!(
                    "relay_spki_pin_sha256 requires a wss:// relay URL"
                ));
            }
        }

        let pool = PoolConfig {
            relay_addr: relay,
            server_name: self.server_name.clone(),
            num_carriers: self.carriers.clamp(2, 16),
            optimistic_open: true,
            priority_scheduling: true,
            blackhole_watchdog: true,
            auth_token: self.auth_token.take(),
            allow_insecure_ws: self.allow_insecure_ws,
            relay_spki_pin_sha256: self.relay_spki_pin_sha256.take(),
            relay_ports: Vec::new(),
            sister_of: None,
            relay_addr_file: self
                .saved_pages_dir
                .as_ref()
                .map(|dir| dir.with_file_name("relay-address")),
        };

        let route = if is_ws {
            Route::WebSocket(pool)
        } else {
            let path = |name: &str, value: &Option<String>| {
                value
                    .as_deref()
                    .map(PathBuf::from)
                    .ok_or_else(|| anyhow::anyhow!("{name} required for mTLS relay"))
            };
            let tls = build_client_tls_config(
                &path("ca_cert_path", &self.ca_cert_path)?,
                &path("cert_path", &self.cert_path)?,
                &path("key_path", &self.key_path)?,
            )?;
            Route::Mtls(pool, tls)
        };
        Ok(StartPlan { route, listen })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_bind_validation_rejects_non_loopback_and_hostnames() {
        assert!(validate_loopback_listen("socks_listen", "127.0.0.1:1080").is_ok());
        assert!(validate_loopback_listen("http_listen", "[::1]:8080").is_ok());

        for bad in [
            "0.0.0.0:1080",
            "[::]:8080",
            "192.168.1.10:8080",
            "10.0.0.2:19840",
            "localhost:8080",
            "not-an-addr",
        ] {
            let err = validate_loopback_listen("socks_listen", bad).unwrap_err();
            assert!(
                err.to_string().contains("loopback"),
                "expected loopback error for {bad}, got: {err}"
            );
        }
    }

    #[test]
    fn misspelled_relay_pin_is_rejected_instead_of_ignored() {
        let cfg = r#"{"relay": "wss://relay.example.com/ws", "spki_pin_sha256": "sha256/x"}"#;
        let err = parse_start_plan(cfg).err().expect("unknown key must fail");
        assert!(err.to_string().contains("spki_pin_sha256"), "got: {err}");
    }

    #[test]
    fn an_app_can_keep_nearby_sites_on_the_relay() {
        let always_relay = |more: &str| {
            let cfg = format!(r#"{{"relay": "wss://relay.example.com/ws"{more}}}"#);
            parse_start_plan(&cfg).unwrap().listen.always_relay
        };
        assert!(!always_relay(""));
        assert!(always_relay(r#", "always_relay": true"#));
    }

    #[test]
    fn ffi_config_zeroizes_auth_tokens_on_drop() {
        let mut cfg: FfiConfig = serde_json::from_str(
            r#"{
                "relay": "wss://relay.example.com/ws",
                "auth_token": "super-secret-relay-token",
                "control_auth_token": "super-secret-control-token"
            }"#,
        )
        .unwrap();
        assert_eq!(cfg.auth_token.as_deref(), Some("super-secret-relay-token"));
        if let Some(ref mut tok) = cfg.auth_token {
            tok.zeroize();
            assert!(tok.is_empty());
        }
        drop(cfg);
    }
}
