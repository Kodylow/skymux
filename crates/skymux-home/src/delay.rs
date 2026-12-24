//! How much longer packets take now than on a quiet line, from pings to a few servers.

use std::collections::VecDeque;

/// Every server's quickest answer is remembered for one to two of these periods.
const BASE_PERIOD: f64 = 120.0;
/// Answers older than this say nothing about now.
const FRESH: f64 = 0.6;
const MAX_WAITING: usize = 64;
/// A one-way time this far below the lowest means that a clock was set.
const CLOCK_JUMP: f64 = 0.02;

/// Seconds since the program started.
pub type Time = f64;

/// The smallest value seen lately. Clocks drift and routes change, so old values are forgotten.
#[derive(Debug, Default)]
struct Lowest {
    base: Option<f64>,
    next: Option<f64>,
    since: Time,
}

impl Lowest {
    fn add(&mut self, now: Time, value: f64) {
        if now - self.since > BASE_PERIOD {
            self.base = self.next.or(self.base);
            self.next = None;
            self.since = now;
        }
        for lowest in [&mut self.base, &mut self.next] {
            *lowest = Some(lowest.map_or(value, |b| b.min(value)));
        }
    }
}

/// When a server got a ping and when it answered, by its own clock, against when we sent the ping
/// and got the answer, by ours. The clocks disagree, but by the same amount every time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Stamps {
    pub up: f64,
    pub down: f64,
}

/// Seconds that queues add at the moment.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Added {
    pub total: f64,
    /// The parts of downloads and uploads, if a server tells its time.
    pub split: Option<(f64, f64)>,
}

#[derive(Default)]
struct Server {
    waiting: VecDeque<(u16, Time)>,
    last: Option<(Time, f64)>,
    round_trip: Lowest,
    up: Lowest,
    down: Lowest,
    split: Option<(f64, f64)>,
}

impl Server {
    fn answer(&mut self, now: Time, rtt: f64, stamps: Option<Stamps>) {
        self.round_trip.add(now, rtt);
        self.last = Some((now, rtt));
        self.split = None;
        let Some(stamps) = stamps else { return };
        let jumped = |lowest: &Lowest, value| lowest.base.is_some_and(|b| b - value > CLOCK_JUMP);
        if jumped(&self.up, stamps.up) || jumped(&self.down, stamps.down) {
            // One of the clocks was set. Start over.
            (self.up, self.down) = (Lowest::default(), Lowest::default());
        }
        self.up.add(now, stamps.up);
        self.down.add(now, stamps.down);
        self.split = Some((
            stamps.down - self.down.base.unwrap_or(stamps.down),
            stamps.up - self.up.base.unwrap_or(stamps.up),
        ));
    }

    /// Seconds above the quickest answer. A ping still on its way has already taken that long.
    fn added(&self, now: Time) -> Option<Added> {
        let base = self.round_trip.base?;
        let answered = self.last.filter(|(at, _)| now - at < FRESH);
        let waiting = self
            .waiting
            .front()
            .map_or(0.0, |(_, sent)| now - sent - base);
        match answered {
            Some((_, rtt)) => {
                let total = (rtt - base).max(waiting);
                // Whichever part was growing is what the waiting ping waits in.
                let grown = total - (rtt - base);
                let split = self.split.map(|(down, up)| {
                    if down > up {
                        (down + grown, up)
                    } else {
                        (down, up + grown)
                    }
                });
                Some(Added { total, split })
            }
            None => (waiting > 0.0).then_some(Added {
                total: waiting,
                split: None,
            }),
        }
    }
}

/// Added delay across several servers.
pub struct Delay {
    servers: Vec<Server>,
}

impl Delay {
    pub fn new(servers: usize) -> Self {
        Self {
            servers: (0..servers).map(|_| Server::default()).collect(),
        }
    }

    pub fn sent(&mut self, server: usize, seq: u16, now: Time) {
        if let Some(s) = self.servers.get_mut(server) {
            s.waiting.push_back((seq, now));
            if s.waiting.len() > MAX_WAITING {
                s.waiting.pop_front();
            }
        }
    }

    pub fn answered(&mut self, server: usize, seq: u16, now: Time, stamps: Option<Stamps>) {
        let Some(s) = self.servers.get_mut(server) else {
            return;
        };
        let Some(at) = s.waiting.iter().position(|(n, _)| *n == seq) else {
            return;
        };
        let (_, sent) = s.waiting[at];
        // Packets stay in order here, so the pings sent before this one are lost.
        s.waiting.drain(..=at);
        s.answer(now, now - sent, stamps);
    }

