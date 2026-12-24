//! What Direct Mode knows: the network it is on, and what it counted.

use serde::Serialize;
use skymux_core::{DiagnosticBundle, PoolMetrics};
use skymux_net::{Radio, RadioNudge};
use std::collections::HashMap;
use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use tokio::net::{lookup_host, TcpStream};
use tokio::sync::watch;
use tokio::task::AbortHandle;

/// Longest wait before racing another attempt; the kernel would resend a lost SYN after 1 s.
pub(super) const MAX_HEDGE_DELAY: Duration = Duration::from_millis(400);

pub(super) type LookupResult = std::result::Result<Vec<IpAddr>, String>;
pub(super) type LookupFuture = Pin<Box<dyn Future<Output = std::io::Result<Vec<IpAddr>>> + Send>>;
pub(super) type Resolver = Box<dyn Fn(String) -> LookupFuture + Send + Sync>;

pub(super) struct CachedDns {
    pub(super) addrs: Vec<IpAddr>,
    pub(super) resolved_at: Instant,
    pub(super) private: bool,
}

pub(super) struct Spare {
    pub(super) stream: TcpStream,
    pub(super) opened_at: Instant,
}

/// Everything learned from the current network, so a network change can drop it in one step.
#[derive(Default)]
pub(super) struct NetworkState {
    /// Bumped on every network change; results from work started before it are discarded.
    pub(super) generation: u64,
    pub(super) dns: HashMap<String, CachedDns>,
    pub(super) lookups: HashMap<String, watch::Receiver<Option<LookupResult>>>,
    pub(super) spares: HashMap<(String, u16), Spare>,
    pub(super) connect_ewma: Option<Duration>,
    pub(super) prefer_v4_until: Option<Instant>,
    /// The radio has been told whether this network is Wi-Fi.
    radio_told: bool,
}

/// What only Direct Mode counts.
#[derive(Debug, Clone, Serialize)]
pub struct DirectCounters {
    pub dns_cache_hits: u64,
    pub dns_cache_misses: u64,
    pub failed_dials: u64,
}

/// Standalone no-relay accelerator:
/// - DNS cache that answers from memory while refreshing in the background
/// - Hedged TCP dialing across every address, so one lost SYN or dead address costs
///   a fraction of a second instead of a kernel retransmit or timeout
/// - The losing connection of a race is kept briefly for the next request to the same host
///
/// Every address is checked before it is dialed; `destination.rs` has the rules.
pub struct DirectAccelerator {
    pub(super) resolver: Resolver,
    pub(super) allow_loopback: bool,
    pub(super) network: Mutex<NetworkState>,
    pub(super) max_hedge_delay: Duration,
    pub(super) started_at: Instant,
    pub(super) dns_hits: AtomicU64,
    pub(super) dns_misses: AtomicU64,
    pub(super) hedged_wins: AtomicU64,
    pub(super) streams_opened: AtomicU64,
    pub(super) failed_dials: AtomicU64,
    pub(super) bytes_tx: AtomicU64,
    pub(super) bytes_rx: AtomicU64,
    pub(super) radio: Arc<Radio>,
    radio_task: OnceLock<AbortHandle>,
}

impl Drop for DirectAccelerator {
    fn drop(&mut self) {
        if let Some(task) = self.radio_task.get() {
            task.abort();
        }
    }
}

impl Default for DirectAccelerator {
    fn default() -> Self {
        Self::new()
    }
}

impl DirectAccelerator {
    pub fn new() -> Self {
        Self::with_hedge_delay(MAX_HEDGE_DELAY)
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

    pub(super) fn with_resolver(max_hedge_delay: Duration, resolver: Resolver) -> Self {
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
            radio: Arc::default(),
            radio_task: OnceLock::new(),
        }
    }

    /// Let clients reach services on this device. Only for tests and local benchmarks: with this
    /// on, any website can reach them too, by pointing its own name at 127.0.0.1.
    pub fn allow_loopback(mut self) -> Self {
        self.allow_loopback = true;
        self
    }

    pub(super) fn network(&self) -> MutexGuard<'_, NetworkState> {
        // No code path leaves the state half-updated, so a poisoned lock is still usable.
        self.network.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Something was sent to a site, so have the radio on when the answer comes.
    pub(super) fn sent(&self) {
        // Sites differ in distance, and the nearest ones answer before the average.
        let round_trip = self.network().connect_ewma.unwrap_or_default() * 3 / 4;
        self.radio.expect_answer(round_trip, true);
    }

    /// A connection works, which shows whether this network is Wi-Fi.
    pub(super) fn connected(&self, stream: &TcpStream) {
        if std::mem::replace(&mut self.network().radio_told, true) {
            return;
        }
        let ends = stream
            .local_addr()
            .and_then(|l| Ok((l, stream.peer_addr()?)));
        // Without it, answers may come a little later.
        let nudge = ends.and_then(|(local, peer)| RadioNudge::new(local.ip(), peer.ip()));
        self.radio.set_network(nudge.unwrap_or_default());
        self.radio_task.get_or_init(|| {
            let radio = self.radio.clone();
            tokio::spawn(async move { radio.run().await }).abort_handle()
        });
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
        self.radio.set_network(None);
    }

    /// The network itself counts as one healthy connection; nothing here applies to carriers.
    pub fn metrics(&self) -> PoolMetrics {
        let connect = self.network().connect_ewma.unwrap_or_default();
        PoolMetrics {
            target_carriers: 1,
            live_carriers: 1,
            healthy_carriers: 1,
            avg_rtt_ms: (connect.as_secs_f64() * 10_000.0).round() / 10.0,
            hedged_failovers: self.hedged_wins.load(Ordering::Relaxed),
            total_streams_opened: self.streams_opened.load(Ordering::Relaxed),
            bytes_tx: self.bytes_tx.load(Ordering::Relaxed),
            bytes_rx: self.bytes_rx.load(Ordering::Relaxed),
            radio_nudges: self.radio.nudges(),
            ..PoolMetrics::default()
        }
    }

    pub fn counters(&self) -> DirectCounters {
        DirectCounters {
            dns_cache_hits: self.dns_hits.load(Ordering::Relaxed),
            dns_cache_misses: self.dns_misses.load(Ordering::Relaxed),
            failed_dials: self.failed_dials.load(Ordering::Relaxed),
        }
    }

    pub fn diagnostic_bundle(&self) -> DiagnosticBundle {
        DiagnosticBundle::new(self.started_at, self.metrics())
    }
}
