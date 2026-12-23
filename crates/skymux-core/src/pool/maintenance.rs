use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use skymux_proto::Frame;
use tokio::task::JoinError;
use tokio::time::Instant;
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
/// Quiet period after a spare turned out not to be needed.
const FALSE_ALARM_COOLDOWN: Duration = Duration::from_secs(10);
/// Longest gap between heartbeats while an answer is outstanding.
const HEARTBEAT: Duration = Duration::from_millis(750);
/// Bounds on giving up, so that one odd RTT sample can neither kill a carrier early nor
/// keep a dead one.
const DEAD_MIN: Duration = Duration::from_secs(3);
const DEAD_MAX: Duration = Duration::from_secs(10);
/// Longest wait for a carrier that is silent but whose TCP connection still acknowledges the
/// pings. On a slow, congested link a lost packet can take this long to arrive again.
const DEAD_WHILE_ACKED: Duration = Duration::from_secs(30);
/// Hedged requests need two carriers that answer.
const MIN_ANSWERING: usize = 2;
/// Acknowledged bytes between two looks that prove an upload is moving. Pings alone stay
/// well under it: a proxy on the aircraft can acknowledge those while the satellite link
/// behind it is down.
const UPLOAD_PROGRESS: u64 = 4096;

/// What an unanswered ping says about a carrier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Stall {
    None,
    /// Later than the usual round trip varies. New pages go elsewhere.
    Late,
    /// Too late for one lost packet, resent, to explain. Time for a replacement.
    Lost,
    /// Too late for two losses in a row. The streams on it are given up.
    Dead,
}

/// How long a ping may go unanswered, with no other sign of life, before each verdict.
/// Everything follows the carrier's own round trip and how much it varies.
fn stall_limits(st: &LoadState) -> [(Stall, Duration); 3] {
    let ms = |ms: f64| Duration::from_secs_f64(ms.clamp(0.0, 60_000.0) / 1000.0);
    let (rtt, slack) = (st.ewma_rtt_ms, 4.0 * st.rtt_var_ms);
    // TCP notices a lost ping when the answer to the next one overtakes it, one
    // heartbeat and one round trip later, and resending takes another round trip.
    let resent = ms(2.5 * rtt + slack) + HEARTBEAT;
    let dead = (2 * resent).clamp(DEAD_MIN, DEAD_MAX);
    let late = ms(rtt + slack.max(rtt / 2.0).max(250.0));
    [
        (Stall::Late, late.min(dead)),
        (Stall::Lost, resent.min(dead)),
        (Stall::Dead, dead),
    ]
}

