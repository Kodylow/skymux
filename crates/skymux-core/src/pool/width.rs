//! How many of its connections a pool opens.
//!
//! Each connection guesses by itself how much the link can hold, so on a slow link eight of them
//! together send far too much. The rest is dropped and sent again: up to a tenth of a download's
//! time. Far links and fast links are where many connections help, so a pool starts with a few and
//! opens the others once the link turns out to be one of those.

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

use super::redial::LEADERS;
use super::state::CarrierPool;

/// How many a pool opens first. They try the relay's other ports and small packets between them.
const FIRST: usize = 2;
/// A trip that only a high satellite takes.
const FAR: Duration = Duration::from_millis(300);
/// This much within [`FAST_WITHIN`] takes 16 Mbps. Slow mobile links reach 4 Mbps for a moment.
const FAST: usize = 1_000_000;
const FAST_WITHIN: Duration = Duration::from_millis(500);
/// How long the first ones have before others help to get through at all.
const HEAD_START: Duration = Duration::from_secs(1);

pub(super) struct Width {
    /// Whether the link takes all connections.
    all: watch::Sender<bool>,
    /// When this count of arriving bytes began.
    arrived: Mutex<(Instant, usize)>,
}

impl Width {
    pub(super) fn new() -> Self {
        Self {
            all: watch::Sender::new(!skymux_proto::trace::on('w')),
            arrived: Mutex::new((Instant::now(), 0)),
        }
    }

    /// How many of `slots` connections to keep open.
    pub(super) fn of(&self, slots: usize) -> usize {
        if *self.all.borrow() {
            slots
        } else {
            slots.min(FIRST)
        }
    }

    /// Counts `bytes` that arrived.
    pub(super) fn arrived(&self, bytes: usize) {
        if *self.all.borrow() {
            return;
        }
        let mut arrived = self.arrived.lock().unwrap_or_else(PoisonError::into_inner);
        if arrived.0.elapsed() > FAST_WITHIN {
            *arrived = (Instant::now(), 0);
        }
        arrived.1 += bytes;
        if arrived.1 >= FAST {
            self.open_all();
        }
    }

    /// The shortest trip to the relay and back so far.
    pub(super) fn trip(&self, trip: Duration) {
        if trip >= FAR {
            self.open_all();
        }
    }

    fn open_all(&self) {
        self.all
            .send_if_modified(|all| !std::mem::replace(all, true));
    }

    /// The device is on another network.
    pub(super) fn start_over(&self) {
        self.all.send_replace(false);
    }
}

impl CarrierPool {
    /// Waits until the link should have a connection in slot `idx` of the main network.
    pub(super) async fn wait_until_wanted(&self, idx: usize) {
        if idx <= FIRST {
            return;
        }
        let mut all = self.width.all.subscribe();
        let is_cut_off = async {
            loop {
                let changed = self.carriers_changed.notified();
                if !self.is_let_in().await {
                    tokio::time::sleep(HEAD_START).await;
                    if !self.is_let_in().await {
                        return;
                    }
                }
                changed.await;
            }
        };
        tokio::select! {
            // The sender lives as long as `self`.
            _ = all.wait_for(|all| *all) => {}
            () = is_cut_off, if idx <= LEADERS => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_slow_link_keeps_two_connections() {
        let width = Width::new();
        width.trip(Duration::from_millis(90));
        for _ in 0..100 {
            // 2 Mbps.
            width.arrived(25_000);
            tokio::time::advance(Duration::from_millis(100)).await;
        }
        assert_eq!(width.of(8), 2);
        assert_eq!(width.of(1), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_fast_link_takes_all_until_the_network_changes() {
        let width = Width::new();
        for _ in 0..5 {
            // 32 Mbps.
            width.arrived(400_000);
            tokio::time::advance(Duration::from_millis(100)).await;
        }
        assert_eq!(width.of(8), 8);
        width.start_over();
        assert_eq!(width.of(8), 2);
    }

    #[test]
    fn a_far_link_takes_all() {
        let width = Width::new();
        width.trip(Duration::from_millis(600));
        assert_eq!(width.of(8), 8);
    }
}
