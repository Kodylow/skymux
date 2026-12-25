//! What the pool keeps, and the small steps that change it. Everything else in this folder builds
//! on this.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Result};
use bytes::Bytes;
use ring::rand::{SecureRandom, SystemRandom};
use rustls::pki_types::ServerName;
use rustls::ClientConfig;
use skymux_net::{PacketSize, Radio};
use skymux_proto::calls::CallPath;
use skymux_proto::Network;
use tokio::sync::{watch, Mutex, Notify, RwLock};
use tokio::time::Instant;
use tracing::{info, warn};

use crate::activity::{Activity, Demand};
use crate::calls::CallLink;
use crate::carrier::Carrier;
use crate::config::{ExtraNetwork, PoolConfig};
use crate::metrics::{AbProbeRun, DiagnosticEvent};
use crate::pages::PageCount;
use crate::redaction::scrub_endpoint_identifiers;
use crate::stream::StreamTable;

use super::addrs::Relay;
use super::early::EarlyBytes;
use super::failure::LastFailure;
use super::link::Link;
use super::width::Width;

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
    /// The relay that this pool was set up with.
    pub(super) home: Relay,
    /// The relay in use: `home`, or a sister that is nearer.
    pub(super) relay: std::sync::Mutex<Relay>,
    /// The relays that the configured one named.
    pub(super) sisters: watch::Sender<Vec<Arc<str>>>,
    /// Tunnels to the relay in use that wait for a carrier.
    pub(super) prepared: std::sync::Mutex<Vec<Link>>,
    pub(super) carriers: Arc<RwLock<HashMap<usize, Arc<Carrier>>>>,
    pub(super) rr: AtomicU64,
    pub(super) total_streams_opened: AtomicU64,
    pub(super) pages: PageCount,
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
    /// Known once the relay has let this device in. It cannot take an offer back while this pool
    /// runs, or it could switch to reading pages in the middle of a flight.
    pub(super) offers_sealed_express: watch::Sender<Option<bool>>,
    /// Where calls go, if the relay carries them.
    pub(super) calls: std::sync::Mutex<Calls>,
    /// The device changed network since, so that path has to be tried again.
    pub(super) calls_moved: AtomicBool,
    /// Since when there has been no carrier at all.
    pub(super) cut_off_since: Mutex<Option<Instant>>,
    /// Carriers that stalled and were replaced, kept while their streams may still recover.
    pub(super) draining: Mutex<Vec<Arc<Carrier>>>,
    /// Signalled when carriers become usable, stall or are given up on.
    /// Signalled when there is another port to try.
    pub(super) ports_learned: Notify,
    pub(super) carriers_changed: Notify,
    /// Bumped to cut reconnect waits short.
    pub(super) redial: watch::Sender<u64>,
    /// How many dials began, so that those that begin together take turns.
    pub(super) dials: AtomicU32,
    /// Bumped when the device changes network, to abandon dials bound to the old one.
    pub(super) network_epoch: watch::Sender<u64>,
    /// Wakes the watchdog ahead of its next heartbeat.
    pub(super) heartbeat_wake: Notify,
    /// Signalled per carrier slot when its carrier goes quiet for too long.
    pub(super) stalled: Vec<Notify>,
    pub(super) width: Width,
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
    pub(super) early: Arc<EarlyBytes>,
    /// The newest one from the relay. Empty before the first.
    pub(super) lessons: watch::Sender<Bytes>,
    pub(super) last_failure: LastFailure,
    /// The relay has answered a ping since the pool started or the network changed.
    pub(super) accepted: AtomicBool,
    /// It has done so on any network, so it won't reject the pass now.
    pub(super) was_accepted: AtomicBool,
    pub(super) activity: Arc<Activity>,
    pub(super) radio: Arc<Radio>,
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

    pub(super) fn relay(&self) -> Relay {
        self.relay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// A tunnel that was opened ahead with packets of this size.
    pub(super) fn take_prepared(&self, packets: PacketSize) -> Option<Link> {
        let mut prepared = self
            .prepared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let which = prepared.iter().position(|link| link.packets == packets)?;
        Some(prepared.swap_remove(which))
    }

    pub(super) fn drop_prepared(&self) {
        self.prepared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    /// The relay forgot `lost`, or must have by now. Nobody knows what became of its streams, so they
    /// end here too.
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
        self.streams.outbox.repeat_tuning();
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
        self.record_event(
            "blackhole_evict",
            Some(c.id),
            "watchdog replaced stalled carrier",
        )
        .await;
    }

    /// Make a connected carrier available to new streams.
    pub(super) async fn register(&self, carrier: Arc<Carrier>) {
        let (idx, rtt_ms) = (carrier.id, carrier.load.lock().await.ewma_rtt_ms);
        self.carriers.write().await.insert(idx, carrier);
        info!(carrier = idx, rtt_ms = rtt_ms as u64, "carrier ready");
        self.carriers_changed.notify_waiters();
        // Measure the real round trip now, not one heartbeat from now.
        self.heartbeat_wake.notify_one();
    }

    /// Whether some carrier is past the relay's door.
    pub(super) async fn is_let_in(&self) -> bool {
        let carriers = self.carriers.read().await;
        let is_in = carriers.values().any(|c| c.is_healthy() && c.is_let_in());
        is_in
    }

    /// The relay opened a WebSocket, so it has checked the token and the other slots can dial. An
    /// mTLS relay may still refuse the certificate: they wait for its first answer to a ping.
    pub(super) fn relay_let_us_in(&self, offers_sealed_express: bool) {
        self.offers_sealed_express
            .send_modify(|known| *known = Some(*known == Some(true) || offers_sealed_express));
        self.carriers_changed.notify_waiters();
        self.redial_now();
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
        self.was_accepted.store(true, Ordering::Relaxed);
        if self.last_failure.clear() || !self.accepted.swap(true, Ordering::Relaxed) {
            self.redial_now();
        }
    }

    /// Cut reconnect waits short, down to their floor.
    pub(super) fn redial_now(&self) {
        self.redial.send_modify(|n| *n += 1);
    }
}
