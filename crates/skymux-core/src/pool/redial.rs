//! Keeps each slot connected: when to dial, when to wait, and when to dial a spare.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use skymux_proto::Network;
use tokio::sync::watch;
use tokio::task::JoinError;
use tokio::time::Instant;
use tracing::debug;

use super::link::Link;
use super::ports::SCOUT;
use super::state::CarrierPool;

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
/// the relay blocks a pass at an address after 5 rejected dials. Several, because on a bad link one
/// lost packet delays a dial by seconds.
pub(super) const LEADERS: usize = 4;
/// How long the other slots wait for the leaders before dialing anyway.
const LEADER_HEAD_START: Duration = Duration::from_secs(5);
/// Waits between dials after the relay rejects the pass. Only one slot dials, and the
/// second wait outlasts the relay's 5 minute failure window, so this never gets the
/// address blocked.
const REJECTED_FIRST_RETRY: Duration = Duration::from_secs(60);
const REJECTED_RETRY: Duration = Duration::from_secs(330);
/// Quiet period after a spare turned out not to be needed.
const FALSE_ALARM_COOLDOWN: Duration = Duration::from_secs(10);

/// How serving a link ended.
struct Served {
    result: Result<()>,
    /// A link that is already connected to replace it.
    next: Option<Link>,
    /// It ended by itself, or stopped answering.
    broke: bool,
}

