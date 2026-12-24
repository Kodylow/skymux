//! DNS answers served from memory and refreshed in the background.

use super::accelerator::{CachedDns, DirectAccelerator, LookupResult, Name, NetworkState};
use super::destination::{embedded_ipv4, is_private_network};
use anyhow::{anyhow, Result};
use skymux_net::EgressPolicy;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// An answer younger than this is used as is.
pub(super) const DNS_FRESH: Duration = Duration::from_secs(60);
/// An older answer, up to this age, is still used at once while a new lookup runs behind it.
pub(super) const DNS_STALE: Duration = Duration::from_secs(600);
/// Private answers for public names usually come from a cabin login page, so drop them quickly.
pub(super) const DNS_PRIVATE_TTL: Duration = Duration::from_secs(5);
const DNS_TIMEOUT: Duration = Duration::from_secs(10);
const DNS_MAX_ENTRIES: usize = 1024;

impl DirectAccelerator {
    /// Resolve `host`, reporting whether the answer came from the cache.
    pub(super) async fn resolve(
        self: &Arc<Self>,
        host: &str,
        port: u16,
    ) -> Result<(Vec<IpAddr>, bool)> {
        let name = self.name(host, port);
        let mut lookup = {
            let mut net = self.network();
            if let Some(entry) = net.dns.get(&name) {
                let age = entry.resolved_at.elapsed();
                let (fresh, usable) = if entry.private {
                    (DNS_PRIVATE_TTL, DNS_PRIVATE_TTL)
                } else {
                    (DNS_FRESH, DNS_STALE)
                };
                if age < usable {
                    let addrs = entry.addrs.clone();
                    if age >= fresh {
                        self.start_lookup(&mut net, &name);
                    }
                    self.dns_hits.fetch_add(1, Ordering::Relaxed);
                    return Ok((addrs, true));
                }
            }
            self.dns_misses.fetch_add(1, Ordering::Relaxed);
            self.start_lookup(&mut net, &name)
        };
        let done = tokio::time::timeout(DNS_TIMEOUT, lookup.wait_for(Option::is_some))
            .await
            .map_err(|_| anyhow!("DNS lookup timed out for {host}"))?
            .map_err(|_| anyhow!("DNS lookup for {host} was cancelled"))?;
        match done.as_ref() {
            Some(Ok(addrs)) => Ok((addrs.clone(), false)),
            Some(Err(e)) => Err(anyhow!("DNS lookup failed for {host}: {e}")),
            None => unreachable!("wait_for returned before the lookup finished"),
        }
    }

    pub(crate) async fn resolve_allowed(
        self: &Arc<Self>,
        host: &str,
        port: u16,
    ) -> Result<Vec<IpAddr>> {
        let (addrs, _) = self.resolve(host, port).await?;
        self.allowed_addrs(&addrs, port)
    }

    /// Whether the current network answers `host` with private addresses only, as it does for
    /// services on board the plane.
    pub(crate) async fn is_on_board(self: &Arc<Self>, host: &str) -> bool {
        match self.resolve(host, 80).await {
            Ok((addrs, _)) => addrs
                .iter()
                .all(|ip| is_private_network(embedded_ipv4(*ip))),
            Err(_) => false,
        }
    }

    /// Join the lookup already running for `name`, or start one. It runs in its own task, so it
    /// still fills the cache if the connection that asked for it goes away.
    fn start_lookup(
        self: &Arc<Self>,
        net: &mut NetworkState,
        name: &Name,
    ) -> watch::Receiver<Option<LookupResult>> {
        if let Some(running) = net.lookups.get(name) {
            return running.clone();
        }
        let (tx, rx) = watch::channel(None);
        net.lookups.insert(name.clone(), rx.clone());
        let (accel, name, generation) = (self.clone(), name.clone(), net.generation);
        tokio::spawn(async move {
            let result = match (accel.resolver)(name.clone()).await {
                Ok(addrs) if addrs.is_empty() => Err("no addresses".to_string()),
                Ok(addrs) => Ok(addrs),
                Err(e) => Err(e.to_string()),
            };
            {
                let mut net = accel.network();
                if net.generation == generation {
                    net.lookups.remove(&name);
                    if let Ok(addrs) = &result {
                        net.insert_dns(name, addrs.clone());
                    }
                }
            }
            let _ = tx.send(Some(result));
        });
        rx
    }
}

impl NetworkState {
    fn insert_dns(&mut self, name: Name, addrs: Vec<IpAddr>) {
        if self.dns.len() >= DNS_MAX_ENTRIES && !self.dns.contains_key(&name) {
            let oldest = self.dns.iter().min_by_key(|(_, v)| v.resolved_at);
            if let Some(key) = oldest.map(|(k, _)| k.clone()) {
                self.dns.remove(&key);
            }
        }
        let public = EgressPolicy::default();
        let private = addrs.iter().any(|ip| {
            public
                .check_addr(SocketAddr::new(embedded_ipv4(*ip), 0))
                .is_err()
        });
        self.dns.insert(
            name,
            CachedDns {
                addrs,
                resolved_at: Instant::now(),
                private,
            },
        );
    }
}
