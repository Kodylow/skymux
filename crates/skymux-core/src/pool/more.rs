//! More connections, on networks that hold each one back.
//!
//! Some networks limit every connection instead of every device, and there more of them carry more.
//! Elsewhere they only cost memory. A transfer tells the two apart: open a few more while it runs,
//! and keep them if it gets clearly faster.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::{Instant, MissedTickBehavior};
use tracing::info;

use super::extra::EXTRA_CARRIERS;
use super::state::CarrierPool;

/// Connections beyond the usual ones. A browser without SkyMux opens many more than both together.
pub(super) const MORE_CARRIERS: usize = 8;
/// Opened at a time.
const STEP: usize = 4;
/// How long one speed is measured, in ticks.
const TICK: Duration = Duration::from_millis(500);
const TICKS: usize = 6;
/// A transfer below this many bytes a second says little, and on such a link the handshakes hurt.
const WORTH_TRYING: f64 = 100_000.0;
/// Every tick of a steady transfer has at least this share of the average.
const STEADY: f64 = 0.6;
/// How much faster it has to get. Four more on top of eight make it 1.5 times as fast if only the
/// limit for each connection counts.
const CLEARLY: f64 = 1.25;
/// Time for new connections to open and get up to speed, in round trips.
const WARM_UP_ROUNDS: u32 = 10;
/// Until the next try after one that did not help.
const TRY_AGAIN: Duration = Duration::from_secs(1800);

impl CarrierPool {
    /// Finds out how many connections this network needs. Runs for as long as the pool.
    pub(super) async fn try_more_connections(self: &Arc<Self>) {
        let mut network = self.network_epoch.subscribe();
        loop {
            network.borrow_and_update();
            tokio::select! {
                () = self.climb() => {}
                _ = network.changed() => {}
            }
        }
    }

    async fn climb(&self) {
        loop {
            let now = *self.more.borrow();
            if now >= MORE_CARRIERS {
                std::future::pending::<()>().await;
            }
            let before = self.steady_speed().await;
            self.more.send_replace((now + STEP).min(MORE_CARRIERS));
            tokio::time::sleep(self.streams.min_rtt() * WARM_UP_ROUNDS).await;
            let after = self.speed().await;
            let is_faster = after.is_some_and(|after| after > before * CLEARLY);
            info!(before, after, is_faster, "tried more connections");
            if !is_faster {
                self.more.send_replace(now);
                tokio::time::sleep(TRY_AGAIN).await;
            }
        }
    }

    /// The speed of a transfer that has reached one, waiting until there is one.
    async fn steady_speed(&self) -> f64 {
        let mut last: Option<f64> = None;
        loop {
            self.demand.wait_busy().await;
            let speed = self.speed().await.filter(|speed| *speed > WORTH_TRYING);
            // Still speeding up would look like the new connections' work.
            if let (Some(last), Some(speed)) = (last, speed) {
                if speed < last * 1.1 && last < speed * 1.1 {
                    return speed.max(last);
                }
            }
            last = speed;
        }
    }

    /// Bytes a second that arrive now, or `None` if they come and go.
    async fn speed(&self) -> Option<f64> {
        let mut ticks = tokio::time::interval(TICK);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        ticks.tick().await;
        let began = Instant::now();
        let first = self.bytes_rx.load(Ordering::Relaxed);
        let (mut last, mut least) = (first, u64::MAX);
        for _ in 0..TICKS {
            ticks.tick().await;
            let now = self.bytes_rx.load(Ordering::Relaxed);
            least = least.min(now - last);
            last = now;
        }
        let average = (last - first) as f64 / TICKS as f64;
        (least as f64 >= average * STEADY)
            .then(|| (last - first) as f64 / began.elapsed().as_secs_f64())
    }

    /// Keeps slot `idx` connected while this network needs it.
    pub(super) async fn maintain_more_carrier(self: &Arc<Self>, idx: usize) {
        let nth = idx - self.config.num_carriers - EXTRA_CARRIERS - 1;
        let mut more = self.more.subscribe();
        let mut fewer = self.more.subscribe();
        loop {
            // The sender lives as long as `self`.
            let _ = more.wait_for(|more| nth < *more).await;
            tokio::select! {
                () = self.maintain_carrier(idx) => {}
                _ = fewer.wait_for(|more| nth >= *more) => {}
            }
            for c in self.all_carriers().await {
                if c.id == idx {
                    self.retire(&c).await;
                }
            }
        }
    }
}
