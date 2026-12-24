//! How well the connection serves its owner, going by what they do with it anyway.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

/// An answer that took longer, or never came, counts as this long.
const LONGEST_WAIT: Duration = Duration::from_secs(10);
/// Shorter waits than this say nothing about the network.
const SHORTEST_WAIT: Duration = Duration::from_millis(1);
/// How much a stream must have received before it says how fast the connection is.
const LARGE: u64 = 64 * 1024;
/// A longer gap between two pieces means that nobody was asking for more.
const LONGEST_GAP: Duration = Duration::from_secs(2);
/// Bytes that large transfers must have received for their speed to mean something.
const ENOUGH_BYTES: u64 = 512 * 1024;
/// How far apart the answer and the transfer of the page in [`Tally::page_time`] are.
const PAGE_ANSWERS: f64 = 3.0;
const PAGE_BYTES: f64 = 1_500_000.0;

/// What happened since the count began.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tally {
    /// Leaves out streams that asked before.
    since: Instant,
    answers: u32,
    /// Sum of the logarithms of the seconds that each answer took.
    log_waits: f64,
    bytes: u64,
    busy: Duration,
    last_piece: Option<Instant>,
}

impl Tally {
    pub(crate) fn new(since: Instant) -> Self {
        Self {
            since,
            answers: 0,
            log_waits: 0.0,
            bytes: 0,
            busy: Duration::ZERO,
            last_piece: None,
        }
    }

    /// Requests that got an answer or gave up.
    pub fn answers(&self) -> u32 {
        self.answers
    }

    fn answered(&mut self, asked: Instant, now: Instant) {
        if asked >= self.since {
            let wait = now.saturating_duration_since(asked);
            let wait = wait.clamp(SHORTEST_WAIT, LONGEST_WAIT);
            self.answers += 1;
            self.log_waits += wait.as_secs_f64().ln();
        }
    }

    fn received(&mut self, bytes: usize, now: Instant) {
        if now < self.since {
            return;
        }
        let gap = self.last_piece.replace(now).map(|last| now - last);
        if let Some(gap) = gap.filter(|gap| *gap <= LONGEST_GAP) {
            self.bytes += bytes as u64;
            self.busy += gap;
        }
    }

    /// The usual wait for an answer.
    fn wait(&self) -> Option<Duration> {
        let mean = self.log_waits / f64::from(self.answers);
        (self.answers > 0).then(|| Duration::from_secs_f64(mean.exp()))
    }

    /// Bytes a second of large transfers, if there were enough of them to tell.
    pub fn speed(&self) -> Option<f64> {
        let known = self.bytes >= ENOUGH_BYTES && !self.busy.is_zero();
        known.then(|| self.bytes as f64 / self.busy.as_secs_f64())
    }

    /// Estimates how long an ordinary page takes: a few answers in turn and 1.5 MB. Leaves out the
    /// bytes if `with_speed` is unset or their speed is unknown.
    pub fn page_time(&self, with_speed: bool) -> Option<Duration> {
        let waits = self.wait()?.mul_f64(PAGE_ANSWERS);
        let speed = self.speed().filter(|_| with_speed);
        let transfer = speed.map_or(0.0, |speed| PAGE_BYTES / speed);
        Some(waits + Duration::from_secs_f64(transfer))
    }
}

/// The count in progress. Nothing is counted until someone asks for it.
#[derive(Default)]
pub(crate) struct Counter {
    current: Mutex<Option<Tally>>,
    pub(crate) answered: Notify,
}

impl Counter {
    fn lock(&self) -> MutexGuard<'_, Option<Tally>> {
        self.current.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn start(&self, since: Instant) {
        *self.lock() = Some(Tally::new(since));
    }

    pub(crate) fn stop(&self) {
        *self.lock() = None;
    }

    /// The count so far. Requests that wait since the instants in `asked` count once they took too
    /// long, or settings that let nothing through would look as if nobody had asked.
    pub(crate) fn read(&self, asked: &[Instant]) -> Option<Tally> {
        let mut tally = (*self.lock())?;
        let now = Instant::now();
        for asked in asked {
            if now - *asked >= LONGEST_WAIT {
                tally.answered(*asked, now);
            }
        }
        Some(tally)
    }
}

/// What one stream adds to the count.
#[derive(Debug)]
pub(crate) enum Asking {
    /// Nothing was asked yet.
    No,
    Since(Instant),
    /// Bytes received since.
    Answered(u64),
}

impl Asking {
    pub(crate) fn asks(&mut self) {
        if matches!(self, Self::No) {
            *self = Self::Since(Instant::now());
        }
    }

    pub(crate) fn since(&self) -> Option<Instant> {
        match self {
            Self::Since(asked) => Some(*asked),
            _ => None,
        }
    }

    pub(crate) fn receives(&mut self, bytes: usize, counter: &Counter) {
        let now = Instant::now();
        let mut current = counter.lock();
        match self {
            // The other side spoke first, as mail servers do.
            Self::No => *self = Self::Answered(bytes as u64),
            Self::Since(asked) => {
                if let Some(tally) = &mut *current {
                    tally.answered(*asked, now);
                    counter.answered.notify_one();
                }
                *self = Self::Answered(bytes as u64);
            }
            Self::Answered(received) => {
                *received += bytes as u64;
                if let Some(tally) = current.as_mut().filter(|_| *received > LARGE) {
                    tally.received(bytes, now);
                }
            }
        }
    }

    /// The stream broke before it was answered.
    pub(crate) fn fails(&mut self, counter: &Counter) {
        if let Self::Since(asked) = *self {
            if let Some(tally) = &mut *counter.lock() {
                tally.answered(asked, asked + LONGEST_WAIT);
                counter.answered.notify_one();
            }
            *self = Self::Answered(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn a_page_takes_its_answers_and_its_bytes() {
        let start = Instant::now();
        let mut tally = Tally::new(start);
        tally.answered(start, start + MS * 100);
        tally.answered(start, start + MS * 400);
        // The first piece starts the clock, and the pause at the end stops it.
        for i in 0..=100 {
            tally.received(10_000, start + MS * 10 * i);
        }
        tally.received(10_000, start + MS * 9000);
        assert_eq!(tally.speed(), Some(1e6));
        let near = |time: Option<Duration>, ms: u64| {
            time.unwrap().abs_diff(Duration::from_millis(ms)) < MS
        };
        assert!(near(tally.page_time(false), 600));
        assert!(near(tally.page_time(true), 2100));
    }

    #[test]
    fn requests_that_wait_forever_count_and_older_ones_do_not() {
        let counter = Counter::default();
        assert!(counter.read(&[]).is_none());
        let Some(start) = Instant::now().checked_sub(LONGEST_WAIT * 2) else {
            return;
        };
        counter.start(start);
        let mut early = Asking::Since(start - MS);
        early.receives(1, &counter);
        let mut broken = Asking::Since(start);
        broken.fails(&counter);
        let waiting = [start, Instant::now()];
        let tally = counter.read(&waiting).unwrap();
        assert_eq!(tally.answers(), 2);
        assert_eq!(tally.page_time(true), Some(LONGEST_WAIT * 3));
    }
}
