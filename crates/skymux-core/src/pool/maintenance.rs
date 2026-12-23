use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use skymux_proto::Frame;
use tracing::{debug, info, warn};

use crate::carrier::{Carrier, LoadState};
use crate::config::is_ws_url;

use super::connect::Link;
use super::CarrierPool;

/// A carrier that lasted this long was working, so its loss is redialed at once.
const PROVEN_LIFETIME: Duration = Duration::from_secs(5);
const BACKOFF_BASE: Duration = Duration::from_millis(300);
const BACKOFF_CAP: Duration = Duration::from_secs(5);
/// Shortest reconnect wait, even when a page is waiting.
const BACKOFF_FLOOR: Duration = Duration::from_millis(250);
const BACKOFF_FLOOR_REPEATED: Duration = Duration::from_secs(1);
/// Only this many slots react to waiting pages, so demand cannot flood a relay that is down.
const DEMAND_DIALERS: usize = 2;
/// Slots that dial first. The rest wait for the relay to accept one of them, because
/// the relay blocks an address after a handful of rejected dials.
const LEADERS: usize = 2;
/// How long the other slots wait for the leaders before dialing anyway.
const LEADER_HEAD_START: Duration = Duration::from_secs(5);
/// Waits between dials after the relay rejects the pass. Only one slot dials, and the
/// second wait outlasts the relay's 5 minute failure window, so this never gets the
/// address blocked.
const REJECTED_FIRST_RETRY: Duration = Duration::from_secs(60);
const REJECTED_RETRY: Duration = Duration::from_secs(330);
/// Quiet period after a stalled carrier recovers, before a spare is dialed for it again.
const FALSE_ALARM_COOLDOWN: Duration = Duration::from_secs(10);
const EVICT_AFTER_MIN: Duration = Duration::from_millis(1600);
/// Keeps one absurd RTT sample from making a carrier impossible to evict.
const EVICT_AFTER_MAX: Duration = Duration::from_secs(8);

/// What an unanswered ping says about a carrier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Stall {
    None,
    /// Late enough to steer new pages elsewhere and dial a spare.
    Suspect,
    /// Late enough to give up on.
    Dead,
}

/// How long a ping may go unanswered, with nothing else arriving, before each verdict.
fn stall_limits(st: &LoadState) -> (Duration, Duration) {
    let dead = Duration::from_millis((st.ewma_rtt_ms * 2.3) as u64)
        .clamp(EVICT_AFTER_MIN, EVICT_AFTER_MAX);
    let suspect = if st.rtt_sampled {
        Duration::from_millis((st.ewma_rtt_ms * 1.5).max(st.ewma_rtt_ms + 250.0) as u64).min(dead)
    } else {
        // Without a measured RTT a slow link and a dead one look the same.
        dead
    };
    (suspect, dead)
}

/// The verdict at `now`, and how long until it could get worse.
fn stall_state(st: &LoadState, now: Instant) -> (Stall, Option<Duration>) {
    let Some(sent_at) = st.pending_ping_sent else {
        return (Stall::None, None);
    };
    let quiet = now.saturating_duration_since(sent_at.max(st.last_rx));
    let (suspect, dead) = stall_limits(st);
    if quiet >= dead {
        (Stall::Dead, None)
    } else if quiet >= suspect {
        (Stall::Suspect, Some(dead - quiet))
    } else {
        (Stall::None, Some(suspect - quiet))
    }
}

/// Reconnect wait after `failures` consecutive failures, before jitter.
fn backoff(failures: u32) -> Duration {
    match failures {
        0 => Duration::ZERO,
        n => BACKOFF_BASE
            .mul_f64(1.5_f64.powi(n.min(16) as i32 - 1))
            .min(BACKOFF_CAP),
    }
}

