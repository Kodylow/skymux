//! What the pool keeps, and the small steps that change it. Everything else in this folder builds
//! on this.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Result};
use ring::rand::{SecureRandom, SystemRandom};
use rustls::pki_types::ServerName;
use rustls::ClientConfig;
use skymux_proto::calls::CallPath;
use skymux_proto::Network;
use tokio::sync::{watch, Mutex, Notify, RwLock};
use tokio::time::Instant;
use tracing::{info, warn};

use crate::activity::{Activity, Demand};
use crate::calls::CallLink;
use crate::carrier::Carrier;
use crate::config::{is_ws_url, ExtraNetwork, PoolConfig};
use crate::metrics::{AbProbeRun, DiagnosticEvent};
use crate::redaction::scrub_endpoint_identifiers;
use crate::stream::StreamTable;

use super::failure::LastFailure;
use super::link::Link;
use super::relay::Relay;

/// The slot whose packets are always small.
pub(super) const SMALL_PACKET_SLOT: usize = 2;
/// How much longer the carrier with small packets must have heard from the relay than one that died.
const PACKET_SIZE_PROOF: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(super) struct Calls {
    pub(super) path: Option<(CallPath, CallLink)>,
    /// Ids of every path so far. Starting one over would encrypt two packets under one number.
    pub(super) known: HashSet<[u8; 8]>,
}

pub struct CarrierPool {
    pub(super) config: PoolConfig,
    pub(super) tls_config: Option<Arc<ClientConfig>>,
    pub(super) server_name: ServerName<'static>,
    /// The relay in use: the configured one, or a sister that is nearer.
    pub(super) relay: std::sync::Mutex<Arc<Relay>>,
    /// Every relay this pool has used or compared, by address.
    pub(super) relays: std::sync::Mutex<HashMap<String, Arc<Relay>>>,
    /// The relays that the configured one named.
    pub(super) sisters: watch::Sender<Vec<Arc<str>>>,
    /// Tunnels to the relay in use that wait for a carrier.
    pub(super) prepared: std::sync::Mutex<Vec<Link>>,
    pub(super) carriers: Arc<RwLock<HashMap<usize, Arc<Carrier>>>>,
    pub(super) rr: AtomicU64,
    pub(super) total_streams_opened: AtomicU64,
    pub(super) blackhole_evictions: Arc<AtomicU64>,
    pub(super) hedged_failovers: Arc<AtomicU64>,
    pub(super) edge_requests: AtomicU64,
    pub(super) edge_cache_hits: AtomicU64,
    pub(super) zstd_raw_bytes: AtomicU64,
    pub(super) zstd_wire_bytes: AtomicU64,
    pub(super) bytes_tx: Arc<AtomicU64>,
    pub(super) bytes_rx: Arc<AtomicU64>,
    pub(super) started_at: Instant,
    pub(super) started_at_unix_ms: u64,
    /// Every open stream, on whichever carrier.
    pub(super) streams: Arc<StreamTable>,
    /// Names this pool to the relay, which lets its carriers take over each other's streams.
    pub(super) session: std::sync::Mutex<[u8; 16]>,
    pub(super) next_lane: AtomicU32,
    /// The relay has answered on this session.
    pub(super) session_known: AtomicBool,
    /// The relay said so on some connection. It cannot take that back while this pool runs, or it
    /// could switch to reading pages in the middle of a flight.
    pub(super) offers_sealed_express: watch::Sender<bool>,
    /// Where calls go, if the relay carries them.
    pub(super) calls: std::sync::Mutex<Calls>,
    /// The device changed network since, so that path has to be tried again.
    pub(super) calls_moved: AtomicBool,
    /// Since when there has been no carrier at all.
    pub(super) cut_off_since: Mutex<Option<Instant>>,
    /// Carriers that stalled and were replaced, kept while their streams may still recover.
    pub(super) draining: Mutex<Vec<Arc<Carrier>>>,
    /// Signalled when carriers become usable, stall or are given up on.
    pub(super) carriers_changed: Notify,
    /// Bumped to cut reconnect waits short.
    pub(super) redial: watch::Sender<u64>,
    /// Bumped when the device changes network, to abandon dials bound to the old one.
    pub(super) network_epoch: watch::Sender<u64>,
    /// Wakes the watchdog ahead of its next heartbeat.
    pub(super) heartbeat_wake: Notify,
    /// Signalled per carrier slot when its carrier goes quiet for too long.
    pub(super) stalled: Vec<Notify>,
    /// Signalled when there is another port to try.
    pub(super) ports_learned: Notify,
    /// The main network loses large packets, so new connections stay below that size.
    pub(super) small_packets: AtomicBool,
    /// When the watchdog last looked at the time of day, which goes on while the device sleeps.
    pub(super) last_awake: std::sync::Mutex<SystemTime>,
    pub(super) demand: Demand,
    pub(super) extra: watch::Sender<Option<ExtraNetwork>>,
    /// Bytes the extra network has carried.
    pub(super) extra_used: AtomicU64,
    /// Never changes. See [`network_epoch`](Self::network_epoch).
    pub(super) extra_epoch: watch::Sender<u64>,
    /// Where `extra_used` turns the extra network off.
    pub(super) extra_limit: AtomicU64,
    pub(super) last_failure: LastFailure,
    /// The relay has answered a ping since the pool started or the network changed.
    pub(super) accepted: AtomicBool,
    pub(super) activity: Arc<Activity>,
    pub(super) events: Mutex<VecDeque<DiagnosticEvent>>,
    pub(super) ab_probes: Mutex<VecDeque<AbProbeRun>>,
}

