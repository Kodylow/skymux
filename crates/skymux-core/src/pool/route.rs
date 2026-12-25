//! Which of several relays to use.
//!
//! A relay can name sisters that accept the same devices. The one with the shortest round trip from
//! here is the best way out: every page waits for that trip many times. It changes when the device
//! moves, and on a plane also while the Wi-Fi stays the same, because the satellites hand the plane
//! from one ground station to the next.

use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use futures_util::future::join_all;
use skymux_proto::Network;
use tracing::info;

use super::addrs::Relay;
use super::link::Link;
use super::state::CarrierPool;

/// Round trips compared between two relays.
const ROUNDS: usize = 3;
/// A move ends idle connections, so it has to save at least this much and this share of a trip.
const WORTH: Duration = Duration::from_millis(8);
const WORTH_SHARE: f64 = 0.05;
/// How long until the next comparison, if the device is in use then.
const LOOK_AGAIN: Duration = Duration::from_secs(600);
/// Without any carrier for this long, another relay may still answer.
const CUT_OFF: Duration = Duration::from_secs(4);
/// Pause before comparing again when that did not help.
const CUT_OFF_PAUSE: Duration = Duration::from_secs(10);
/// Longest wait for the home relay's list. Opening a tunnel takes about 2.5 s over a satellite.
const ASK_HOME: Duration = Duration::from_secs(6);
/// No page or transfer is under way after this long without data.
const QUIET: Duration = Duration::from_secs(3);
/// Relays drop a new tunnel that stays silent for 10 s.
const PREPARED_FOR: Duration = Duration::from_secs(5);

struct Candidate {
    relay: Relay,
    /// `None` where it did not answer.
    trips: Vec<Option<Duration>>,
}

struct Better {
    candidate: Candidate,
    /// The relay in use does not answer or was removed, so nothing on it is worth waiting for.
    urgent: bool,
}

impl CarrierPool {
    /// Moves the pool to a nearer relay whenever there is one. Runs for as long as the pool.
    pub(super) async fn stay_with_nearest_relay(self: &Arc<Self>) {
        let mut sisters = self.sisters.subscribe();
        // The sender lives as long as `self`.
        let _ = sisters.wait_for(|s| !s.is_empty()).await;
        let mut network = self.network_epoch.subscribe();
        let mut was_cut_off = false;
        loop {
            network.borrow_and_update();
            sisters.borrow_and_update();
            let next = async {
                let better = self.find_better().await?;
                self.prepare(better).await
            };
            let next = tokio::select! {
                next = next => next,
                _ = network.changed() => continue,
            };
            if let Some((candidate, links)) = next {
                self.move_to_relay(candidate, links).await;
                network.borrow_and_update();
            }
            tokio::select! {
                () = async {
                    tokio::time::sleep(LOOK_AGAIN).await;
                    self.demand.wait_busy().await;
                } => was_cut_off = false,
                () = async {
                    if was_cut_off {
                        tokio::time::sleep(CUT_OFF_PAUSE).await;
                    }
                    self.cut_off().await;
                } => was_cut_off = true,
                _ = network.changed() => was_cut_off = false,
                _ = sisters.changed() => was_cut_off = false,
            }
        }
    }

    /// Returns once there has been no carrier for a while.
    async fn cut_off(&self) {
        loop {
            while self.is_let_in().await {
                tokio::time::sleep(CUT_OFF).await;
            }
            tokio::time::sleep(CUT_OFF).await;
            if !self.is_let_in().await {
                return;
            }
        }
    }

    async fn find_better(self: &Arc<Self>) -> Option<Better> {
        let current = self.relay();
        let home = self.home.clone();
        if current.name != home.name {
            // Only the home relay says which others there are, so ask it again.
            let port = home.ports.usual();
            let dial = self.dial(&home, Network::Main, port, self.packet_size(0), false);
            let _ = tokio::time::timeout(ASK_HOME, dial).await;
        }
        let mut relays = vec![home];
        let sisters = self.sisters.borrow().clone();
        relays.extend(sisters.iter().map(|s| Relay::new(s)));
        let place = relays.iter().position(|relay| relay.name == current.name);
        let is_removed = place.is_none();
        if let Some(place) = place {
            relays.remove(place);
        }
        relays.insert(0, current);
        let mut candidates: Vec<Candidate> = relays
            .into_iter()
            .map(|relay| Candidate {
                relay,
                trips: Vec::new(),
            })
            .collect();
        for _ in 0..ROUNDS {
            // Together, so that whatever else slows the link down slows all of them.
            let trips = candidates.iter().map(|c| self.time_to(&c.relay));
            let trips = join_all(trips).await;
            for (candidate, trip) in candidates.iter_mut().zip(trips) {
                candidate.trips.push(trip.ok());
            }
        }
        let current = candidates.remove(0);
        let urgent = is_removed || current.trips.iter().all(Option::is_none);
        let best = candidates
            .into_iter()
            .filter(|c| c.trips.iter().flatten().count() * 2 > ROUNDS)
            .min_by_key(|c| c.trips.iter().flatten().min().copied())?;
        (urgent || is_worth_moving(&current.trips, &best.trips)).then_some(Better {
            candidate: best,
            urgent,
        })
    }

