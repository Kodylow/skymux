//! Has the Wi-Fi radio awake at the moment an answer arrives.
//!
//! See [`RadioNudge`] for why it would sleep. The other end is known to be at least a certain time
//! away, so the radio may doze for that long after a request. Nudges start just before the earliest
//! moment an answer can come, and stop soon after it was due.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::Instant;

use crate::wifi::RadioNudge;

/// Shorter than any known radio stays on after a packet.
const NUDGE_EVERY: Duration = Duration::from_millis(30);
/// Nudges start this long before the answer can be here, because turning on takes a moment.
const EARLY: Duration = Duration::from_millis(15);
/// How long after that a website's answer is still expected.
const SITE_PATIENCE: Duration = Duration::from_millis(300);
/// The same for a relay's own answers, or for more of what is already arriving.
const RELAY_PATIENCE: Duration = Duration::from_millis(60);
/// Answers due this close together are covered by the same nudges.
const MERGE: Duration = Duration::from_millis(20);

struct Due {
    from: Instant,
    until: Instant,
}

#[derive(Default)]
struct State {
    /// `None` while the main network is not Wi-Fi.
    nudge: Option<RadioNudge>,
    /// When answers may arrive, earliest first.
    due: VecDeque<Due>,
}

/// Shared by everything that uses the network. All methods are callable from any task.
pub struct Radio {
    state: Mutex<State>,
    origin: Instant,
    /// When the last packet went either way, in milliseconds since `origin`.
    last_used_ms: AtomicU64,
    changed: Notify,
    nudges: AtomicU64,
}

impl Default for Radio {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            origin: Instant::now(),
            last_used_ms: AtomicU64::new(0),
            changed: Notify::new(),
            nudges: AtomicU64::new(0),
        }
    }
}

impl Radio {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The device now uses this network, or `None` if it is not Wi-Fi.
    pub fn set_network(&self, nudge: Option<RadioNudge>) {
        let mut state = self.state();
        state.due.clear();
        state.nudge = nudge;
    }

    /// Something was sent or received, so the radio is on.
    pub fn used(&self) {
        let now = self.origin.elapsed().as_millis() as u64;
        self.last_used_ms.store(now, Ordering::Relaxed);
    }

    /// Something was sent whose answer takes `round_trip` or longer. `from_site` if a website
    /// answers it, which takes time as well.
    pub fn expect_answer(&self, round_trip: Duration, from_site: bool) {
        self.used();
        let from = Instant::now() + round_trip;
        let patience = if from_site {
            SITE_PATIENCE
        } else {
            RELAY_PATIENCE
        };
        let until = from + patience;
        let mut state = self.state();
        if state.nudge.is_none() {
            return;
        }
        if let Some(last) = state.due.back_mut().filter(|last| from < last.from + MERGE) {
            last.until = last.until.max(until);
            return;
        }
        state.due.push_back(Due { from, until });
        if state.due.len() == 1 {
            self.changed.notify_one();
        }
    }

    /// Packets sent only to turn the radio on.
    pub fn nudges(&self) -> u64 {
        self.nudges.load(Ordering::Relaxed)
    }

    /// Nudges the radio for as long as it is polled.
    pub async fn run(&self) {
        loop {
            match self.next_step() {
                Some(at) => tokio::time::sleep_until(at).await,
                None => self.changed.notified().await,
            }
        }
    }

    /// Nudge the radio if it is time, and return when to look again. `None` if no answer is due.
    fn next_step(&self) -> Option<Instant> {
        let now = Instant::now();
        let mut state = self.state();
        while state.due.front().is_some_and(|due| due.until <= now) {
            state.due.pop_front();
        }
        let start = state.due.front()?.from - EARLY;
        if now < start {
            return Some(start);
        }
        let last_used = Duration::from_millis(self.last_used_ms.load(Ordering::Relaxed));
        let dozes_at = self.origin + last_used + NUDGE_EVERY;
        if now < dozes_at {
            return Some(dozes_at);
        }
        // An error means that the network just went away, and then nothing is due.
        if state.nudge.as_ref().is_some_and(|n| n.send().is_ok()) {
            self.nudges.fetch_add(1, Ordering::Relaxed);
        }
        self.used();
        Some(now + NUDGE_EVERY)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROUND_TRIP: Duration = Duration::from_millis(600);

    /// Runs for two seconds after one request and returns when nudges went out, in milliseconds.
    async fn nudges_after_a_request(from_site: bool) -> Vec<u128> {
        let radio = Radio::default();
        radio.set_network(Some(RadioNudge::to_nobody()));
        radio.expect_answer(ROUND_TRIP, from_site);
        let start = Instant::now();
        let mut sent = Vec::new();
        while let Some(at) = radio.next_step() {
            if radio.nudges() > sent.len() as u64 {
                sent.push(start.elapsed().as_millis());
            }
            tokio::time::sleep_until(at).await;
        }
        sent
    }

    #[tokio::test(start_paused = true)]
    async fn nudges_only_while_an_answer_may_arrive() {
        let sent = nudges_after_a_request(true).await;
        assert_eq!(sent.first(), Some(&585));
        assert!(*sent.last().unwrap() < 900, "{sent:?}");
        assert!(sent.windows(2).all(|two| two[1] - two[0] <= 31), "{sent:?}");
        let sent = nudges_after_a_request(false).await;
        assert!(*sent.last().unwrap() < 660, "{sent:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn arriving_data_needs_no_nudges() {
        let radio = Radio::default();
        radio.set_network(Some(RadioNudge::to_nobody()));
        radio.expect_answer(ROUND_TRIP, true);
        tokio::time::sleep(Duration::from_millis(580)).await;
        for _ in 0..30 {
            radio.used();
            radio.next_step();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(radio.nudges(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn stays_silent_without_wifi() {
        let radio = Radio::default();
        radio.expect_answer(ROUND_TRIP, true);
        assert!(radio.next_step().is_none());
    }
}
