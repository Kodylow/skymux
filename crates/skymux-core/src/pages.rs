//! About how many pages and app screens someone opened, going by when connections start.
//!
//! Nothing here looks at where a connection goes. A page needs several of them within moments, while
//! an app that checks for messages needs one or two. So a few that start close together count as one
//! page, however many follow. It misses pages that reuse a connection, need fewer, or come right after
//! another one. Chrome over a simulated satellite link opened 3 times 6 pages, which counted as 6, 3
//! and 4; without [`SAME_PAGE`] it was up to 9, because slow pages open connections in waves.

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Connections further apart than this belong to different pages.
const TOGETHER: Duration = Duration::from_secs(5);
/// This many of them make a page.
const PAGE: u32 = 3;
/// For this long after a page was counted, more connections probably belong to it.
const SAME_PAGE: Duration = Duration::from_secs(15);

/// A count of pages. Callable from any task.
#[derive(Debug, Default)]
pub struct PageCount(Mutex<State>);

#[derive(Debug, Default)]
struct State {
    pages: u64,
    /// When the latest page was counted.
    counted: Option<Instant>,
    /// When the latest connection started.
    latest: Option<Instant>,
    /// Connections that started close together until then.
    together: u32,
}

impl PageCount {
    /// Notes that a connection for an app starts.
    pub fn connection(&self) {
        self.connection_at(Instant::now());
    }

    fn connection_at(&self, now: Instant) {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let is_within = |time: Option<Instant>, limit| {
            time.is_some_and(|time| now.saturating_duration_since(time) <= limit)
        };
        let is_close = is_within(state.latest, TOGETHER);
        let is_same_page = is_within(state.counted, SAME_PAGE);
        state.together = if is_close {
            state.together.saturating_add(1)
        } else {
            1
        };
        state.latest = Some(now);
        if state.together == PAGE && !is_same_page {
            state.pages += 1;
            state.counted = Some(now);
        }
    }

    pub fn get(&self) -> u64 {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).pages
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pages(starts_ms: &[u64]) -> u64 {
        let count = PageCount::default();
        let begin = Instant::now();
        for ms in starts_ms {
            count.connection_at(begin + Duration::from_millis(*ms));
        }
        count.get()
    }

    #[test]
    fn connections_that_start_together_are_one_page() {
        assert_eq!(pages(&[0, 10, 20, 1500, 4000, 4100, 4200]), 1);
        assert_eq!(pages(&[0, 10, 20, 20_000, 20_010, 20_020]), 2);
    }

    #[test]
    fn a_later_wave_of_a_slow_page_is_no_page() {
        assert_eq!(pages(&[0, 10, 20, 9000, 9010, 9020]), 1);
    }

    #[test]
    fn single_connections_are_no_page() {
        assert_eq!(pages(&[0, 100, 20_000, 20_100, 40_000]), 0);
    }
}
