//! Relays that share this one's token and sister key, and stand somewhere else.

use crate::config::{RelayConfig, SisterKey};
use anyhow::{bail, Result};
use bytes::Bytes;
use skymux_core::{CarrierPool, MuxStream, PoolConfig};
use skymux_net::EgressPolicy;
use skymux_proto::api::TUNNEL_PATH;
use skymux_proto::{Purpose, DEFAULT_STREAM_WINDOW};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::http::Uri;
use tracing::{info, warn};

/// Connections kept open to each sister, out of the few hundred that it accepts.
const CARRIERS: usize = 4;
/// Websites move, and so do the paths to them.
const REMEMBERED_FOR: Duration = Duration::from_secs(600);
const MAX_REMEMBERED: usize = 256;

/// More would take up the connections that a sister keeps for devices.
const MAX_SISTERS: usize = 8;

/// Every relay needs to be told of only one other. It learns the rest from that one, and they learn
/// of it when it connects to them.
pub(crate) struct Sisters {
    key: String,
    /// Where other relays may be. The ports do not count.
    allowed: EgressPolicy,
    /// This relay's own address, if it knows it.
    own: String,
    /// Only ever grows. One that is gone counts as unreachable.
    pools: Mutex<Vec<(Arc<str>, Arc<CarrierPool>)>>,
}

impl Sisters {
    /// Connects to every relay in `addresses` and stays connected.
    pub(crate) fn start(config: &RelayConfig, key: &SisterKey) -> Result<Arc<Self>> {
        let own = config.public_address.as_deref();
        let sisters = Arc::new(Self {
            key: key.as_str().to_string(),
            allowed: EgressPolicy {
                allowed_ports: None,
                ..config.egress_policy.clone()
            },
            own: own.map(sister_address).unwrap_or_default(),
            pools: Mutex::default(),
        });
        for address in &config.sisters {
            sisters.add(address, "the settings")?;
        }
        Ok(sisters)
    }

    fn lock(&self) -> MutexGuard<'_, Vec<(Arc<str>, Arc<CarrierPool>)>> {
        self.pools.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Connects to one more relay that `named_by` told of, unless it is this one or already known.
    pub(crate) fn add(self: &Arc<Self>, address: &str, named_by: &str) -> Result<()> {
        let is_plaintext = self.check(address)?;
        let mut pools = self.lock();
        let is_known = pools.iter().any(|(known, _)| **known == *address);
        if is_known || address == self.own || pools.len() >= MAX_SISTERS {
            return Ok(());
        }
        let mut config = PoolConfig::default();
        config.relay_addr = address.to_string();
        config.num_carriers = CARRIERS;
        config.optimistic_open = true;
        config.priority_scheduling = true;
        config.blackhole_watchdog = true;
        config.auth_token = Some(self.key.clone());
        config.sister_of = Some(self.own.clone());
        config.allow_insecure_ws = is_plaintext;
        let pool = CarrierPool::start_ws(config)?;
        let mut named = pool.sisters();
        pools.push((address.into(), pool));
        drop(pools);
        info!(
            sister = address,
            named_by, "working together with another relay"
        );
        let sisters = Arc::downgrade(self);
        let named_by = address.to_string();
        tokio::spawn(async move {
            while named.changed().await.is_ok() {
                let list = named.borrow_and_update().clone();
                let Some(sisters) = sisters.upgrade() else {
                    return;
                };
                for address in list {
                    if let Err(error) = sisters.add(&address, &named_by) {
                        warn!(%error, %address, %named_by, "ignoring a relay");
                    }
                }
            }
        });
        Ok(())
    }

    /// Whether `address` goes without encryption, which only tests on one machine may. A name that
    /// leads to a private address gets nothing, because the certificate has to match.
    fn check(&self, address: &str) -> Result<bool> {
        let url: Uri = address.parse()?;
        let host = url.host().unwrap_or_default();
        let ip = host.trim_matches(['[', ']']).parse::<IpAddr>().ok();
        if let Some(ip) = ip {
            self.allowed.check_addr(SocketAddr::new(ip, 443))?;
        }
        match url.scheme_str() {
            Some("wss") if !host.is_empty() => Ok(false),
            Some("ws") if ip.is_some_and(|ip| ip.is_loopback()) => Ok(true),
            _ => bail!("a sister relay needs a wss:// address"),
        }
    }

