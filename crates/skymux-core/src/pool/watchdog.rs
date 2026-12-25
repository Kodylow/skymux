//! Pings the carriers and acts on the ones that stop answering.

use std::sync::Arc;
use std::time::Duration;

use skymux_proto::{Frame, Network};
use tokio::time::Instant;

use crate::carrier::Carrier;
use crate::stream::StreamWatch;

use super::stall::{stall_limits, Stall};
use super::state::CarrierPool;

/// How long an app waits for an answer when there is no carrier. Then it hears that the connection
/// is gone, so that it can try again or go another way.
const ANSWER_LIMIT: Duration = Duration::from_secs(60);
/// How long everything else waits: transfers, and connections that nobody is using. The relay gives
/// up on them after as long.
const CUT_OFF_LIMIT: Duration = Duration::from_secs(900);
/// How often to look whether an app waits, while the relay is away.
const LOOK_AGAIN: Duration = Duration::from_secs(1);
/// Hedged requests need two carriers that answer.
const MIN_ANSWERING: usize = 2;
/// Between pings on an extra network that nothing else is on.
const EXTRA_HEARTBEAT: Duration = Duration::from_secs(20);
/// Nobody waits for anything after this long.
const QUIET: Duration = Duration::from_secs(3);
/// With a longer round trip, an upload takes too long to find out how fast it may go.
const FAR_MS: f64 = 200.0;

