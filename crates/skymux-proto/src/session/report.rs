//! Tells the other end what arrived over one network.
//!
//! Each report speaks of every carrier and says again what the ones before it said. Reports take
//! different carriers, so a lost packet holds up only one of them, and the next one makes up for it.

use std::time::Duration;

use tokio::time::Instant;

use super::lanes::Lanes;
use crate::frame::{Arrived, Frame, Network};

/// Received bytes that are acknowledged without waiting.
const ACK_EVERY: usize = 64 * 1024;

pub(super) struct Reports {
    network: Network,
    /// Zero on the clock that reports tell.
    started: Instant,
    /// Counted bytes that arrived since the last one.
    unreported: usize,
    /// When the next one is due.
    due: Option<Instant>,
    /// The waiting carrier that sends it then.
    reporter: Option<u32>,
}

impl Reports {
    pub(super) fn new(network: Network, started: Instant) -> Self {
        Self {
            network,
            started,
            unreported: 0,
            due: None,
            reporter: None,
        }
    }

    /// Notes that counted bytes arrived, which are to be reported after `delay` at the latest.
    pub(super) fn arrived(&mut self, bytes: usize, delay: Duration, lanes: &Lanes, now: Instant) {
        self.unreported += bytes;
        let due = if self.unreported >= ACK_EVERY {
            now
        } else {
            now + delay
        };
        if self.due.is_none_or(|at| due < at) {
            self.due = Some(due);
            self.choose_reporter(lanes, now);
        }
    }

    /// Picks the carrier that sends the next report. It has to be one that something arrived on,
    /// because any other may have died. If all are busy, the first one that is not takes it.
    fn choose_reporter(&mut self, lanes: &Lanes, now: Instant) {
        let waiting = lanes.iter().filter(|l| l.idle && l.network == self.network);
        let heard = waiting.filter(|l| l.heard_lately(now));
        let best = heard.min_by_key(|l| (l.is_late(now), l.received == l.reported, l.in_flight));
        self.reporter = best.map(|l| l.id);
        if let Some(best) = best {
            best.wake.notify_one();
        }
    }

    /// A carrier is gone.
    pub(super) fn lose_lane(&mut self, lane: u32, lanes: &Lanes, now: Instant) {
        if self.reporter == Some(lane) {
            self.choose_reporter(lanes, now);
        }
    }

    /// When `lane`, which has nothing else to do, has to send a report.
    pub(super) fn deadline(&mut self, lane: u32, lanes: &Lanes, now: Instant) -> Option<Instant> {
        let heard = |id| lanes.get(id).is_some_and(|l| l.heard_lately(now));
        if self.due.is_some() && !self.reporter.is_some_and(heard) {
            if heard(lane) {
                // All were busy when something arrived.
                self.reporter = Some(lane);
            } else {
                // It has been too long since something arrived on the one that was to send it.
                self.choose_reporter(lanes, now);
            }
        }
        self.due.filter(|_| self.reporter == Some(lane))
    }

    /// Says what arrived lately, if that is due and `lane` may tell it.
    pub(super) fn due(&mut self, lane: u32, lanes: &mut Lanes, now: Instant) -> Option<Frame> {
        let due = self.due.is_some_and(|at| at <= now);
        let send = due && lanes.get(lane)?.heard_lately(now);
        send.then(|| self.write(lanes, now))
    }

    /// The same if it is not due yet but `lane` was going to send it. It costs less along with
    /// something else.
    pub(super) fn early(&mut self, lane: u32, lanes: &mut Lanes, now: Instant) -> Option<Frame> {
        let send = self.due.is_some() && self.reporter == Some(lane);
        send.then(|| self.write(lanes, now))
    }

    fn write(&mut self, lanes: &mut Lanes, now: Instant) -> Frame {
        self.unreported = 0;
        self.due = None;
        self.reporter = None;
        let network = self.network;
        let lanes = lanes.iter_mut().filter(|l| l.network == network);
        let arrived = lanes.filter(|l| l.heard_lately(now)).map(|l| {
            l.reported = l.received;
            Arrived {
                lane: l.id,
                count: l.received,
                held: now - l.received_at,
            }
        });
        let clock = (now - self.started).max(Duration::from_micros(1));
        Frame::arrivals(clock, arrived)
    }
}