    pub(crate) fn count(&self) -> usize {
        self.lock().len()
    }

    #[cfg(test)]
    pub(crate) async fn is_connected(&self, sister: usize) -> bool {
        let pool = self.lock()[sister].1.clone();
        pool.has_carrier().await
    }

    /// The addresses, separated by commas. `None` without any.
    pub(crate) fn names(&self) -> Option<String> {
        let pools = self.lock();
        let names: Vec<&str> = pools.iter().map(|(address, _)| &**address).collect();
        (!names.is_empty()).then(|| names.join(","))
    }

    /// Asks a sister to connect to a website and sends it `first`. The receiver learns `false` if the
    /// sister declines, as it does with what is not close to it. `None` if nothing was sent.
    pub(crate) async fn open(
        &self,
        sister: usize,
        host: &str,
        port: u16,
        first: &Bytes,
    ) -> Option<(MuxStream, oneshot::Receiver<bool>)> {
        let pool = self.lock().get(sister)?.1.clone();
        if !pool.has_carrier().await {
            return None;
        }
        // Many people share this connection, so nobody's updates wait for someone else's page.
        let (mut tunnel, reached) = pool
            .start_stream(host, port, Purpose::Ordinary)
            .await
            .ok()?;
        tunnel.limit_window(DEFAULT_STREAM_WINDOW);
        // If this fails, the stream is over, and the receiver says more.
        let _ = tunnel.send_data(first).await;
        Some((tunnel, reached))
    }
}

/// The address that other relays and devices use for the server at `public`, a name or IP address.
fn sister_address(public: &str) -> String {
    if public.contains("://") {
        return public.to_string();
    }
    let is_bare_v6 = public.parse::<Ipv6Addr>().is_ok();
    let host = if is_bare_v6 {
        format!("[{public}]")
    } else {
        public.to_string()
    };
    format!("wss://{host}{TUNNEL_PATH}")
}

/// How a website was reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Way {
    Direct,
    Sister(usize),
}

/// The ways that won for the websites of one device, each named as `host:port`.
#[derive(Default)]
pub(crate) struct KnownExits(Mutex<HashMap<String, (Way, Instant)>>);

impl KnownExits {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, (Way, Instant)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn get(&self, site: &str) -> Option<Way> {
        let (way, since) = *self.lock().get(site)?;
        (since.elapsed() < REMEMBERED_FOR).then_some(way)
    }

    pub(crate) fn remember(&self, site: &str, way: Way) {
        let mut known = self.lock();
        if known.len() >= MAX_REMEMBERED {
            known.retain(|_, (_, since)| since.elapsed() < REMEMBERED_FOR);
        }
        if known.len() < MAX_REMEMBERED {
            known.insert(site.to_string(), (way, Instant::now()));
        }
    }

    pub(crate) fn forget(&self, site: &str) {
        self.lock().remove(site);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_relay_never_joins_itself_or_one_relay_twice_or_a_private_address() {
        let config = RelayConfig {
            public_address: Some("8.8.8.8".into()),
            sisters: vec!["wss://b.example/mux".into()],
            ..RelayConfig::default()
        };
        let key = SisterKey::new("7d1a9c3e5b8f2046a1c4e7092b6d8f35".into(), "token").unwrap();
        let sisters = Sisters::start(&config, &key).unwrap();
        for address in ["wss://b.example/mux", "wss://8.8.8.8/mux"] {
            sisters.add(address, "test").unwrap();
        }
        for address in [
            "ws://b.example/mux",
            "ws://127.0.0.1:80/mux",
            "wss://127.0.0.1/mux",
            "wss://10.0.0.1/mux",
            "wss://169.254.169.254/mux",
            "wss://[::1]/mux",
        ] {
            assert!(sisters.add(address, "test").is_err(), "{address}");
        }
        assert_eq!(sisters.names().unwrap(), "wss://b.example/mux");
        assert_eq!(sister_address("2001:db8::1"), "wss://[2001:db8::1]/mux");
    }
}