impl CarrierPool {
    pub(super) async fn pick_carrier(&self, exclude_id: Option<usize>) -> Option<Arc<Carrier>> {
        let all: Vec<Arc<Carrier>> = self
            .carriers
            .read()
            .await
            .values()
            .filter(|c| c.is_healthy() && Some(c.id) != exclude_id)
            .cloned()
            .collect();
        let rr = self.rr.fetch_add(1, Ordering::Relaxed) as usize;
        let mut best = None;
        for c in all {
            let (ld, rtt) = c.current_load().await;
            let stalled =
                self.config.blackhole_watchdog && self.stall_of(&c).await.0 >= Stall::Suspect;
            // Counted from the stream table: a hedged leg that loses is removed from it
            // without ever seeing a first byte, which `inflight_opens` does not notice.
            let unanswered = c
                .streams
                .lock()
                .await
                .values()
                .filter(|s| !s.got_first_byte)
                .count();
            let q_lo = c.lo_tx.max_capacity().saturating_sub(c.lo_tx.capacity());
            let q_hi = c.hi_tx.max_capacity().saturating_sub(c.hi_tx.capacity());
            // Separate idle carriers (bucket 0) from active bulk carriers (bucket 2)
            let busy_bucket: u8 = if ld < 4096.0 && q_lo == 0 {
                0
            } else if ld < 65536.0 {
                1
            } else {
                2
            };
            let key = (
                stalled,
                busy_bucket,
                q_hi,
                unanswered,
                (ld / 4096.0) as u64,
                q_lo,
                (rtt / 50.0) as u64,
                (c.id + rr) % 97,
            );
            if best.as_ref().is_none_or(|(k, _)| key < *k) {
                best = Some((key, c));
            }
        }
        best.map(|(_, c)| c)
    }

    async fn stall_of(&self, c: &Carrier) -> (Stall, Option<Duration>) {
        stall_state(&*c.load.lock().await, Instant::now())
    }

    /// Time between heartbeats.
    fn heartbeat_interval(&self) -> Duration {
        if self.config.blackhole_watchdog {
            Duration::from_millis(750)
        } else {
            Duration::from_secs(12)
        }
    }

    pub(super) async fn keepalive_and_watchdog_loop(&self) {
        let mut seq: u64 = 0;
        let mut next_ping = Instant::now() + self.heartbeat_interval();
        let mut next_verdict: Option<Instant> = None;
        loop {
            let wake_at = next_verdict.map_or(next_ping, |v| v.min(next_ping));
            let woken = tokio::select! {
                () = tokio::time::sleep_until(wake_at.into()) => false,
                () = self.heartbeat_wake.notified() => true,
            };
            let ping_due = Instant::now() >= next_ping;
            if ping_due {
                next_ping = Instant::now() + self.heartbeat_interval();
            }
            next_verdict = None;
            let list: Vec<Arc<Carrier>> = self.carriers.read().await.values().cloned().collect();
            for c in list {
                if !c.is_alive() {
                    continue;
                }
                if self.config.blackhole_watchdog {
                    let (stall, worsens_in) = self.stall_of(&c).await;
                    if stall == Stall::Dead {
                        self.evict_stalled(&c).await;
                        continue;
                    }
                    if stall == Stall::Suspect {
                        self.stalled[c.id - 1].notify_one();
                    }
                    if let Some(after) = worsens_in {
                        let at = Instant::now() + after;
                        next_verdict = Some(next_verdict.map_or(at, |v| v.min(at)));
                    }
                }
                // An early wake only pings carriers that have no answer on the way, so
                // a burst of wakes stays under the relay's ping limit.
                let unprobed = c.load.lock().await.pending_ping_sent.is_none();
                if ping_due || (woken && unprobed) {
                    seq += 1;
                    let sent_ms = self.started_at.elapsed().as_millis() as u64;
                    let _ = c.send_frame(Frame::ping(seq, sent_ms), true).await;
                    let mut st = c.load.lock().await;
                    if st.pending_ping_sent.is_none() {
                        let now = Instant::now();
                        st.pending_ping_sent = Some(now);
                        if self.config.blackhole_watchdog {
                            let at = now + stall_limits(&st).0;
                            next_verdict = Some(next_verdict.map_or(at, |v| v.min(at)));
                        }
                    }
                }
            }
        }
    }

    async fn evict_stalled(&self, c: &Arc<Carrier>) {
        warn!(
            carrier = c.id,
            "blackhole watchdog evicting stalled carrier"
        );
        self.blackhole_evictions.fetch_add(1, Ordering::Relaxed);
        self.record_event(
            "blackhole_evict",
            Some(c.id),
            "watchdog evicted stalled carrier",
        )
        .await;
        self.retire(c).await;
    }

