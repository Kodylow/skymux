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
use tokio::sync::Mutex;
use tracing::info;

use crate::config::is_plaintext_ws_url;

use super::addrs::KnownAddrs;
use super::link::Link;
use super::state::CarrierPool;

/// Sisters a relay may name. More would only cost measurements.
const MAX_SISTERS: usize = 8;
/// Round trips compared between two relays.
const ROUNDS: usize = 3;
/// A move ends idle connections, so it has to save at least this much and this share of a trip.
const WORTH: Duration = Duration::from_millis(8);
const WORTH_SHARE: f64 = 0.05;
/// How long until the next comparison, if the device is in use then.
const LOOK_AGAIN: Duration = Duration::from_secs(600);
/// Without any carrier for this long, another relay may still answer.
const CUT_OFF: Duration = Duration::from_secs(4);
/// Pause between comparisons while cut off.
const CUT_OFF_PAUSE: Duration = Duration::from_secs(10);
/// No page or transfer is under way after this long without data.
const QUIET: Duration = Duration::from_secs(3);
/// Relays drop a new tunnel that stays silent for 10 s.
const PREPARED_FOR: Duration = Duration::from_secs(5);

struct Candidate {
    relay: Arc<str>,
    known: Mutex<KnownAddrs>,
    /// `None` where it did not answer.
    trips: Vec<Option<Duration>>,
}

struct Better {
    candidate: Candidate,
    /// The relay in use does not answer, so nothing on it is worth waiting for.
    urgent: bool,
}

impl CarrierPool {
    /// Takes note of the relays that `from` named, if this device was set up with `from`. A sister
    /// has no say, so the token only goes where the person's own relay sends it.
    pub(super) fn note_sisters(&self, from: &str, named: &str) {
        let is_pinned = self.config.relay_spki_pin_sha256.is_some();
        if self.config.from_sister || is_pinned || from != self.config.relay_addr {
            return;
        }
        let may_be_plaintext = is_plaintext_ws_url(from);
        let sisters: Vec<Arc<str>> = named
            .split(',')
            .map(str::trim)
            .filter(|s| s.starts_with("wss://") || may_be_plaintext && s.starts_with("ws://"))
            .filter(|s| *s != from)
            .take(MAX_SISTERS)
            .map(Arc::from)
            .collect();
        self.sisters.send_if_modified(|known| {
            let changed = *known != sisters;
            *known = sisters;
            changed
        });
    }

    /// Moves the pool to a nearer relay whenever there is one. Runs for as long as the pool.
    pub(super) async fn stay_with_nearest_relay(self: &Arc<Self>) {
        let mut sisters = self.sisters.subscribe();
        // The sender lives as long as `self`.
        let _ = sisters.wait_for(|s| !s.is_empty()).await;
        let mut network = self.network_epoch.subscribe();
        loop {
            network.borrow_and_update();
            let next = async {
                let better = self.find_better().await?;
                self.prepare(better).await
            };
            let next = tokio::select! {
                next = next => next,
                _ = network.changed() => continue,
            };
            if let Some((candidate, links)) = next {
                self.move_to(candidate, links).await;
                network.borrow_and_update();
            }
            tokio::select! {
                () = async {
                    tokio::time::sleep(LOOK_AGAIN).await;
                    self.demand.wait_busy().await;
                } => {}
                () = async {
                    tokio::time::sleep(CUT_OFF_PAUSE).await;
                    self.cut_off().await;
                } => {}
                _ = network.changed() => {}
            }
        }
    }

    /// Returns once there has been no carrier for a while.
    async fn cut_off(&self) {
        loop {
            while !self.carriers.read().await.is_empty() {
                tokio::time::sleep(CUT_OFF).await;
            }
            tokio::time::sleep(CUT_OFF).await;
            if self.carriers.read().await.is_empty() {
                return;
            }
        }
    }

    async fn find_better(&self) -> Option<Better> {
        let current = self.relay();
        let mut relays = vec![Arc::from(self.config.relay_addr.as_str())];
        relays.extend(self.sisters.borrow().iter().cloned());
        relays.sort_by_key(|relay| *relay != current);
        let mut candidates: Vec<Candidate> = relays
            .into_iter()
            .map(|relay| Candidate {
                relay,
                known: Mutex::default(),
                trips: Vec::new(),
            })
            .collect();
        for _ in 0..ROUNDS {
            // Together, so that whatever else slows the link down slows all of them.
            let trips = candidates.iter().map(|c| self.time_to(&c.relay, &c.known));
            let trips = join_all(trips).await;
            for (candidate, trip) in candidates.iter_mut().zip(trips) {
                candidate.trips.push(trip.ok());
            }
        }
        let current = candidates.remove(0);
        let urgent = current.trips.iter().all(Option::is_none);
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
    async fn prepare(&self, better: Better) -> Option<(Candidate, Vec<Link>)> {
        let Better { candidate, urgent } = better;
        loop {
            if !urgent {
                self.wait_until_unused().await;
            }
            let dial = || {
                let port = self.ports_of(&candidate.relay).usual();
                self.dial_ws(&candidate.relay, &candidate.known, Network::Main, port)
            };
            // One alone first. A relay blocks an address after a few refusals.
            let mut links = vec![dial().await.ok()?];
            let more = join_all((1..self.config.num_carriers).map(|_| dial())).await;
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

    async fn move_to(&self, candidate: Candidate, links: Vec<Link>) {
        info!(relay = %candidate.relay, "moving to a nearer relay");
        let Candidate { relay, known, .. } = candidate;
        *self.relay.lock().unwrap_or_else(PoisonError::into_inner) = relay;
        *self.known_addrs[Network::Main as usize].lock().await = known.into_inner();
        self.forget_relay_addrs(Network::Extra).await;
        for network in [Network::Main, Network::Extra] {
            self.streams.forget_rtt(network);
        }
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
