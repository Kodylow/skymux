//! What Direct Mode knows: the network it is on, and what it counted.

use super::answers::Answers;
use crate::names::{look_up_here, FastNames};
use serde::Serialize;
use skymux_core::{DiagnosticBundle, PoolMetrics};
use skymux_net::{Radio, RadioNudge};
use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::sync::{watch, Notify};
use tokio::task::AbortHandle;
use tracing::info;

/// Longest wait before racing another attempt; the kernel would resend a lost SYN after 1 s.
pub(super) const MAX_HEDGE_DELAY: Duration = Duration::from_millis(400);

pub(super) type LookupResult = std::result::Result<Vec<IpAddr>, String>;
pub(super) type LookupFuture = Pin<Box<dyn Future<Output = std::io::Result<Vec<IpAddr>>> + Send>>;
pub(super) type Resolver = Box<dyn Fn(Name) -> LookupFuture + Send + Sync>;

/// A name to look up.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Name {
    pub(super) host: String,
    /// Whether to believe only this device's own name server, however slow it is.
    pub(super) is_local: bool,
}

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
    pub(super) dns: HashMap<Name, CachedDns>,
    pub(super) lookups: HashMap<Name, watch::Receiver<Option<LookupResult>>>,
    pub(super) spares: HashMap<(String, u16), Spare>,
    pub(super) connect_ewma: Option<Duration>,
    /// How long websites take to answer the start of encryption. Most planes with a high satellite
    /// answer a connection themselves within milliseconds, so opening one says nothing there.
    pub(super) answer_ewma: Option<Duration>,
    /// The same answers, to tell how far away the internet is.
    pub(super) answers: Answers,
    pub(super) prefer_v4_until: Option<Instant>,
    /// The radio has been told whether this network is Wi-Fi.
    radio_told: bool,
}

impl NetworkState {
    /// One trip to a website and back.
    pub(super) fn round_trip(&self) -> Duration {
        let answer = self.answer_ewma.unwrap_or_default();
        answer.max(self.connect_ewma.unwrap_or_default())
    }
}

/// `sample` counts for a quarter, so that one slow site doesn't make the whole network look slow.
pub(super) fn smoothed(before: Option<Duration>, sample: Duration) -> Duration {
    before.map_or(sample, |before| (before * 3 + sample) / 4)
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
    /// Whether `resolver` may believe a public server over this device's own.
    uses_public_names: AtomicBool,
    pub(super) allow_loopback: bool,
    /// Whether browsers are better off without Direct Mode here.
    pub(super) is_far: watch::Sender<bool>,
    has_extension: AtomicBool,
    /// Another program has the port that browsers were told to use.
    pub(super) lost_port: AtomicBool,
    pub(super) network: Mutex<NetworkState>,
    left: Notify,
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
            Box::new(|name| Box::pin(async move { look_up_here(&name.host).await })),
        )
    }

    /// Looks names up at `server`, a public name server, for networks whose own is slow. That server
    /// learns which sites are opened, and filters in the network's own server are skipped. Without
    /// HTTPS nothing would notice a wrong address, so port 80 still uses the network's own server.
    pub fn with_name_server(server: SocketAddr) -> Self {
        let names = Arc::new(FastNames::new(server));
        let resolver: Resolver = Box::new(move |name| {
            let names = names.clone();
            Box::pin(async move {
                if name.is_local {
                    look_up_here(&name.host).await
                } else {
                    names.look_up(&name.host).await
                }
            })
        });
        let accel = Self::with_resolver(MAX_HEDGE_DELAY, resolver);
        accel.use_public_names(true);
        accel
    }

    /// Stop or start using the server of [`Self::with_name_server`]. Without one it does nothing.
    /// Answers are kept apart, so none of the public server's are used after a stop.
    pub fn use_public_names(&self, on: bool) {
        self.uses_public_names.store(on, Ordering::Relaxed);
        self.judge_distance();
    }

    /// The SkyMux extension runs in a browser here. It loads pages ahead and has to see what arrives, so
    /// browsers stay.
    pub fn extension_is_there(&self) {
        if !self.has_extension.swap(true, Ordering::Relaxed) {
            self.judge_distance();
        }
    }

    pub(crate) fn has_lost_port(&self) -> bool {
        self.lost_port.load(Ordering::Relaxed)
    }

    /// Updates `is_far` from the answers so far. Fast names are a reason of their own for browsers to
    /// stay.
    pub(super) fn judge_distance(&self) {
        // Held until the end, so that an old verdict can't replace the one for a new network.
        let net = self.network();
        let is_far = net.answers.are_far()
            && !self.uses_public_names()
            && !self.has_extension.load(Ordering::Relaxed);
        if self.is_far.send_replace(is_far) != is_far {
            info!(is_far, "how far away the internet is");
        }
    }

    pub(super) fn uses_public_names(&self) -> bool {
        self.uses_public_names.load(Ordering::Relaxed)
    }

    pub(super) fn name(&self, host: &str, port: u16) -> Name {
        Name {
            host: host.to_string(),
            is_local: port == 80 || !self.uses_public_names(),
        }
    }

    pub(super) fn with_resolver(max_hedge_delay: Duration, resolver: Resolver) -> Self {
        Self {
            resolver,
            uses_public_names: AtomicBool::new(false),
            allow_loopback: false,
            is_far: watch::Sender::new(false),
            has_extension: AtomicBool::new(false),
            lost_port: AtomicBool::new(false),
            network: Mutex::new(NetworkState::default()),
            left: Notify::new(),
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

    /// On a network that says every site is at `address`, or never answers.
    #[cfg(test)]
    pub(crate) fn with_answer(address: Option<IpAddr>) -> Self {
        let resolver = move |_| -> LookupFuture {
            Box::pin(async move {
                match address {
                    Some(address) => Ok(vec![address]),
                    None => std::future::pending().await,
                }
            })
        };
        Self::with_resolver(MAX_HEDGE_DELAY, Box::new(resolver))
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
        let round_trip = self.network().round_trip() * 3 / 4;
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
    /// network. Never blocks on I/O and is safe from any thread. Open connections are left alone,
    /// except by whoever waits for [`network_left`](Self::network_left).
    pub fn network_changed(&self) {
        let mut net = self.network();
        *net = NetworkState {
            generation: net.generation + 1,
            ..NetworkState::default()
        };
        drop(net);
        self.judge_distance();
        self.radio.set_network(None);
        self.left.notify_waiters();
    }

    /// Returns at the next [`network_changed`](Self::network_changed).
    pub(crate) async fn network_left(&self) {
        self.left.notified().await;
    }

    /// The network itself counts as one healthy connection; nothing here applies to carriers.
    pub fn metrics(&self) -> PoolMetrics {
        let round_trip = self.network().round_trip();
        PoolMetrics {
            target_carriers: 1,
            live_carriers: 1,
            healthy_carriers: 1,
            avg_rtt_ms: (round_trip.as_secs_f64() * 10_000.0).round() / 10.0,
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