    /// The line's own queue delays every server, so the least affected one is the honest answer: a
    /// server that is slow by itself doesn't count.
    pub fn added(&self, now: Time) -> Option<Added> {
        let answers = || {
            self.servers
                .iter()
                .filter(|s| s.last.is_some_and(|(at, _)| now - at < 10.0))
                .filter_map(|s| s.added(now))
        };
        let total = answers().map(|a| a.total).min_by(f64::total_cmp)?;
        let split = answers()
            .filter(|a| a.split.is_some())
            .min_by(|a, b| a.total.total_cmp(&b.total))
            .and_then(|a| a.split);
        Some(Added { total, split })
    }

    /// The quickest answer any server gave, in seconds.
    pub fn base(&self) -> Option<f64> {
        self.servers
            .iter()
            .filter_map(|s| s.round_trip.base)
            .min_by(f64::total_cmp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ping(d: &mut Delay, server: usize, seq: u16, at: Time, rtt: f64) {
        d.sent(server, seq, at);
        d.answered(server, seq, at + rtt, None);
    }

    #[test]
    fn one_slow_server_is_not_a_queue() {
        let mut d = Delay::new(2);
        ping(&mut d, 0, 1, 0.0, 0.010);
        ping(&mut d, 1, 2, 0.0, 0.020);
        ping(&mut d, 0, 3, 1.0, 0.210);
        ping(&mut d, 1, 4, 1.0, 0.021);
        assert!(d.added(1.3).unwrap().total < 0.002);
        ping(&mut d, 1, 5, 1.3, 0.140);
        assert!((d.added(1.5).unwrap().total - 0.120).abs() < 0.001);
    }

    #[test]
    fn a_ping_still_waiting_counts_before_it_arrives() {
        let mut d = Delay::new(1);
        ping(&mut d, 0, 1, 0.0, 0.010);
        d.sent(0, 2, 1.0);
        assert!((d.added(1.5).unwrap().total - 0.490).abs() < 0.001);
    }

    #[test]
    fn a_lost_ping_stops_counting_once_a_later_one_returns() {
        let mut d = Delay::new(1);
        ping(&mut d, 0, 1, 0.0, 0.010);
        d.sent(0, 2, 1.0);
        ping(&mut d, 0, 3, 1.2, 0.010);
        assert!(d.added(1.25).unwrap().total < 0.001);
    }

    #[test]
    fn a_longer_route_becomes_the_new_normal() {
        let mut d = Delay::new(1);
        let mut at = 0.0;
        for seq in 0..400u16 {
            ping(&mut d, 0, seq, at, if at < 60.0 { 0.010 } else { 0.050 });
            at += 1.0;
        }
        assert!(d.added(at - 0.9).unwrap().total < 0.001);
    }

    #[test]
    fn tells_a_download_queue_from_an_upload_queue_with_clocks_apart() {
        let mut d = Delay::new(1);
        let mut ping = |seq, at: Time, up: f64, down: f64| {
            let clock = 400.0;
            d.sent(0, seq, at);
            let stamps = Stamps {
                up: up + clock,
                down: down - clock,
            };
            d.answered(0, seq, at + up + down, Some(stamps));
            d.added(at + up + down).unwrap().split.unwrap()
        };
        ping(1, 0.0, 0.010, 0.010);
        let (down, up) = ping(2, 1.0, 0.110, 0.012);
        assert!((up - 0.100).abs() < 0.001 && (down - 0.002).abs() < 0.001);
        let (down, up) = ping(3, 2.0, 0.010, 0.060);
        assert!(up < 0.001 && (down - 0.050).abs() < 0.001);
    }

    #[test]
    fn starts_over_when_a_clock_is_set() {
        let mut d = Delay::new(1);
        let mut at = 0.0;
        let mut split = None;
        for (seq, clock) in [0.0, 0.0, 5.0, 5.0].into_iter().enumerate() {
            d.sent(0, seq as u16, at);
            let stamps = Stamps {
                up: 0.010 + clock,
                down: 0.010 - clock,
            };
            d.answered(0, seq as u16, at + 0.020, Some(stamps));
            split = d.added(at + 0.021).unwrap().split;
            at += 1.0;
        }
        let (down, up) = split.unwrap();
        assert!(down.abs() < 0.001 && up.abs() < 0.001);
    }
}