/// The verdict at `now`, and how long until it could get worse.
fn stall_state(st: &LoadState, now: Instant) -> (Stall, Option<Duration>) {
    let Some(sent_at) = st.pending_ping_sent else {
        return (Stall::None, None);
    };
    let quiet_since = sent_at.max(st.last_rx);
    let quiet = now.saturating_duration_since(quiet_since);
    let acked_for = st.last_acked.saturating_duration_since(quiet_since);
    let mut verdict = Stall::None;
    for (stall, mut limit) in stall_limits(st) {
        if stall == Stall::Dead {
            limit = (limit + acked_for).min(DEAD_WHILE_ACKED);
        }
        if quiet < limit {
            return (verdict, Some(limit - quiet));
        }
        verdict = stall;
    }
    (verdict, None)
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
    /// The best carrier for a new stream. With `heard_since`, only one that is not stalled
    /// and has shown a sign of life after that time.
    pub(super) async fn pick_carrier(
        &self,
        exclude_id: Option<usize>,
        heard_since: Option<Instant>,
    ) -> Option<Arc<Carrier>> {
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
            let stalled = self.is_stalled(&c).await;
            if let Some(since) = heard_since {
                if stalled || c.load.lock().await.last_rx <= since {
                    continue;
                }
            }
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
        if !self.config.blackhole_watchdog {
            return (Stall::None, None);
        }
        let mut st = c.load.lock().await;
        let now = Instant::now();
        if let Some(acked) = c.acked_bytes() {
            if acked >= st.acked_bytes + UPLOAD_PROGRESS {
                st.last_rx = now;
            }
            if acked > st.acked_bytes {
                st.acked_bytes = acked;
                st.last_acked = now;
            }
        }
        stall_state(&st, now)
    }

    /// Whether `c` is dead or late enough that new requests should avoid it.
    pub(super) async fn is_stalled(&self, c: &Carrier) -> bool {
        !c.is_alive() || self.stall_of(c).await.0 >= Stall::Late
    }

    pub(super) async fn all_stalled(&self, carriers: &[Arc<Carrier>]) -> bool {
        for c in carriers {
            if !self.is_stalled(c).await {
                return false;
            }
        }
        true
    }

    /// Return when the next heartbeat is due.
    async fn heartbeat(&self) {
        if !self.config.blackhole_watchdog {
            return tokio::time::sleep(Duration::from_secs(12)).await;
        }
        self.activity.wait_active().await;
        if !self.awaiting_pong().await {
            self.activity.wait_idle().await;
        }
    }

    async fn awaiting_pong(&self) -> bool {
        for c in self.all_carriers().await {
            if c.is_alive() && c.load.lock().await.pending_ping_sent.is_some() {
                return true;
            }
        }
        false
    }

    /// Carriers in use, then those being drained.
    async fn all_carriers(&self) -> Vec<Arc<Carrier>> {
        let mut all: Vec<_> = self.carriers.read().await.values().cloned().collect();
        all.extend(self.draining.lock().await.iter().cloned());
        all
    }

    pub(super) async fn keepalive_and_watchdog_loop(&self) {
        enum Wake {
            Heartbeat,
            Early,
            Verdict,
        }
        let mut seq: u64 = 0;
        let mut next_verdict: Option<Instant> = None;
        let mut heartbeat = Box::pin(self.heartbeat());
        loop {
            let verdict_due = async {
                match next_verdict {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            let wake = tokio::select! {
                () = &mut heartbeat => Wake::Heartbeat,
                () = self.heartbeat_wake.notified() => Wake::Early,
                () = verdict_due => Wake::Verdict,
            };
            if matches!(wake, Wake::Heartbeat) {
                heartbeat.set(self.heartbeat());
            }
            next_verdict = self.judge_carriers().await;
            for c in self.all_carriers().await {
                // An early wake only pings carriers that have no answer on the way, so
                // a burst of wakes stays under the relay's ping limit.
                let ping = match wake {
                    Wake::Heartbeat => true,
                    Wake::Early => c.load.lock().await.pending_ping_sent.is_none(),
                    Wake::Verdict => false,
                };
                if !ping || !c.is_alive() {
                    continue;
                }
                seq += 1;
                let sent_ms = self.started_at.elapsed().as_millis() as u64;
                let _ = c.send_frame(Frame::ping(seq, sent_ms), true).await;
                let mut st = c.load.lock().await;
                if st.pending_ping_sent.is_none() {
                    let now = Instant::now();
                    st.pending_ping_sent = Some(now);
                    if self.config.blackhole_watchdog {
                        let at = now + stall_limits(&st)[0].1;
                        next_verdict = Some(next_verdict.map_or(at, |v| v.min(at)));
                    }
                }
            }
        }
    }

    /// Act on every carrier's verdict, and return when the next one is due.
    async fn judge_carriers(&self) -> Option<Instant> {
        let mut next: Option<Instant> = None;
        let mut stalled = Vec::new();
        let mut answering = 0;
        for c in self.all_carriers().await {
            if !c.is_alive() {
                continue;
            }
            let (stall, worsens_in) = self.stall_of(&c).await;
            if let Some(after) = worsens_in {
                let at = Instant::now() + after;
                next = Some(next.map_or(at, |v| v.min(at)));
            }
            match stall {
                Stall::None => answering += 1,
                Stall::Late | Stall::Lost => stalled.push((c.id, stall)),
                Stall::Dead => self.evict_stalled(&c).await,
            }
        }
        // Drained carriers are only kept for the streams still on them.
        let mut finished = Vec::new();
        for c in self.draining.lock().await.iter() {
            if c.streams.lock().await.is_empty() {
                finished.push(c.clone());
            }
        }
        for c in finished {
            self.retire(&c).await;
        }
        if !stalled.is_empty() {
            // Requests sent on stalled carriers may want to try another one.
            self.carriers_changed.notify_waiters();
        }
        for (id, stall) in stalled {
            // One quiet carrier is probably resending a lost packet, and pages can use
            // the others. When nearly all are quiet, the link moved: replace them now.
            if stall >= Stall::Lost || answering < MIN_ANSWERING {
                self.stalled[id - 1].notify_one();
            }
        }
        next
    }

    /// Give up on a dead carrier and the streams on it.
    async fn evict_stalled(&self, c: &Arc<Carrier>) {
        let drained = self.draining.lock().await.iter().any(|d| Arc::ptr_eq(d, c));
        if !drained {
            self.record_eviction(c).await;
        }
        self.retire(c).await;
    }

    /// Count a stalled carrier going out of use. One that is drained first counts then.
    async fn record_eviction(&self, c: &Carrier) {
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
        let (idx, rtt_ms) = (carrier.id, carrier.current_load().await.1);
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

    /// Take `carrier` out of use but leave its streams a chance to recover.
    async fn drain(&self, carrier: Arc<Carrier>) {
        self.record_eviction(&carrier).await;
        self.draining.lock().await.push(carrier.clone());
        self.carriers.write().await.remove(&carrier.id);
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
    /// Pings every quiet carrier at once and wakes sleeping reconnects. With
    /// `sockets_lost`, also drops every carrier and in-progress dial, because sockets
    /// bound to a network that is gone only fail after long timeouts.
    pub async fn network_changed(&self, sockets_lost: bool) {
        if sockets_lost {
            self.forget_relay_addrs().await;
            self.last_failure.clear();
            self.accepted.store(false, Ordering::Relaxed);
            self.network_epoch.send_modify(|n| *n += 1);
            for c in self.all_carriers().await {
                self.retire(&c).await;
            }
        }
        self.redial_now();
        self.heartbeat_wake.notify_one();
    }

    pub(super) async fn maintain_carrier(self: &Arc<Self>, idx: usize) {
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
                    let dial = async {
                        self.activity.wait_online().await;
                        self.dial_link().await
                    };
                    tokio::select! {
                        res = dial => res,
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
                        self.carriers_changed.notify_waiters();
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
    /// waiting to see whether it recovers. If it has not when the spare connects, return
    /// the spare and leave the old carrier draining: new pages move over at once, and a
    /// download that was only waiting for a lost packet still finishes.
    async fn serve_with_spare(
        self: &Arc<Self>,
        idx: usize,
        link: Link,
    ) -> (Result<()>, Option<Link>) {
        let pool = self.clone();
        let mut serving = tokio::spawn(async move { pool.serve_link(idx, link).await });
        let ended = |res: Result<Result<()>, JoinError>| res.unwrap_or_else(|e| Err(e.into()));
        let mut quiet_until = Instant::now();
        let mut failures = 0;
        loop {
            tokio::select! {
                res = &mut serving => return (ended(res), None),
                () = self.stalled[idx - 1].notified() => {}
            }
            let Some(carrier) = self.carriers.read().await.get(&idx).cloned() else {
                continue;
            };
            if Instant::now() < quiet_until || !self.is_stalled(&carrier).await {
                continue;
            }
            let mut network = self.network_epoch.subscribe();
            let dialing = self.dial_link();
            tokio::pin!(dialing);
            let spare = tokio::select! {
                res = &mut serving => {
                    // It died while the spare was on its way: keep waiting for that one.
                    let spare = tokio::select! {
                        spare = &mut dialing => spare.ok(),
                        _ = network.changed() => None,
                    };
                    return (ended(res), spare);
                }
                spare = &mut dialing => spare,
            };
            match spare {
                Ok(spare) if self.is_stalled(&carrier).await => {
                    self.drain(carrier).await;
                    return (Ok(()), Some(spare));
                }
                Ok(_) => {
                    failures = 0;
                    quiet_until = Instant::now() + FALSE_ALARM_COOLDOWN;
                }
                Err(_) => {
                    failures += 1;
                    tokio::select! {
                        res = &mut serving => return (ended(res), None),
                        () = self.wait_to_redial(idx, failures) => {}
                    }
                    // Look again at once: a carrier behind a proxy that acknowledges
                    // everything can stay here for as long as the link is down.
                    self.stalled[idx - 1].notify_one();
                }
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

    /// The verdict on a carrier with a settled 600 ms round trip, by ping age.
    fn verdict(var_ms: f64, ping_age_ms: u64, rx_age_ms: u64) -> Stall {
        let now = Instant::now() + Duration::from_secs(60);
        let st = LoadState {
            bytes: 0.0,
            ts: now,
            ewma_rtt_ms: 600.0,
            rtt_var_ms: var_ms,
            rtt_sampled: true,
            last_rx: now - Duration::from_millis(rx_age_ms),
            acked_bytes: 0,
            last_acked: now - Duration::from_secs(60),
            pending_ping_sent: Some(now - Duration::from_millis(ping_age_ms)),
            congestion_control: String::new(),
        };
        stall_state(&st, now).0
    }

    #[test]
    fn a_lost_packet_makes_a_carrier_late_but_not_lost() {
        assert_eq!(verdict(15.0, 850, 1500), Stall::None);
        assert_eq!(verdict(15.0, 950, 1500), Stall::Late);
        // Lost, noticed with the next heartbeat's answer, and resent: 750 + 600 + 600 ms.
        assert_eq!(verdict(15.0, 2100, 2500), Stall::Late);
        assert_eq!(verdict(15.0, 2400, 2500), Stall::Lost);
        assert_eq!(verdict(15.0, 4500, 5000), Stall::Lost);
        assert_eq!(verdict(15.0, 4700, 5000), Stall::Dead);
    }

    #[test]
    fn a_silent_carrier_that_is_still_acknowledged_gets_longer() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let st = LoadState {
            bytes: 0.0,
            ts: start,
            ewma_rtt_ms: 600.0,
            rtt_var_ms: 15.0,
            rtt_sampled: true,
            last_rx: start,
            acked_bytes: 0,
            last_acked: at(20),
            pending_ping_sent: Some(start),
            congestion_control: String::new(),
        };
        assert_eq!(stall_state(&st, at(24)).0, Stall::Lost);
        assert_eq!(stall_state(&st, at(25)).0, Stall::Dead);
        let forever = LoadState {
            last_acked: at(29),
            ..st
        };
        assert_eq!(stall_state(&forever, at(30)).0, Stall::Dead);
    }

    #[test]
    fn verdicts_allow_for_a_varying_or_busy_link() {
        assert_eq!(verdict(300.0, 1700, 2500), Stall::None);
        assert_eq!(verdict(1e9, 10_000, 10_000), Stall::Dead);
        // Other data is still arriving: the pong is only queued behind it.
        assert_eq!(verdict(15.0, 5000, 100), Stall::None);
    }

    #[test]
    fn backoff_grows_to_the_cap_and_starts_at_zero() {
        assert_eq!(backoff(0), Duration::ZERO);
        assert_eq!(backoff(1), BACKOFF_BASE);
        assert!(backoff(2) > backoff(1));
        assert_eq!(backoff(1000), BACKOFF_CAP);
    }
}
