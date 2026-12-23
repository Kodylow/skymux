//! What the acknowledgements say about each carrier, and about the link behind them all.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::Instant;

use crate::frame::{Frame, MAX_CHUNK_LEN};

/// Smallest piece, and the size on a slow link. A late piece holds up everything after it.
pub(super) const MIN_PIECE: usize = 4 * 1024;
/// Pieces a carrier's round trip is cut into.
const PIECES_PER_ROUND: u32 = 8;
/// Pieces that take less time than this only cost work.
const PIECE_TIME: Duration = Duration::from_millis(5);
/// How long a lowest round trip counts.
const RTT_EPOCH: Duration = Duration::from_secs(10);
/// Rounds over which the fastest one tells the speed of the link.
const RATE_ROUNDS: usize = 8;
/// How much of what the link holds large transfers may have on the way. More than 1 finds out when
/// it gets faster, and keeps it busy while some carriers wait for a lost packet. It moves between
/// these two: down while every piece of a round waited in a queue, up again when one did not.
const MIN_GAIN: f64 = 1.0;
const MAX_GAIN: f64 = 1.75;
/// The same until the speed of the link is known.
const STARTUP_GAIN: f64 = 3.0;
/// The same for the first round of each epoch. It empties the queue, so that the lowest round trip
/// is that of the link and not of the link plus our own queue.
const DRAIN_GAIN: f64 = 0.75;
pub(super) const MIN_BULK: usize = 128 * 1024;
/// Guess at the round trip before anything was acknowledged.
const FIRST_RTT: Duration = Duration::from_millis(600);

/// What the link behind all carriers together can take.
pub(super) struct Link {
    /// Lowest round trip lately, in the current and the previous epoch.
    pub(super) min_rtt: [Option<Duration>; 2],
    pub(super) epoch_start: Instant,
    /// When the newest piece that was acknowledged went out.
    pub(super) newest_acked: Option<Instant>,
    pub(super) round_start: Instant,
    pub(super) round_bytes: usize,
    /// Lowest round trip in this round. Above the lowest of all, everything waited in a queue.
    pub(super) round_rtt: Option<Duration>,
    /// Between `MIN_GAIN` and `MAX_GAIN`.
    pub(super) gain: f64,
    /// This is the first round of an epoch.
    pub(super) draining: bool,
    /// Large transfers filled their share at some point of this round, so its rate says how fast
    /// the link is rather than how much there was to send.
    pub(super) round_full: bool,
    /// Bytes per second of the last full rounds.
    pub(super) rates: VecDeque<f64>,
    /// Full rounds since the link last looked much faster than before.
    pub(super) steady_rounds: u32,
}

impl Link {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            min_rtt: [None; 2],
            epoch_start: now,
            newest_acked: None,
            round_start: now,
            round_bytes: 0,
            round_rtt: None,
            gain: MAX_GAIN,
            draining: false,
            round_full: false,
            rates: VecDeque::new(),
            steady_rounds: 0,
        }
    }

    pub(super) fn min_rtt(&self) -> Duration {
        self.min_rtt
            .iter()
            .flatten()
            .min()
            .copied()
            .unwrap_or(FIRST_RTT)
    }

    pub(super) fn acknowledged(&mut self, sent: Instant, bytes: usize, now: Instant) {
        if now - self.epoch_start >= RTT_EPOCH {
            self.min_rtt = [None, self.min_rtt[0]];
            self.epoch_start = now;
            self.draining = true;
        }
        let rtt = now - sent;
        self.round_rtt = Some(self.round_rtt.map_or(rtt, |min| min.min(rtt)));
        self.min_rtt[0] = Some(self.min_rtt[0].map_or(rtt, |min| min.min(rtt)));
        self.newest_acked = self.newest_acked.max(Some(sent));
        self.round_bytes += bytes;
        let elapsed = now - self.round_start;
        if elapsed < self.min_rtt() {
            return;
        }
        let rate = self.round_bytes as f64 / elapsed.as_secs_f64();
        let before = self.rate();
        let shortest = self.min_rtt();
        let queued = self
            .round_rtt
            .take()
            .is_some_and(|rtt| rtt > shortest + (shortest / 8).max(PIECE_TIME));
        if queued {
            self.gain = (self.gain * 0.85).max(MIN_GAIN);
        } else if self.round_full {
            self.gain = (self.gain + 0.1).min(MAX_GAIN);
        }
        self.draining = false;
        // A transfer that starts after a pause would otherwise look slow.
        if self.round_full || rate > before {
            self.rates.push_back(rate);
            self.steady_rounds = if self.rate() > before * 1.25 {
                0
            } else {
                self.steady_rounds.saturating_add(1)
            };
            if self.rates.len() > RATE_ROUNDS {
                self.rates.pop_front();
            }
        }
        self.round_start = now;
        self.round_bytes = 0;
        self.round_full = false;
    }

    /// The fastest of the last full rounds. Two at a time, because data that waited for a lost
    /// packet is counted in the next round.
    pub(super) fn rate(&self) -> f64 {
        match self.rates.len() {
            0 => 0.0,
            1 => self.rates[0],
            _ => {
                let pairs = self.rates.iter().zip(self.rates.iter().skip(1));
                pairs.map(|(a, b)| (a + b) / 2.0).fold(0.0, f64::max)
            }
        }
    }

    /// Bytes of large transfers worth having on the way. More would only wait in a queue on the
    /// way, and pages behind them.
    pub(super) fn bulk_limit(&self) -> usize {
        let fits = self.rate() * (self.min_rtt() + PIECE_TIME).as_secs_f64();
        let gain = if self.steady_rounds < 3 {
            STARTUP_GAIN
        } else if self.draining {
            DRAIN_GAIN
        } else {
            self.gain
        };
        ((fits * gain) as usize).max(MIN_BULK)
    }
}

