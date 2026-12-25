//! How much traffic one person may cost in a day. Whoever runs the relay pays for each gigabyte.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::time::Instant;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
/// Bytes at full speed in a day. A flight rarely needs a quarter of it.
const FULL_SPEED: u64 = 20 * 1000 * 1000 * 1000;
/// Bytes per second after that: 2 Mbps, enough for pages, messages and calls.
const SLOW: f64 = 250_000.0;

struct Day {
    ends: Instant,
    bytes: u64,
    /// When the next bytes may move, once the day's part is used up.
    next: Instant,
}

/// One person's traffic, over all of their sessions.
pub(crate) struct Traffic(Mutex<Day>);

impl Traffic {
    fn new() -> Self {
        let now = Instant::now();
        Self(Mutex::new(Day {
            ends: now + DAY,
            bytes: 0,
            next: now,
        }))
    }

    /// Counts bytes that arrived, and says how long to wait before asking for more.
    fn count(&self, bytes: usize) -> Duration {
        let mut day = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        if now >= day.ends {
            *day = Day {
                ends: now + DAY,
                bytes: 0,
                next: now,
            };
        }
        day.bytes = day.bytes.saturating_add(bytes as u64);
        if day.bytes <= FULL_SPEED {
            return Duration::ZERO;
        }
        day.next = day.next.max(now) + Duration::from_secs_f64(bytes as f64 / SLOW);
        day.next - now
    }

    pub(crate) async fn pace(&self, bytes: usize) {
        let wait = self.count(bytes);
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }

    fn is_over(&self) -> bool {
        let day = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        Instant::now() >= day.ends
    }
}

/// Everyone's traffic of the last day. It outlives their sessions, or connecting again would start a
/// new day.
#[derive(Default)]
pub(crate) struct AllTraffic(Mutex<HashMap<String, Arc<Traffic>>>);

impl AllTraffic {
    pub(crate) fn of(&self, person: &str) -> Arc<Traffic> {
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(traffic) = all.get(person) {
            return traffic.clone();
        }
        all.retain(|_, traffic| Arc::strong_count(traffic) > 1 || !traffic.is_over());
        let traffic = Arc::new(Traffic::new());
        all.insert(person.to_string(), traffic.clone());
        traffic
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_person_slows_down_after_the_days_part_even_when_connecting_again() {
        const PIECE: usize = 1_000_000;
        let all = AllTraffic::default();
        for _ in 0..FULL_SPEED / PIECE as u64 {
            assert_eq!(all.of("greedy").count(PIECE), Duration::ZERO);
        }
        assert_eq!(all.of("greedy").count(PIECE), Duration::from_secs(4));
        // Two downloads share the slow speed.
        assert_eq!(all.of("greedy").count(PIECE), Duration::from_secs(8));
        assert_eq!(all.of("other").count(PIECE), Duration::ZERO);

        tokio::time::advance(DAY).await;
        assert_eq!(all.of("greedy").count(PIECE), Duration::ZERO);
        all.of("next");
        assert_eq!(all.0.lock().unwrap().len(), 2, "the other one is forgotten");
    }
}
