use crate::config::RelayConfig;
use skymux_net::rate_limit_key;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::IpAddr;
use std::sync::{Arc, Mutex as SyncMutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::{oneshot, Mutex, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

struct FailureRecord {
    failures: u32,
    last_failure: Instant,
    blocked_until: Option<Instant>,
}

pub(crate) struct IpAuthRateLimiter {
    failure_threshold: u32,
    backoff_base_ms: u64,
    backoff_max_ms: u64,
    window: Duration,
    max_entries: usize,
    entries: Mutex<HashMap<IpAddr, FailureRecord>>,
}

impl IpAuthRateLimiter {
    pub(crate) fn from_config(config: &RelayConfig) -> Self {
        Self {
            failure_threshold: config.auth_failure_threshold.max(1),
            backoff_base_ms: config.auth_backoff_base_ms.max(1),
            backoff_max_ms: config
                .auth_backoff_max_ms
                .max(config.auth_backoff_base_ms.max(1)),
            window: Duration::from_secs(config.auth_rate_limit_window_secs.max(1)),
            max_entries: config.auth_rate_limit_max_entries.max(1),
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) async fn check(&self, ip: IpAddr) -> std::result::Result<(), Duration> {
        let key = rate_limit_key(ip);
        let now = Instant::now();
        let map = self.entries.lock().await;
        if let Some(rec) = map.get(&key) {
            if let Some(until) = rec.blocked_until {
                if now < until {
                    return Err(until.saturating_duration_since(now));
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn record_failure(&self, ip: IpAddr) -> Option<Duration> {
        let key = rate_limit_key(ip);
        let now = Instant::now();
        let mut map = self.entries.lock().await;
        if !map.contains_key(&key) && map.len() >= self.max_entries {
            map.retain(|_, rec| {
                now.duration_since(rec.last_failure) <= self.window
                    || rec.blocked_until.is_some_and(|u| u > now)
            });
            while map.len() >= self.max_entries {
                if let Some(oldest_ip) = map
                    .iter()
                    .min_by_key(|(_, rec)| rec.last_failure)
                    .map(|(k, _)| *k)
                {
                    map.remove(&oldest_ip);
                } else {
                    break;
                }
            }
        }
        let rec = map.entry(key).or_insert(FailureRecord {
            failures: 0,
            last_failure: now,
            blocked_until: None,
        });
        if now.duration_since(rec.last_failure) > self.window {
            rec.failures = 0;
            rec.blocked_until = None;
        }
        rec.failures = rec.failures.saturating_add(1);
        rec.last_failure = now;
        if rec.failures >= self.failure_threshold {
            let shift = (rec.failures - self.failure_threshold).min(10);
            let backoff_ms = self
                .backoff_base_ms
                .saturating_mul(1u64 << shift)
                .min(self.backoff_max_ms);
            let dur = Duration::from_millis(backoff_ms.max(1));
            rec.blocked_until = Some(now + dur);
            Some(dur)
        } else {
            None
        }
    }

    pub(crate) async fn record_success(&self, ip: IpAddr) {
        let key = rate_limit_key(ip);
        self.entries.lock().await.remove(&key);
    }
}

/// Unfinished TLS handshakes that one address may have even when the relay is nearly full.
const FEW_HANDSHAKES: usize = 32;
/// Real handshakes take one round trip here, or a few when packets are lost.
const STUCK_HANDSHAKE: Duration = Duration::from_secs(5);

/// The TLS handshakes in progress. Each holds one of the relay's connection slots.
///
/// A certificate cannot be guessed, so failed handshakes need no waiting time, which would also
/// lock out everyone else on the same cabin Wi-Fi. What a stranger can do is leave handshakes
/// unfinished. So the oldest one makes room when slots run short, because a real one takes a few
/// round trips. It must not happen sooner: everyone on a plane reconnects at the same moment, and
/// they would throw each other out.
pub(crate) struct Handshakes {
    slots: Arc<Semaphore>,
    unfinished: SyncMutex<Unfinished>,
}

/// Keys count up, so the first one is always the oldest.
#[derive(Default)]
struct Unfinished {
    next: u64,
    all: BTreeMap<u64, Waiting>,
    by_address: HashMap<IpAddr, BTreeSet<u64>>,
}

struct Waiting {
    address: IpAddr,
    since: Instant,
    slot: OwnedSemaphorePermit,
    /// Dropping it tells the handshake that it was evicted.
    _keep: oneshot::Sender<()>,
}

impl Unfinished {
    fn remove(&mut self, id: u64) -> Option<OwnedSemaphorePermit> {
        let gone = self.all.remove(&id)?;
        if let Some(here) = self.by_address.get_mut(&gone.address) {
            here.remove(&id);
            if here.is_empty() {
                self.by_address.remove(&gone.address);
            }
        }
        Some(gone.slot)
    }
}

impl Handshakes {
    pub(crate) fn new(slots: Arc<Semaphore>) -> Self {
        Self {
            slots,
            unfinished: SyncMutex::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn free(&self) -> usize {
        self.slots.available_permits()
    }

    fn lock(&self) -> MutexGuard<'_, Unfinished> {
        self.unfinished
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Finds a slot for a new connection, or `None` if finished ones hold them all.
    ///
    /// One address may hold as many as are still free, so it always leaves room for others. Over
    /// that, its own oldest one makes room. On a full relay a stuck one anywhere goes first.
    pub(crate) fn begin(self: &Arc<Self>, ip: IpAddr) -> Option<Handshake> {
        let address = rate_limit_key(ip);
        let mut unfinished = self.lock();
        let free = self.slots.available_permits();
        let share = FEW_HANDSHAKES.max(free);
        let oldest = unfinished.all.first_key_value();
        let stuck =
            oldest.filter(|(_, oldest)| free == 0 && oldest.since.elapsed() > STUCK_HANDSHAKE);
        let (oldest, stuck) = (oldest.map(|(id, _)| *id), stuck.map(|(id, _)| *id));
        let here = unfinished.by_address.get(&address);
        let over_share = here
            .filter(|here| here.len() >= share)
            .and_then(|here| stuck.or(here.first().copied()));
        let slot = over_share
            .and_then(|id| unfinished.remove(id))
            .or_else(|| self.slots.clone().try_acquire_owned().ok())
            .or_else(|| unfinished.remove(oldest?))?;

        let id = unfinished.next;
        unfinished.next += 1;
        let (keep, evicted) = oneshot::channel();
        unfinished.by_address.entry(address).or_default().insert(id);
        unfinished.all.insert(
            id,
            Waiting {
                address,
                since: Instant::now(),
                slot,
                _keep: keep,
            },
        );
        Some(Handshake {
            handshakes: self.clone(),
            id,
            evicted,
        })
    }
}

/// One handshake in progress. Dropping it frees its slot.
pub(crate) struct Handshake {
    handshakes: Arc<Handshakes>,
    id: u64,
    evicted: oneshot::Receiver<()>,
}

impl Handshake {
    /// Returns when this handshake has to make room for a newer one.
    pub(crate) async fn evicted(&mut self) {
        let _ = (&mut self.evicted).await;
    }

    /// The slot, for as long as the connection lasts. `None` if it went to a newer handshake.
    pub(crate) fn finish(self) -> Option<OwnedSemaphorePermit> {
        self.handshakes.lock().remove(self.id)
    }
}

impl Drop for Handshake {
    fn drop(&mut self) {
        self.handshakes.lock().remove(self.id);
    }
}

pub(crate) struct WindowCounter {
    window_start: Instant,
    count: u32,
    limit: u32,
}

impl WindowCounter {
    pub(crate) fn new(limit: u32) -> Self {
        Self {
            window_start: Instant::now(),
            count: 0,
            limit,
        }
    }

    pub(crate) fn check_and_increment(&mut self) -> bool {
        if self.limit == 0 {
            return true;
        }
        let now = Instant::now();
        if now.duration_since(self.window_start) >= Duration::from_secs(1) {
            self.window_start = now;
            self.count = 0;
        }
        self.count = self.count.saturating_add(1);
        self.count <= self.limit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLANE: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(203, 0, 113, 1));
    const STRANGER: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(198, 51, 100, 1));

    fn relay(slots: usize) -> Arc<Handshakes> {
        Arc::new(Handshakes::new(Arc::new(Semaphore::new(slots))))
    }

    fn begin(relay: &Arc<Handshakes>, ip: IpAddr, count: usize) -> Vec<Handshake> {
        (0..count).map(|_| relay.begin(ip).unwrap()).collect()
    }

    impl Handshake {
        fn is_evicted(&mut self) -> bool {
            self.evicted.try_recv() == Err(oneshot::error::TryRecvError::Closed)
        }
    }

    /// How many of these were not evicted.
    fn finish(handshakes: Vec<Handshake>) -> usize {
        let done = handshakes.into_iter().filter_map(Handshake::finish);
        done.collect::<Vec<_>>().len()
    }

    /// Connections made one after the other, as they are most of the time.
    fn connect(relay: &Arc<Handshakes>, ip: IpAddr, count: usize) -> Vec<OwnedSemaphorePermit> {
        let connections = (0..count).map(|_| relay.begin(ip).unwrap().finish().unwrap());
        connections.collect()
    }

    #[test]
    fn a_stranger_cannot_take_the_room_of_other_addresses() {
        let relay = relay(1000);
        let _connected = connect(&relay, PLANE, 600);

        let devices = begin(&relay, PLANE, 80);
        let junk = begin(&relay, STRANGER, 5000);
        assert_eq!(finish(devices), 80);
        // Half of the 320 slots that were left.
        assert_eq!(finish(junk), 160);
        assert_eq!(relay.slots.available_permits(), 400);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stranger_cannot_end_slow_handshakes_elsewhere_while_there_is_room() {
        let relay = relay(1000);
        let slow = begin(&relay, PLANE, 5);
        tokio::time::advance(Duration::from_secs(6)).await;

        let _junk = begin(&relay, STRANGER, 600);
        assert_eq!(finish(slow), 5);
    }

    #[tokio::test(start_paused = true)]
    async fn a_plane_reconnects_to_a_relay_full_of_stuck_handshakes() {
        let relay = relay(200);
        let addresses = (0..200u8).map(|n| [198, 51, 100, n].into());
        let junk: Vec<_> = addresses.map(|ip| relay.begin(ip).unwrap()).collect();
        tokio::time::advance(Duration::from_secs(6)).await;

        let devices = begin(&relay, PLANE, 128);
        assert_eq!(finish(devices), 128);
        assert_eq!(finish(junk), 72);
    }

    #[test]
    fn strangers_at_many_addresses_give_way_but_connected_devices_do_not() {
        let relay = relay(100);
        let addresses = (0..100u8).map(|n| [198, 51, 100, n].into());
        let junk: Vec<_> = addresses.map(|ip| relay.begin(ip).unwrap()).collect();
        assert_eq!(relay.slots.available_permits(), 0);

        let mut devices = connect(&relay, PLANE, 8);
        assert_eq!(finish(junk), 92);
        devices.extend(connect(&relay, PLANE, 92));
        assert!(relay.begin(PLANE).is_none(), "someone lost a connection");
        devices.pop();
        assert!(relay.begin(PLANE).is_some());
    }

    /// Any order of new, finished, given up and cancelled handshakes keeps the promises of [`Handshakes`].
    #[tokio::test(start_paused = true)]
    async fn random_handshakes_keep_every_promise() {
        for seed in 1..=100u64 {
            let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let mut random = |below: usize| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 33) as usize % below
            };
            let slots = [1, 2, 31, 32, 33, 64, 100, 256][random(8)];
            let relay = relay(slots);
            let addresses = 1 + random(12);
            // Some runs mostly open handshakes, others mostly end them.
            let opens = 3 + random(6);
            // Oldest first, as in the relay.
            let mut waiting: Vec<(IpAddr, Instant, Handshake)> = Vec::new();
            let mut connected = Vec::new();
            for _ in 0..1500 {
                let free = slots - waiting.len() - connected.len();
                assert_eq!(relay.slots.available_permits(), free, "seed {seed}");
                assert_eq!(relay.lock().all.len(), waiting.len(), "seed {seed}");
                if random(10) >= opens {
                    match random(4) {
                        0 => tokio::time::advance(Duration::from_millis(random(3000) as u64)).await,
                        1 if !connected.is_empty() => {
                            drop(connected.swap_remove(random(connected.len())));
                        }
                        2 if !waiting.is_empty() => {
                            drop(waiting.remove(random(waiting.len())));
                        }
                        3 if !waiting.is_empty() => {
                            let (.., handshake) = waiting.remove(random(waiting.len()));
                            connected.push(handshake.finish().expect("not evicted"));
                        }
                        _ => {}
                    }
                    continue;
                }
                // Half of all are from one address.
                let ip = IpAddr::from([198, 51, 100, (random(2) * random(addresses)) as u8]);
                let here = waiting.iter().filter(|(other, ..)| *other == ip).count();
                let Some(new) = relay.begin(ip) else {
                    assert_eq!((free, waiting.len()), (0, 0), "seed {seed}: turned away");
                    continue;
                };
                let mut evicted: Vec<_> = (0..waiting.len())
                    .filter(|at| waiting[*at].2.is_evicted())
                    .collect();
                let gone = evicted.pop();
                assert!(evicted.is_empty(), "seed {seed}: more than one gave way");
                assert_eq!(
                    gone.is_some(),
                    free == 0 || here >= free.max(32),
                    "seed {seed}"
                );
                if let Some(at) = gone {
                    let (address, since, handshake) = waiting.remove(at);
                    assert!(handshake.finish().is_none(), "seed {seed}");
                    let is_oldest_here = waiting[..at].iter().all(|(other, ..)| *other != address);
                    assert!(is_oldest_here, "seed {seed}: a newer one gave way");
                    if address != ip {
                        assert_eq!((free, at), (0, 0), "seed {seed}: took from a neighbor");
                        let is_stuck = since.elapsed() > STUCK_HANDSHAKE;
                        assert!(here < 32 || is_stuck, "seed {seed}: over its share");
                    }
                }
                waiting.push((ip, Instant::now(), new));
            }
            drop((waiting, connected));
            assert_eq!(relay.slots.available_permits(), slots, "seed {seed}");
            assert!(relay.lock().by_address.is_empty(), "seed {seed}");
        }
    }
}