pub(super) struct Lane {
    pub(super) wake: Arc<Notify>,
    /// Its writer waits for something to send.
    pub(super) idle: bool,
    /// Frames that must use this carrier.
    pub(super) direct: VecDeque<Frame>,
    /// Counted frames the other end has not acknowledged, oldest first.
    pub(super) sent: VecDeque<(u64, Instant)>,
    /// How many of `sent`, from the front, were considered for a copy elsewhere.
    pub(super) copied: usize,
    pub(super) acked: u64,
    pub(super) in_flight: usize,
    pub(super) rtt: Option<(Duration, Duration)>,
    pub(super) round_start: Instant,
    pub(super) round_bytes: usize,
    pub(super) piece: usize,
    /// The owner heard nothing from it for too long.
    pub(super) stalled: bool,
    /// Counted frames that arrived here, and the bytes the other end was not told about yet.
    pub(super) received: u64,
    pub(super) unreported_bytes: usize,
    /// When to report them. Reports use the carrier they are about: if that has died, the other
    /// end must find out anyway.
    pub(super) report_at: Option<Instant>,
}

impl Lane {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            wake: Arc::default(),
            idle: false,
            direct: VecDeque::new(),
            sent: VecDeque::new(),
            copied: 0,
            acked: 0,
            in_flight: 0,
            rtt: None,
            round_start: now,
            round_bytes: 0,
            piece: MIN_PIECE,
            stalled: false,
            received: 0,
            unreported_bytes: 0,
            report_at: None,
        }
    }

    pub(super) fn sample_rtt(&mut self, sample: Duration) {
        self.rtt = Some(match self.rtt {
            None => (sample, sample / 2),
            Some((rtt, var)) => ((rtt * 7 + sample) / 8, (var * 3 + rtt.abs_diff(sample)) / 4),
        });
    }

    /// Notes that `bytes` arrived, and sizes pieces by how much gets through.
    pub(super) fn delivered(&mut self, bytes: usize, now: Instant) {
        self.in_flight = self.in_flight.saturating_sub(bytes);
        self.round_bytes += bytes;
        let elapsed = now - self.round_start;
        let rtt = self.rtt.map_or(FIRST_RTT, |(rtt, _)| rtt);
        if elapsed >= rtt {
            let rate = self.round_bytes as f64 / elapsed.as_secs_f64();
            let time = (rtt / PIECES_PER_ROUND).max(PIECE_TIME);
            let piece = (rate * time.as_secs_f64()) as usize;
            self.piece = piece.clamp(MIN_PIECE, MAX_CHUNK_LEN);
            self.round_start = now;
            self.round_bytes = 0;
        }
    }

    /// How long an acknowledgement may take before a piece counts as late.
    pub(super) fn patience(&self) -> Duration {
        let (rtt, var) = self.rtt.unwrap_or((FIRST_RTT, FIRST_RTT / 2));
        rtt + (4 * var).max(rtt / 4).max(Duration::from_millis(50))
    }

    /// When something sent at `sent` counts as late. Everything takes longer while a queue on the
    /// way grows, so there is no hurry until something sent after it has arrived.
    pub(super) fn late_from(&self, sent: Instant, newest_acked: Option<Instant>) -> Instant {
        let patience = self.patience();
        if self.stalled {
            sent
        } else if newest_acked.is_some_and(|newest| newest > sent + patience / 4) {
            sent + patience
        } else {
            sent + patience * 2
        }
    }

    pub(super) fn late_at(&self) -> Option<Instant> {
        Some(self.sent.front()?.1 + self.patience())
    }

    pub(super) fn is_late(&self, now: Instant) -> bool {
        self.stalled || self.late_at().is_some_and(|at| at <= now)
    }
}