pub(super) fn random_session() -> Result<[u8; 16]> {
    let mut session = [0; 16];
    SystemRandom::new()
        .fill(&mut session)
        .map_err(|_| anyhow!("no secure random numbers available"))?;
    Ok(session)
}

impl CarrierPool {
    pub(super) fn session(&self) -> [u8; 16] {
        *self
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn relay(&self) -> Arc<Relay> {
        self.relay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(super) fn relay_at(&self, address: &str) -> Arc<Relay> {
        let mut relays = self
            .relays
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        relays
            .entry(address.to_string())
            .or_insert_with(|| Arc::new(Relay::new(address)))
            .clone()
    }

    /// Forgets which ports worked, because the device is on another network.
    pub(super) fn forget_ports(&self) {
        let relays = self
            .relays
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for relay in relays.values() {
            relay.ports.forget_records();
        }
    }

    /// Looks up every relay again next time on `network`.
    pub(super) fn forget_relay_addrs(&self, network: Network) {
        let relays = self
            .relays
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for relay in relays.values() {
            relay.addrs(network).forget();
        }
    }

    pub(super) fn take_prepared(&self) -> Option<Link> {
        self.prepared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop()
    }

    pub(super) fn drop_prepared(&self) {
        while self.take_prepared().is_some() {}
    }

    /// The relay in use has no session `lost`, or must have forgotten it by now. Nobody knows what
    /// became of its streams, so they end here too.
    pub(super) async fn start_new_session(&self, lost: [u8; 16], why: &str) {
        let Ok(new) = random_session() else { return };
        {
            let mut session = self
                .session
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Every carrier hears about it, but only the first one acts.
            if *session != lost {
                return;
            }
            *session = new;
            self.session_known.store(false, Ordering::Relaxed);
        }
        self.streams.reset_all();
        self.streams.outbox.repeat_call();
        self.record_event("session_lost", None, why).await;
    }

    /// Which network the carrier in slot `idx` uses. The slots after the usual ones are for the
    /// extra network.
    pub(super) fn network_of(&self, idx: usize) -> Network {
        if idx <= self.config.num_carriers {
            Network::Main
        } else {
            Network::Extra
        }
    }

    pub fn config(&self) -> &PoolConfig {
        &self.config
    }

    pub async fn record_event(
        &self,
        kind: impl Into<String>,
        carrier_id: Option<usize>,
        detail: impl Into<String>,
    ) {
        let ts_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let mut evs = self.events.lock().await;
        if evs.len() >= 256 {
            evs.pop_front();
        }
        evs.push_back(DiagnosticEvent {
            ts_unix_ms,
            kind: kind.into(),
            carrier_id,
            detail: scrub_endpoint_identifiers(&detail.into()),
        });
    }

    /// Count a stalled carrier going out of use. One that is drained first counts then.
    pub(super) async fn record_eviction(&self, c: &Carrier) {
        warn!(
            carrier = c.id,
            "blackhole watchdog replacing stalled carrier"
        );
        self.blackhole_evictions.fetch_add(1, Ordering::Relaxed);
        if self.lost_its_large_packets(c).await {
            self.use_small_packets().await;
        }
        self.record_event(
            "blackhole_evict",
            Some(c.id),
            "watchdog replaced stalled carrier",
        )
        .await;
    }

    /// Stop sending large packets on this network, because it loses them.
    pub(super) async fn use_small_packets(&self) {
        if !self.small_packets.swap(true, Ordering::Relaxed) {
            self.record_event("small_packets", None, "this network loses large packets")
                .await;
        }
    }

    /// Whether stalled `c` may have died of its packet size: none of its large packets ever arrived,
    /// while the carrier with small ones still hears from the relay.
    async fn lost_its_large_packets(&self, c: &Carrier) -> bool {
        if c.network != Network::Main || c.got_large_packet() != Some(false) {
            return false;
        }
        let small = self.carriers.read().await.get(&SMALL_PACKET_SLOT).cloned();
        let Some(small) = small.filter(|small| small.id != c.id) else {
            return false;
        };
        let last_heard = c.load.lock().await.last_rx;
        let small = small.load.lock().await;
        small.rtt_sampled && small.last_rx > last_heard + PACKET_SIZE_PROOF
    }

    /// Make a connected carrier available to new streams.
    pub(super) async fn register(&self, carrier: Arc<Carrier>) {
        let (idx, rtt_ms) = (carrier.id, carrier.load.lock().await.ewma_rtt_ms);
        self.carriers.write().await.insert(idx, carrier);
        info!(carrier = idx, rtt_ms = rtt_ms as u64, "carrier ready");
        self.carriers_changed.notify_waiters();
        // A WebSocket relay has checked the token by now, so the other slots can dial. An
        // mTLS relay may still refuse the certificate: they wait for its first answer.
        if is_ws_url(&self.config.relay_addr) {
            self.redial_now();
        }
        // Measure the real round trip now, not one heartbeat from now.
        self.heartbeat_wake.notify_one();
    }

    /// Kill `carrier` and drop it from the pool, unless its slot already has a successor.
    pub(super) async fn retire(&self, carrier: &Arc<Carrier>) {
        carrier.mark_dead().await;
        let mut carriers = self.carriers.write().await;
        if carriers
            .get(&carrier.id)
            .is_some_and(|c| Arc::ptr_eq(c, carrier))
        {
            carriers.remove(&carrier.id);
        }
        drop(carriers);
        self.draining
            .lock()
            .await
            .retain(|c| !Arc::ptr_eq(c, carrier));
        self.carriers_changed.notify_waiters();
    }

    /// Take `carrier` out of use but leave what is on it a chance to arrive.
    pub(super) async fn drain(&self, carrier: Arc<Carrier>) {
        self.draining.lock().await.push(carrier.clone());
        self.carriers.write().await.remove(&carrier.id);
    }

    /// Carriers in use, then those being drained.
    pub(super) async fn all_carriers(&self) -> Vec<Arc<Carrier>> {
        let mut all: Vec<_> = self.carriers.read().await.values().cloned().collect();
        all.extend(self.draining.lock().await.iter().cloned());
        all
    }

    /// The relay answered a ping, so it is reachable and accepts this device.
    pub(super) fn relay_answered(&self) {
        if self.last_failure.clear() || !self.accepted.swap(true, Ordering::Relaxed) {
            self.redial_now();
        }
    }

    /// Cut reconnect waits short, down to their floor.
    pub(super) fn redial_now(&self) {
        self.redial.send_modify(|n| *n += 1);
    }
}