    /// Make a connected carrier available to new streams.
    pub(super) async fn register(&self, carrier: Arc<Carrier>) {
        let (idx, rtt_ms) = (carrier.id, carrier.current_load().await.1);
        self.carriers.write().await.insert(idx, carrier);
        info!(carrier = idx, rtt_ms = rtt_ms as u64, "carrier ready");
        self.carrier_ready.notify_waiters();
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

    /// React to the device waking up or changing network.
    ///
    /// Pings every carrier at once and wakes sleeping reconnects. With
    /// `sockets_lost`, also drops every carrier and in-progress dial, because sockets
    /// bound to a network that is gone only fail after long timeouts.
    pub async fn network_changed(&self, sockets_lost: bool) {
        if sockets_lost {
            self.forget_relay_addrs().await;
            self.last_failure.clear();
            self.accepted.store(false, Ordering::Relaxed);
            let all: Vec<Arc<Carrier>> = self.carriers.read().await.values().cloned().collect();
            self.network_epoch.send_modify(|n| *n += 1);
            for c in all {
                self.retire(&c).await;
            }
        }
        self.redial_now();
        self.heartbeat_wake.notify_one();
    }

    pub(super) async fn maintain_carrier(&self, idx: usize) {
        let mut failures = 0;
        let mut network = self.network_epoch.subscribe();
        // A link that is already connected, or being dialed, to replace a dying carrier.
        let mut spare: Option<Link> = None;
        let mut rejected_waits = 0;
        loop {
            let link = match spare.take() {
                Some(link) => Ok(link),
                None => {
                    network.borrow_and_update();
                    if idx > LEADERS && !self.accepted.load(Ordering::Relaxed) {
                        self.wait_for_leaders().await;
                    }
                    if self.last_failure.is_rejected() {
                        self.wait_out_rejection(idx, rejected_waits).await;
                        rejected_waits += 1;
                    } else {
                        rejected_waits = 0;
                    }
                    tokio::select! {
                        res = self.dial_link() => res,
                        _ = network.changed() => {
                            failures = 0;
                            continue;
                        }
                    }
                }
            };
            let connected_at = Instant::now();
            let res = match link {
                Ok(link) => {
                    let (res, next) = self.serve_with_spare(idx, link).await;
                    spare = next;
                    if connected_at.elapsed() >= PROVEN_LIFETIME || spare.is_some() {
                        failures = 0;
                    } else {
                        failures += 1;
                    }
                    res
                }
                Err(e) => {
                    failures += 1;
                    Err(e)
                }
            };
            if let Err(ref e) = res {
                debug!(carrier = idx, error = %e, "carrier disconnected");
                if self.carriers.read().await.is_empty() {
                    self.last_failure.record(e);
                    if self.last_failure.is_rejected() {
                        // Waiting pages fail now instead of at their deadline.
                        self.carrier_ready.notify_waiters();
                    }
                }
                self.record_event("carrier_disconnect", Some(idx), format!("{e}"))
                    .await;
            }
            if spare.is_none() && network.has_changed().unwrap_or(false) {
                failures = 0;
            }
            if spare.is_none() && failures > 0 {
                self.wait_to_redial(idx, failures).await;
            }
        }
    }

    /// Serve `link` until its carrier dies. If the carrier stalls, dial a spare while
    /// waiting to see whether it recovers, and return the spare if it did not: a
    /// handoff then costs the detection time or the dial time, not both in sequence.
    async fn serve_with_spare(&self, idx: usize, link: Link) -> (Result<()>, Option<Link>) {
        let serving = self.serve_link(idx, link);
        tokio::pin!(serving);
        let mut cooldown_until = Instant::now();
        loop {
            tokio::select! {
                res = &mut serving => return (res, None),
                () = self.stalled[idx - 1].notified() => {}
            }
            let Some(carrier) = self.carriers.read().await.get(&idx).cloned() else {
                continue;
            };
            if Instant::now() < cooldown_until || self.stall_of(&carrier).await.0 < Stall::Suspect {
                continue;
            }
            let mut network = self.network_epoch.subscribe();
            let dialing = self.dial_link();
            tokio::pin!(dialing);
            let spare = tokio::select! {
                res = &mut serving => {
                    // Evicted while the spare was on its way: keep waiting for that one.
                    let spare = tokio::select! {
                        spare = &mut dialing => spare.ok(),
                        _ = network.changed() => None,
                    };
                    return (res, spare);
                }
                spare = &mut dialing => spare,
            };
            match spare {
                Ok(spare) if self.stall_of(&carrier).await.0 >= Stall::Suspect => {
                    // A new connection got through while this one stayed silent.
                    self.evict_stalled(&carrier).await;
                    return (serving.await, Some(spare));
                }
                _ => cooldown_until = Instant::now() + FALSE_ALARM_COOLDOWN,
            }
        }
    }

    /// Wait until the relay accepts one of the leading slots, or for their head start.
    async fn wait_for_leaders(&self) {
        let mut redial = self.redial.subscribe();
        let accepted = async {
            while self.carriers.read().await.is_empty() {
                if redial.changed().await.is_err() {
                    return;
                }
            }
        };
        let _ = tokio::time::timeout(LEADER_HEAD_START, accepted).await;
    }

    /// Hold off dialing a relay that rejected the pass. Slot 1 checks back now and then;
    /// the others wait until it gets through or the network changes.
    async fn wait_out_rejection(&self, idx: usize, waits: u32) {
        let mut redial = self.redial.subscribe();
        let mut network = self.network_epoch.subscribe();
        let retry = async {
            match (idx, waits) {
                (1, 0) => tokio::time::sleep(REJECTED_FIRST_RETRY).await,
                (1, _) => tokio::time::sleep(REJECTED_RETRY).await,
                _ => std::future::pending().await,
            }
        };
        let resolved = async {
            while self.last_failure.is_rejected() {
                if redial.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        };
        tokio::select! {
            () = retry => {}
            () = resolved => {}
            _ = network.changed() => {}
        }
    }

    /// Wait out the backoff for `failures`, or less if something suggests that dialing
    /// would work now: another slot connected, or a page is waiting.
    async fn wait_to_redial(&self, idx: usize, failures: u32) {
        // Spread the slots over ±25% so they do not all dial in the same instant.
        let spread = (self.started_at.elapsed().subsec_nanos() as usize / 1000 + idx * 37) % 101;
        let full = backoff(failures).mul_f64(0.75 + spread as f64 / 200.0);
        let floor = if failures <= 3 {
            BACKOFF_FLOOR
        } else {
            BACKOFF_FLOOR_REPEATED
        };
        let mut redial = self.redial.subscribe();
        let mut network = self.network_epoch.subscribe();
        let wait = async {
            tokio::time::sleep(floor.min(full)).await;
            tokio::select! {
                () = tokio::time::sleep(full.saturating_sub(floor)) => {}
                () = async {
                    loop {
                        if redial.changed().await.is_err() {
                            std::future::pending::<()>().await;
                        }
                        if idx <= DEMAND_DIALERS || !self.carriers.read().await.is_empty() {
                            return;
                        }
                    }
                } => {}
            }
        };
        tokio::select! {
            () = wait => {}
            _ = network.changed() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(
        rtt_ms: f64,
        sampled: bool,
        ping_age_ms: u64,
        rx_age_ms: u64,
        now: Instant,
    ) -> LoadState {
        LoadState {
            bytes: 0.0,
            ts: now,
            ewma_rtt_ms: rtt_ms,
            rtt_sampled: sampled,
            last_rx: now - Duration::from_millis(rx_age_ms),
            pending_ping_sent: Some(now - Duration::from_millis(ping_age_ms)),
            congestion_control: String::new(),
        }
    }

    #[test]
    fn stall_verdicts_follow_the_measured_rtt() {
        let now = Instant::now() + Duration::from_secs(60);
        let verdict =
            |rtt, sampled, ping, rx| stall_state(&load(rtt, sampled, ping, rx, now), now).0;
        assert_eq!(verdict(600.0, true, 850, 1500), Stall::None);
        assert_eq!(verdict(600.0, true, 950, 1500), Stall::Suspect);
        assert_eq!(verdict(600.0, true, 1650, 1700), Stall::Dead);
        // Other frames are still arriving: the pong is only queued behind them.
        assert_eq!(verdict(600.0, true, 5000, 100), Stall::None);
        // No measured RTT yet: no early suspicion.
        assert_eq!(verdict(100.0, false, 1500, 1500), Stall::None);
        // A corrupt sample cannot make a carrier immortal.
        assert_eq!(verdict(600_000.0, true, 8000, 8000), Stall::Dead);
    }

    #[test]
    fn backoff_grows_to_the_cap_and_starts_at_zero() {
        assert_eq!(backoff(0), Duration::ZERO);
        assert_eq!(backoff(1), BACKOFF_BASE);
        assert!(backoff(2) > backoff(1));
        assert_eq!(backoff(1000), BACKOFF_CAP);
    }
}
