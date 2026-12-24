//! How much room the largest transfers make for a page that is on its way.

use std::time::Duration;
use tokio::time::Instant;

use crate::slots::Key;

/// The largest transfers may have only this share of their limit while a page is on its way and the
/// last round waited in a queue. Without a queue they are in nobody's way.
const BESIDE_PAGE: f64 = 0.7;
/// The same near by, whether or not a queue shows. A page is over sooner there than a queue can show.
const NEAR_BESIDE_PAGE: f64 = 0.35;
/// Round trips that a page counts as on its way after its last piece. Most then ask for more.
const PAGE_LASTS: u32 = 6;
/// Pages come in bursts. A chat that sends a little all the time looks the same, and would hold up a
/// download for as long as it goes on. So this much time near by is all there is at once, and a
/// tenth of the time that passes comes back.
const NEAR_BUDGET: Duration = Duration::from_secs(1);
const COMES_BACK: f64 = 0.1;
/// Once it is used up, this much has to come back first.
const ENOUGH_AGAIN: Duration = Duration::from_millis(500);

/// The page that others make room for.
pub(super) struct Room {
    /// When its last piece went out, and of which stream.
    last: Option<(Instant, Option<Key>)>,
    /// What was left of the budget then.
    left: Duration,
    used_up: bool,
}

impl Room {
    pub(super) fn new() -> Self {
        Self {
            last: None,
            left: NEAR_BUDGET,
            used_up: false,
        }
    }

    /// Notes a piece of a page. Answers take `answers_in` on this link.
    pub(super) fn page(&mut self, stream: Option<Key>, answers_in: Duration, now: Instant) {
        if let Some((at, _)) = self.last {
            let passed = now - at;
            if !self.used_up {
                let used = passed.min(answers_in * PAGE_LASTS);
                self.used_up = used >= self.left;
                self.left = self.left.saturating_sub(used);
            }
            self.left = (self.left + passed.mul_f64(COMES_BACK)).min(NEAR_BUDGET);
            self.used_up &= self.left < ENOUGH_AGAIN;
        }
        self.last = Some((now, stream));
    }

    /// The share of its limit that `stream`, one of the largest, may have.
    pub(super) fn share(
        &self,
        stream: Option<Key>,
        answers_in: Duration,
        near: bool,
        queued: bool,
        now: Instant,
    ) -> f64 {
        // The start of a transfer looks like a page, but is none it has to wait for.
        let Some((at, _)) = self.last.filter(|(_, by)| *by != stream) else {
            return 1.0;
        };
        let passed = now - at;
        if passed >= answers_in * PAGE_LASTS {
            1.0
        } else if near && !self.used_up && passed < self.left {
            NEAR_BESIDE_PAGE
        } else if queued {
            BESIDE_PAGE
        } else {
            1.0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRIP: Duration = Duration::from_millis(50);

    /// The share of ten seconds in which a transfer makes room near by for pieces `gap` apart.
    fn held(gap: Duration, before: Duration) -> f64 {
        let start = Instant::now();
        let mut room = Room::new();
        let (mut held, mut next) = (0, start);
        let step = Duration::from_millis(5);
        let steps = |time: Duration| (time.as_millis() / step.as_millis()) as u32;
        for i in 0..steps(before + Duration::from_secs(10)) {
            let now = start + step * i;
            if now >= next {
                room.page(None, TRIP, now);
                next = now + gap;
            }
            let mut slots = crate::slots::Slots::default();
            let large = Some(slots.insert(()));
            if i >= steps(before) && room.share(large, TRIP, true, false, now) < 1.0 {
                held += 1;
            }
        }
        f64::from(held) / f64::from(steps(Duration::from_secs(10)))
    }

    #[test]
    fn a_trickle_does_not_hold_a_transfer_up_for_long() {
        for gap in [20, 200, 500, 1000] {
            let share = held(Duration::from_millis(gap), Duration::from_secs(30));
            assert!(share < 0.15, "every {gap} ms: {share}");
        }
    }

    #[test]
    fn a_page_gets_room_at_once_and_while_it_loads() {
        // Two short pages, five seconds apart.
        assert!(held(Duration::from_secs(5), Duration::ZERO) > 0.05);
        let now = Instant::now();
        let mut room = Room::new();
        let mut slots = crate::slots::Slots::default();
        let large = Some(slots.insert(()));
        for i in 0..15 {
            let now = now + TRIP * i;
            room.page(None, TRIP, now);
            assert!(room.share(large, TRIP, true, false, now) < 1.0, "{i}");
        }
    }
}
