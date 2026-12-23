//! Tells which carriers have gone quiet, and picks the best one.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use skymux_proto::Network;
use tokio::time::Instant;

use crate::carrier::{Carrier, LoadState};

use super::state::CarrierPool;

/// Longest gap between heartbeats while an answer is outstanding.
const HEARTBEAT: Duration = Duration::from_millis(750);
/// Bounds on giving up, so that one odd RTT sample can neither kill a carrier early nor
/// keep a dead one.
const DEAD_MIN: Duration = Duration::from_secs(3);
const DEAD_MAX: Duration = Duration::from_secs(10);
/// Longest wait for a carrier that is silent but whose TCP connection still acknowledges the
/// pings. On a slow, congested link a lost packet can take this long to arrive again.
const DEAD_WHILE_ACKED: Duration = Duration::from_secs(30);
/// Acknowledged bytes between two looks that prove an upload is moving. Pings alone stay
/// well under it: a proxy on the aircraft can acknowledge those while the satellite link
/// behind it is down.
const UPLOAD_PROGRESS: u64 = 4096;

/// What an unanswered ping says about a carrier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Stall {
    None,
    /// Later than the usual round trip varies. New pages go elsewhere.
    Late,
    /// Too late for one lost packet, resent, to explain. Time for a replacement.
    Lost,
    /// Too late for two losses in a row. Nothing more will come from it.
    Dead,
}

/// How long a ping may go unanswered, with no other sign of life, before each verdict.
/// Everything follows the carrier's own round trip and how much it varies.
pub(super) fn stall_limits(st: &LoadState) -> [(Stall, Duration); 3] {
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

impl CarrierPool {
    /// The best carrier for a request that stays on one.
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
            let stalled = self.is_stalled(&c).await;
            let in_flight = self.streams.outbox.in_flight(c.lane);
            let rtt = c.load.lock().await.ewma_rtt_ms;
            let key = (
                stalled,
                c.network == Network::Extra,
                in_flight / 4096,
                (rtt / 50.0) as u64,
                (c.id + rr) % 97,
            );
            if best.as_ref().is_none_or(|(k, _)| key < *k) {
                best = Some((key, c));
            }
        }
        best.map(|(_, c)| c)
    }

    pub(super) async fn stall_of(&self, c: &Carrier) -> (Stall, Option<Duration>) {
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
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The verdict on a carrier with a settled 600 ms round trip, by ping age.
    fn verdict(var_ms: f64, ping_age_ms: u64, rx_age_ms: u64) -> Stall {
        let now = Instant::now() + Duration::from_secs(60);
        let st = LoadState {
            ewma_rtt_ms: 600.0,
            rtt_var_ms: var_ms,
            rtt_sampled: true,
            last_rx: now - Duration::from_millis(rx_age_ms),
            acked_bytes: 0,
            last_acked: now - Duration::from_secs(60),
            pending_ping_sent: Some(now - Duration::from_millis(ping_age_ms)),
            last_ping: now,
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
            ewma_rtt_ms: 600.0,
            rtt_var_ms: 15.0,
            rtt_sampled: true,
            last_rx: start,
            acked_bytes: 0,
            last_acked: at(20),
            pending_ping_sent: Some(start),
            last_ping: start,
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
}