impl CarrierPool {
    /// Wait for the next heartbeat, or first for the moment to see whether it can wait longer.
    ///
    /// The loop below does other work while this is unfinished, so this must not take a lock: it
    /// could be handed one then, and everyone else, the loop included, would wait for it forever.
    async fn heartbeat(&self, idle: bool) {
        if !self.config.blackhole_watchdog {
            tokio::time::sleep(Duration::from_secs(12)).await;
        } else if idle {
            self.activity.wait_idle().await;
        } else {
            self.activity.wait_active().await;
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

    /// Pings cost data on the extra network, so they are only sent there while something is on its
    /// way, or to keep the connection open.
    async fn is_worth_a_ping(&self, c: &Carrier) -> bool {
        c.network == Network::Main
            || c.outbox.in_flight(c.lane) > 0
            || c.load.lock().await.last_ping.elapsed() >= EXTRA_HEARTBEAT
    }

    /// Whether to find out now how fast the way to the relay is, so that the first large upload
    /// knows. That takes 42 KB, or twice that if a lost packet spoils it.
    async fn should_probe(&self) -> bool {
        if !self.activity.is_quiet_for(QUIET) || self.streams.count().0 > 0 {
            return false;
        }
        for c in self.all_carriers().await {
            if c.network == Network::Main && c.is_alive() {
                let load = c.load.lock().await;
                // Equipment on a plane may answer the connection's handshake. Pings go all the way.
                if load.rtt_sampled {
                    return load.ewma_rtt_ms >= FAR_MS;
                }
            }
        }
        false
    }

    pub(super) async fn keepalive_and_watchdog_loop(&self) {
        enum Wake {
            Heartbeat,
            Early,
            Verdict,
        }
        let mut seq: u64 = 0;
        let mut next_verdict: Option<Instant> = None;
        let mut idle = false;
        let mut probed = false;
        let mut heartbeat = Box::pin(self.heartbeat(idle));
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
            self.start_over_if_slept().await;
            if !probed && self.should_probe().await {
                probed = true;
                self.streams.outbox.probe(Network::Main);
            }
            if matches!(wake, Wake::Heartbeat) {
                idle = self.config.blackhole_watchdog && !idle && !self.awaiting_pong().await;
                heartbeat.set(self.heartbeat(idle));
                if idle {
                    continue;
                }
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
                if !ping || !c.is_alive() || !self.is_worth_a_ping(&c).await {
                    continue;
                }
                seq += 1;
                let sent_ms = self.started_at.elapsed().as_millis() as u64;
                let _ = c.send_frame(Frame::ping(seq, sent_ms));
                let mut st = c.load.lock().await;
                st.last_ping = Instant::now();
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
        let mut answering = [0; 2];
        for c in self.all_carriers().await {
            if !c.is_alive() {
                continue;
            }
            let (stall, worsens_in) = self.stall_of(&c).await;
            if let Some(after) = worsens_in {
                let at = Instant::now() + after;
                next = Some(next.map_or(at, |v| v.min(at)));
            }
            let outbox = &self.streams.outbox;
            outbox.set_stalled(c.lane, stall >= Stall::Late);
            match stall {
                Stall::None => answering[c.network as usize] += 1,
                Stall::Late | Stall::Lost => stalled.push((c.clone(), stall)),
                Stall::Dead => {
                    if self.may_lose_large_packets(&c).await {
                        self.use_small_packets().await;
                    }
                    self.evict_stalled(&c).await;
                }
            }
        }
        self.give_up_when_cut_off().await;
        // Drained carriers are only kept until what is on them has arrived.
        let mut finished = Vec::new();
        for c in self.draining.lock().await.iter() {
            let recovered = c.load.lock().await.pending_ping_sent.is_none();
            if recovered && c.edge_requests.lock().await.is_empty() {
                finished.push(c.clone());
            }
        }
        for c in finished {
            self.retire(&c).await;
        }
        if !stalled.is_empty() {
            let (open, unanswered) = self.streams.count();
            if answering[Network::Main as usize] == 0 && open > 0 {
                self.demand.need_now();
            }
            if answering == [0; 2] && unanswered > 0 {
                self.redial_now();
            }
            self.carriers_changed.notify_waiters();
        }
        for (c, stall) in stalled {
            if stall >= Stall::Lost && self.may_lose_large_packets(&c).await {
                self.use_small_packets().await;
            }
            // One quiet carrier is probably resending a lost packet, and pages can use
            // the others. When nearly all are quiet, the link moved: replace them now.
            if stall >= Stall::Lost || answering[c.network as usize] < MIN_ANSWERING {
                self.stalled[c.id - 1].notify_one();
            }
        }
        next
    }

    /// End streams after too long without any carrier.
    async fn give_up_when_cut_off(&self) {
        // What answers for the relay may accept connections while the relay itself is down.
        let connected = self.is_let_in().await;
        let mut since = self.cut_off_since.lock().await;
        if connected {
            *since = None;
            return;
        }
        let cut_off = since.get_or_insert_with(Instant::now).elapsed();
        if cut_off >= CUT_OFF_LIMIT {
            *since = None;
            drop(since);
            // Joining the old session would only be refused, a round trip or more later.
            self.start_new_session(self.session(), "cut off for too long")
                .await;
        } else if cut_off >= ANSWER_LIMIT {
            self.streams.reset_waiting();
        }
    }

    /// Returns once an app waits for an answer on this stream and the relay has been away for `time`.
    /// Without an app waiting, or for a transfer, that is never.
    pub async fn left_waiting(&self, stream: &StreamWatch, time: Duration) {
        let mut away_since = None;
        loop {
            let changed = self.carriers_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.is_let_in().await {
                away_since = None;
                changed.await;
                continue;
            }
            let away = away_since.get_or_insert_with(Instant::now).elapsed();
            if away >= time && stream.awaits_answer() {
                return;
            }
            tokio::time::sleep(LOOK_AGAIN).await;
        }
    }

    /// Give up on a dead carrier.
    async fn evict_stalled(&self, c: &Arc<Carrier>) {
        let drained = self.draining.lock().await.iter().any(|d| Arc::ptr_eq(d, c));
        if !drained {
            self.record_eviction(c).await;
        }
        self.retire(c).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PoolConfig;

    #[tokio::test]
    async fn connections_that_the_relay_never_let_in_are_no_connection() {
        let front = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = PoolConfig::default();
        config.relay_addr = format!("ws://{}/mux", front.local_addr().unwrap());
        config.allow_insecure_ws = true;
        config.auth_token = Some("a-token-for-this-test".into());
        let pool = CarrierPool::start_ws(config).unwrap();
        // It accepts them and says nothing.
        let mut accepted = Vec::new();
        while pool.carriers.read().await.is_empty() {
            let wait = Duration::from_millis(20);
            accepted.extend(tokio::time::timeout(wait, front.accept()).await);
        }
        pool.give_up_when_cut_off().await;
        assert!(pool.cut_off_since.lock().await.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn carriers_that_connect_while_a_heartbeat_starts_freeze_nothing() {
        let mut config = PoolConfig::default();
        config.relay_addr = "ws://127.0.0.1:1/mux".to_string();
        config.blackhole_watchdog = true;
        let pool = CarrierPool::start_ws(config).unwrap();
        // Two carriers register one after the other, just as a heartbeat looks at the list.
        let first = pool.carriers.write().await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        let second = tokio::spawn({
            let pool = pool.clone();
            async move { drop(pool.carriers.write().await) }
        });
        tokio::task::yield_now().await;
        pool.heartbeat_wake.notify_one();
        tokio::time::sleep(Duration::from_millis(10)).await;
        drop(first);
        let registered = tokio::time::timeout(Duration::from_secs(60), second).await;
        assert!(registered.is_ok(), "the second one still waits");
    }
}
