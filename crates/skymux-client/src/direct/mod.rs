//! Direct Mode: a local proxy that connects straight to each site, with no relay.

mod destination;
mod dial;
mod dns;
mod listeners;
#[cfg(test)]
mod tests;

pub use listeners::run_direct_listeners;

use serde::Serialize;
use std::collections::HashMap;
use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::net::{lookup_host, TcpStream};
use tokio::sync::watch;

type LookupResult = std::result::Result<Vec<IpAddr>, String>;
type LookupFuture = Pin<Box<dyn Future<Output = std::io::Result<Vec<IpAddr>>> + Send>>;
type Resolver = Box<dyn Fn(String) -> LookupFuture + Send + Sync>;

struct CachedDns {
    addrs: Vec<IpAddr>,
    resolved_at: Instant,
    private: bool,
}

struct Spare {
    stream: TcpStream,
    opened_at: Instant,
}

/// Everything learned from the current network, so a network change can drop it in one step.
#[derive(Default)]
struct NetworkState {
    /// Bumped on every network change; results from work started before it are discarded.
    generation: u64,
    dns: HashMap<String, CachedDns>,
    lookups: HashMap<String, watch::Receiver<Option<LookupResult>>>,
    spares: HashMap<(String, u16), Spare>,
    connect_ewma: Option<Duration>,
    prefer_v4_until: Option<Instant>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DirectMetrics {
    pub mode: String,
    pub live_carriers: usize,
    pub healthy_carriers: usize,
    pub target_carriers: usize,
    pub avg_rtt_ms: f64,
    pub hedged_failovers: u64,
    pub dns_cache_hits: u64,
    pub dns_cache_misses: u64,
    pub total_streams_opened: u64,
    pub failed_dials: u64,
    pub bytes_tx: u64,
    pub bytes_rx: u64,
    pub uptime_secs: u64,
}

/// Standalone no-relay accelerator:
/// - DNS cache that answers from memory while refreshing in the background
/// - Hedged TCP dialing across every address, so one lost SYN or dead address costs
///   a fraction of a second instead of a kernel retransmit or timeout
/// - The losing connection of a race is kept briefly for the next request to the same host
///
/// Every address is checked before it is dialed; `destination.rs` has the rules.
pub struct DirectAccelerator {
    resolver: Resolver,
    allow_loopback: bool,
    network: Mutex<NetworkState>,
    max_hedge_delay: Duration,
    started_at: Instant,
    dns_hits: AtomicU64,
    dns_misses: AtomicU64,
    hedged_wins: AtomicU64,
    streams_opened: AtomicU64,
    failed_dials: AtomicU64,
    bytes_tx: AtomicU64,
    bytes_rx: AtomicU64,
}

impl Default for DirectAccelerator {
    fn default() -> Self {
        Self::new()
    }
}

impl DirectAccelerator {
    pub fn new() -> Self {
        Self::with_hedge_delay(dial::MAX_HEDGE_DELAY)
    }

    /// `hedge_delay` is the longest wait before racing another attempt; a fast link uses less.
    pub fn with_hedge_delay(hedge_delay: Duration) -> Self {
        Self::with_resolver(
            hedge_delay,
            Box::new(|host| {
                Box::pin(async move {
                    let mut addrs = Vec::new();
                    for addr in lookup_host((host.as_str(), 0)).await? {
                        if !addrs.contains(&addr.ip()) {
                            addrs.push(addr.ip());
                        }
                    }
                    Ok(addrs)
                })
            }),
        )
    }

    fn with_resolver(max_hedge_delay: Duration, resolver: Resolver) -> Self {
        Self {
            resolver,
            allow_loopback: false,
            network: Mutex::new(NetworkState::default()),
            max_hedge_delay,
            started_at: Instant::now(),
            dns_hits: AtomicU64::new(0),
            dns_misses: AtomicU64::new(0),
            hedged_wins: AtomicU64::new(0),
            streams_opened: AtomicU64::new(0),
            failed_dials: AtomicU64::new(0),
            bytes_tx: AtomicU64::new(0),
            bytes_rx: AtomicU64::new(0),
        }
    }

    /// Let clients reach services on this device. Only for tests and local benchmarks: with this
    /// on, any website can reach them too, by pointing its own name at 127.0.0.1.
    pub fn allow_loopback(mut self) -> Self {
        self.allow_loopback = true;
        self
    }

    fn network(&self) -> MutexGuard<'_, NetworkState> {
        // No code path leaves the state half-updated, so a poisoned lock is still usable.
        self.network.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Forget everything learned from the previous network: DNS answers, lookups in progress,
    /// spare connections, timings and the IPv4 preference. Call it when the device changes
    /// network. Never blocks on I/O and is safe from any thread. Open connections are left alone.
    pub fn network_changed(&self) {
        let mut net = self.network();
        *net = NetworkState {
            generation: net.generation + 1,
            ..NetworkState::default()
        };
    }

    pub fn metrics(&self) -> DirectMetrics {
        let connect = self.network().connect_ewma.unwrap_or_default();
        DirectMetrics {
            mode: "direct".to_string(),
            live_carriers: 1,
            healthy_carriers: 1,
            target_carriers: 1,
            avg_rtt_ms: (connect.as_secs_f64() * 10_000.0).round() / 10.0,
            hedged_failovers: self.hedged_wins.load(Ordering::Relaxed),
            dns_cache_hits: self.dns_hits.load(Ordering::Relaxed),
            dns_cache_misses: self.dns_misses.load(Ordering::Relaxed),
            total_streams_opened: self.streams_opened.load(Ordering::Relaxed),
            failed_dials: self.failed_dials.load(Ordering::Relaxed),
            bytes_tx: self.bytes_tx.load(Ordering::Relaxed),
            bytes_rx: self.bytes_rx.load(Ordering::Relaxed),
            uptime_secs: self.started_at.elapsed().as_secs(),
        }
    }

    pub fn diagnostic_bundle(&self) -> serde_json::Value {
        serde_json::json!({
            "schema": "skymux-diagnostics-v1",
            "mode": "direct",
            "metrics": self.metrics(),
            "notes": "Standalone Direct Mode (local DNS cache + hedged direct TCP dialing, no relay)."
        })
    }
}