    /// Opens the new tunnels first, so that the move takes no time and a relay that refuses this
    /// device is never moved to.
    async fn prepare(self: &Arc<Self>, better: Better) -> Option<(Candidate, Vec<Link>)> {
        let Better { candidate, urgent } = better;
        loop {
            if !urgent {
                self.wait_until_unused().await;
            }
            let relay = &candidate.relay;
            let dial = |idx| {
                let port = relay.ports.usual();
                self.dial(relay, Network::Main, port, self.packet_size(idx), false)
            };
            // One alone first. A relay blocks an address after a few refusals.
            let mut links = vec![dial(1).await.ok()?];
            let more = join_all((2..=self.width.of(self.config.num_carriers)).map(dial)).await;
            links.extend(more.into_iter().flatten());
            if urgent {
                return Some((candidate, links));
            }
            if tokio::time::timeout(PREPARED_FOR, self.wait_until_unused())
                .await
                .is_ok()
            {
                return Some((candidate, links));
            }
        }
    }

    /// Returns once no page, transfer or call is under way. Connections that apps keep open without
    /// using them do not count.
    async fn wait_until_unused(&self) {
        loop {
            let (_, unanswered) = self.streams.count();
            if unanswered == 0 && !self.in_call() && self.activity.is_quiet_for(QUIET) {
                return;
            }
            tokio::time::sleep(QUIET / 6).await;
        }
    }

    async fn move_to_relay(&self, candidate: Candidate, links: Vec<Link>) {
        info!(relay = %candidate.relay.name, "moving to a nearer relay");
        *self.relay.lock().unwrap_or_else(PoisonError::into_inner) = candidate.relay;
        for network in [Network::Main, Network::Extra] {
            self.streams.forget_rtt(network);
        }
        self.early.start_over();
        self.drop_call_path();
        self.last_failure.clear();
        self.start_new_session(self.session(), "moved to another relay")
            .await;
        *self.prepared.lock().unwrap_or_else(PoisonError::into_inner) = links;
        self.accepted.store(true, Ordering::Relaxed);
        self.network_epoch.send_modify(|n| *n += 1);
        for carrier in self.all_carriers().await {
            self.retire(&carrier).await;
        }
        self.redial_now();
    }
}

/// Compares trips made at the same time, and goes by the middle one, so that one lucky or unlucky
/// packet does not decide.
fn is_worth_moving(current: &[Option<Duration>], other: &[Option<Duration>]) -> bool {
    let mut saved: Vec<f64> = current
        .iter()
        .zip(other)
        .map(|(current, other)| match (current, other) {
            (Some(current), Some(other)) => {
                let worth = WORTH.as_secs_f64().max(current.as_secs_f64() * WORTH_SHARE);
                current.as_secs_f64() - other.as_secs_f64() - worth
            }
            (None, Some(_)) => f64::INFINITY,
            (_, None) => f64::NEG_INFINITY,
        })
        .collect();
    saved.sort_by(f64::total_cmp);
    saved
        .get(saved.len() / 2)
        .is_some_and(|middle| *middle > 0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trips(ms: [u64; 3]) -> Vec<Option<Duration>> {
        ms.map(|ms| (ms > 0).then(|| Duration::from_millis(ms)))
            .to_vec()
    }

    #[test]
    fn only_a_clear_and_repeated_gain_is_worth_moving_for() {
        let cases = [
            ([95, 96, 95], [15, 14, 15], true),
            ([15, 15, 15], [10, 10, 10], false),
            // One slow packet on the current relay.
            ([15, 400, 15], [14, 14, 14], false),
            // Satellite: 20 ms of 600 is within its usual variation, 90 is not.
            ([600, 604, 599], [580, 585, 579], false),
            ([690, 694, 689], [600, 640, 599], true),
            // Lost packets on either side.
            ([95, 0, 95], [15, 14, 0], true),
            ([95, 95, 95], [15, 0, 0], false),
        ];
        for (current, other, expected) in cases {
            let got = is_worth_moving(&trips(current), &trips(other));
            assert_eq!(got, expected, "{current:?} {other:?}");
        }
    }
}
