//! Relays that share this one's token and stand somewhere else.

use anyhow::Result;
use bytes::Bytes;
use skymux_core::{CarrierPool, MuxStream, PoolConfig};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

/// Connections kept open to each sister, out of the few hundred that it accepts.
const CARRIERS: usize = 4;
/// Websites move, and so do the paths to them.
const REMEMBERED_FOR: Duration = Duration::from_secs(600);
const MAX_REMEMBERED: usize = 256;

pub(crate) struct Sisters {
    pools: Vec<Arc<CarrierPool>>,
}

impl Sisters {
    /// Connects to every relay in `addresses` and stays connected. `None` without any.
    pub(crate) fn start(addresses: &[String], token: &str) -> Result<Option<Arc<Self>>> {
        let pools = addresses
            .iter()
            .map(|address| {
                let mut config = PoolConfig::default();
                config.relay_addr = address.clone();
                config.num_carriers = CARRIERS;
                config.optimistic_open = true;
                config.priority_scheduling = true;
                config.blackhole_watchdog = true;
                config.auth_token = Some(token.to_string());
                config.from_sister = true;
                CarrierPool::start_ws(config)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok((!pools.is_empty()).then(|| Arc::new(Self { pools })))
    }

    pub(crate) fn count(&self) -> usize {
        self.pools.len()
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
        let pool = &self.pools[sister];
        if !pool.has_carrier().await {
            return None;
        }
        let (mut tunnel, reached) = pool.start_stream(host, port).await.ok()?;
        tunnel.send_data(first).await.ok()?;
        Some((tunnel, reached))
    }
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
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, (Way, Instant)>> {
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
