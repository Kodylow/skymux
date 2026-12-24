//! Relays that share this one's token and stand somewhere else.

use anyhow::{bail, Result};
use bytes::Bytes;
use skymux_core::{CarrierPool, MuxStream, PoolConfig};
use skymux_proto::api::TUNNEL_PATH;
use std::collections::HashMap;
use std::net::Ipv6Addr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use tracing::info;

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
    token: String,
    /// This relay's own address, if it knows it.
    own: String,
    /// Only ever grows. One that is gone counts as unreachable.
    pools: Mutex<Vec<(Arc<str>, Arc<CarrierPool>)>>,
}

impl Sisters {
    /// Connects to every relay in `addresses` and stays connected.
    pub(crate) fn start(addresses: &[String], own: Option<&str>, token: &str) -> Result<Arc<Self>> {
        let sisters = Arc::new(Self {
            token: token.to_string(),
            own: own.map(sister_address).unwrap_or_default(),
            pools: Mutex::default(),
        });
        for address in addresses {
            sisters.add(address)?;
        }
        Ok(sisters)
    }

    fn lock(&self) -> MutexGuard<'_, Vec<(Arc<str>, Arc<CarrierPool>)>> {
        self.pools.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Connects to one more relay, unless it is this one or already known.
    pub(crate) fn add(self: &Arc<Self>, address: &str) -> Result<()> {
        // Only tests, on one machine, go without encryption.
        let is_local = address.starts_with("ws://127.0.0.1:");
        if !address.starts_with("wss://") && !is_local {
            bail!("a sister relay needs a wss:// address");
        }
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
        config.auth_token = Some(self.token.clone());
        config.sister_of = Some(self.own.clone());
        config.allow_insecure_ws = is_local;
        let pool = CarrierPool::start_ws(config)?;
        let mut named = pool.sisters();
        pools.push((address.into(), pool));
        drop(pools);
        info!(sister = address, "working together with another relay");
        let sisters = Arc::downgrade(self);
        tokio::spawn(async move {
            while named.changed().await.is_ok() {
                let list = named.borrow_and_update().clone();
                let Some(sisters) = sisters.upgrade() else {
                    return;
                };
                for address in list {
                    let _ = sisters.add(&address);
                }
            }
        });
        Ok(())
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

    /// Asks a sister to connect to a website and sends it `first`. The receiver learns whether the
    /// sister did: it declines what is not close to it. `None` while it cannot be reached.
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
        let (mut tunnel, reached) = pool.start_stream(host, port).await.ok()?;
        tunnel.send_data(first).await.ok()?;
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

/// The ways that won for the websites of one device.
#[derive(Default)]
pub(crate) struct KnownExits(Mutex<HashMap<String, (Way, Instant)>>);

impl KnownExits {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, (Way, Instant)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn get(&self, host: &str) -> Option<Way> {
        let (way, since) = *self.lock().get(host)?;
        (since.elapsed() < REMEMBERED_FOR).then_some(way)
    }

    pub(crate) fn remember(&self, host: &str, way: Way) {
        let mut known = self.lock();
        if known.len() >= MAX_REMEMBERED {
            known.retain(|_, (_, since)| since.elapsed() < REMEMBERED_FOR);
        }
        if known.len() < MAX_REMEMBERED {
            known.insert(host.to_string(), (way, Instant::now()));
        }
    }

    pub(crate) fn forget(&self, host: &str) {
        self.lock().remove(host);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_relay_never_joins_itself_or_one_relay_twice() {
        let own = Some("203.0.113.7");
        let sisters = Sisters::start(&["wss://b.example/mux".into()], own, "token").unwrap();
        for address in ["wss://b.example/mux", "wss://203.0.113.7/mux"] {
            sisters.add(address).unwrap();
        }
        assert_eq!(sisters.names().unwrap(), "wss://b.example/mux");
        assert!(sisters.add("ws://b.example/mux").is_err());
        assert_eq!(sister_address("2001:db8::1"), "wss://[2001:db8::1]/mux");
    }
}