impl Served {
    fn broke(result: Result<()>, next: Option<Link>) -> Self {
        Self {
            result,
            next,
            broke: true,
        }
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
    pub(super) async fn maintain_carrier(self: &Arc<Self>, idx: usize) {
        let mut failures = 0;
        let mut network = self.epoch_of(idx);
        // A link that is already connected, or being dialed, to replace a dying carrier.
        let mut spare: Option<Link> = None;
        let mut rejected_waits = 0;
        loop {
            if spare.is_none() && self.network_of(idx) == Network::Main {
                spare = self.take_prepared(self.packet_size(idx));
                network.borrow_and_update();
            }
            let link = match spare.take() {
                Some(link) => Ok(link),
                None => {
                    if self.network_of(idx) == Network::Main {
                        self.wait_until_wanted(idx).await;
                    }
                    network.borrow_and_update();
                    if idx > LEADERS && !self.was_accepted.load(Ordering::Relaxed) {
                        self.wait_for_leaders().await;
                    }
                    if self.last_failure.is_rejected() {
                        self.wait_out_rejection(idx, rejected_waits).await;
                        rejected_waits += 1;
                    } else {
                        rejected_waits = 0;
                    }
                    let dial = async {
                        if self.network_of(idx) == Network::Main {
                            self.activity.wait_online().await;
                        }
                        self.dial_link(idx).await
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
                // The pool moved to another relay while this one was being dialed.
                Ok(link) if link.relay.name != self.relay().name => continue,
                Ok(link) => {
                    let (relay, port, let_in) =
                        (link.relay.clone(), link.port, link.let_in.clone());
                    let Served {
                        result,
                        next,
                        broke,
                    } = self.serve_with_spare(idx, link).await;
                    spare = next;
                    if !let_in.load(Ordering::Relaxed) {
                        // Something on the way may only have disliked the longer request.
                        relay.ports.learned_nothing(port);
                    } else if !network.has_changed().unwrap_or(false) {
                        relay.ports.ended(port, connected_at.elapsed(), broke);
                    }
                    if connected_at.elapsed() >= PROVEN_LIFETIME || spare.is_some() {
                        failures = 0;
                    } else {
                        failures += 1;
                    }
                    result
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
                        self.start_new_session(self.session(), "the relay rejected the pass")
                            .await;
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

    /// Keeps slot `idx` of the extra network connected while that network is on and needed.
    pub(super) async fn maintain_extra_carrier(self: &Arc<Self>, idx: usize) {
        let mut extra = self.extra.subscribe();
        loop {
            // The sender lives as long as `self`.
            let _ = extra.wait_for(Option::is_some).await;
            let helping = async {
                self.demand.wait_busy().await;
                tokio::select! {
                    () = self.maintain_carrier(idx) => {}
                    () = self.demand.wait_quiet() => {}
                }
            };
            tokio::select! {
                () = helping => {}
                _ = extra.changed() => {}
            }
            for c in self.all_carriers().await {
                if c.id == idx {
                    self.retire(&c).await;
                }
            }
        }
    }

    /// Changes when the connections of slot `idx` have lost their network. The extra network is
    /// turned off and on instead.
    fn epoch_of(&self, idx: usize) -> watch::Receiver<u64> {
        match self.network_of(idx) {
            Network::Main => self.network_epoch.subscribe(),
            Network::Extra => self.extra_epoch.subscribe(),
        }
    }

    /// Serve `link` until its carrier dies. If the carrier stalls, dial a spare while
    /// waiting to see whether it recovers. If it has not when the spare connects, return
    /// the spare and leave the old carrier draining, in case what is on it still arrives.
    async fn serve_with_spare(self: &Arc<Self>, idx: usize, link: Link) -> Served {
        let pool = self.clone();
        let mut serving = tokio::spawn(async move { pool.serve_link(idx, link).await });
        let ended = |res: Result<Result<()>, JoinError>| res.unwrap_or_else(|e| Err(e.into()));
        let mut quiet_until = Instant::now();
        let mut failures = 0;
        loop {
            let another_port = tokio::select! {
                res = &mut serving => return Served::broke(ended(res), None),
                () = self.stalled[idx - 1].notified() => false,
                () = self.another_port(idx), if idx == SCOUT => true,
            };
            let Some(carrier) = self.carriers.read().await.get(&idx).cloned() else {
                continue;
            };
            if !another_port && (Instant::now() < quiet_until || !self.is_stalled(&carrier).await) {
                continue;
            }
            let mut network = self.epoch_of(idx);
            let dialing = self.dial_link(idx);
            tokio::pin!(dialing);
            let spare = tokio::select! {
                res = &mut serving => {
                    // It died while the spare was on its way: keep waiting for that one.
                    let spare = tokio::select! {
                        spare = &mut dialing => spare.ok(),
                        _ = network.changed() => None,
                    };
                    return Served::broke(ended(res), spare);
                }
                spare = &mut dialing => spare,
            };
            match spare {
                Ok(spare) => {
                    if self.is_stalled(&carrier).await {
                        self.record_eviction(&carrier).await;
                        self.drain(carrier).await;
                        return Served::broke(Ok(()), Some(spare));
                    }
                    if another_port {
                        self.drain(carrier).await;
                        return Served {
                            result: Ok(()),
                            next: Some(spare),
                            broke: false,
                        };
                    }
                    failures = 0;
                    quiet_until = Instant::now() + FALSE_ALARM_COOLDOWN;
                }
                Err(_) if another_port => {}
                Err(_) => {
                    failures += 1;
                    tokio::select! {
                        res = &mut serving => return Served::broke(ended(res), None),
                        () = self.wait_to_redial(idx, failures) => {}
                    }
                    // Look again at once: a carrier behind a proxy that acknowledges
                    // everything can stay here for as long as the link is down.
                    self.stalled[idx - 1].notify_one();
                }
            }
        }
    }

    /// Wait until there is another port to try and slot `idx` has a carrier to move to it.
    async fn another_port(&self, idx: usize) {
        self.ports_learned.notified().await;
        loop {
            let changed = self.carriers_changed.notified();
            if self.carriers.read().await.contains_key(&idx) {
                return;
            }
            changed.await;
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
        let mut network = self.epoch_of(idx);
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
        let mut network = self.epoch_of(idx);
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

    #[test]
    fn backoff_grows_to_the_cap_and_starts_at_zero() {
        assert_eq!(backoff(0), Duration::ZERO);
        assert_eq!(backoff(1), BACKOFF_BASE);
        assert!(backoff(2) > backoff(1));
        assert_eq!(backoff(1000), BACKOFF_CAP);
    }
}
