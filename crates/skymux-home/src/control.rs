//! Finds how fast the line really is, and keeps the home just below that.
//!
//! A modem's queue fills only while something sends faster than the line carries. At that moment
//! the bytes coming through *are* the line's speed, so no speed test and no typed-in numbers are
//! needed. The limit then stays slightly under it, which leaves the queue in this router, where
//! every device gets its turn. Now and then the limit creeps up to see whether the line has become
//! faster.

use crate::delay::{Added, Time};
use std::collections::VecDeque;

// The values below were found by trying thousands of combinations against the modelled lines in
// `tests.rs`, and then checked on a real Linux router with a simulated internet line.

/// Share of the line's speed to use, once known.
const CRUISE: f64 = 0.94;
/// Seconds in which a queue that has built up in the modem should empty, and the shares of the
/// limit to use meanwhile.
const DRAIN_TIME: f64 = 0.4;
const LEAST_DRAIN: f64 = 0.33;
const MOST_DRAIN: f64 = 0.4;
/// Added delay, in seconds, that counts as a queue on a line that is steady when quiet.
const QUEUE: f64 = 0.015;
const MOST_QUEUE: f64 = 0.060;
/// Share of that delay below which there is room for more speed.
const CALM: f64 = 0.6;
/// Share of the earlier queue below which a lowered limit is doing its job.
const WORKING: f64 = 0.65;
/// Seconds, beyond a round trip, before judging a lowered limit.
const LOOK_AGAIN: f64 = 0.35;
/// Growth per second back to a speed that worked before.
const RECOVERY: f64 = 0.5;
/// Growth per second beyond it: at first, how often it doubles in a second, and at most.
const FIRST_STEP: f64 = 0.06;
const STEP_DOUBLES: f64 = 0.6;
const LARGEST_STEP: f64 = 1.5;
/// Lowest share of the limit to go down to in one go: for a queue just long enough to notice, and for
/// one that is longer by `SURE_QUEUE` seconds.
const SMALL_CUT: f64 = 0.92;
const LARGEST_CUT: f64 = 0.35;
const SURE_QUEUE: f64 = 0.07;
/// Slowest limit, in bytes per second. Pages and calls need something to work with.
const FLOOR: f64 = 16_000.0;
/// Traffic below this, in bytes per second, can't be what fills a queue.
const BUSY: f64 = 12_000.0;
/// Share of the limit that must be in use before it grows.
const USING: f64 = 0.8;
/// Seconds between tries for more speed: at first, how much longer each time the same speed turns
/// out to be the most, and at most.
const FIRST_WAIT: f64 = 1.0;
const WAIT_GROWS: f64 = 2.8;
const LONGEST_WAIT: f64 = 60.0;
const HISTORY: f64 = 3.0;
/// A pause in measuring counts as at most this many seconds of growth.
const LONGEST_TICK: f64 = 0.3;
/// Seconds without any answer after which the limits may grow again. Something else is wrong then,
/// and they must not stay in the way for good.
const IN_THE_DARK: f64 = 5.0;

/// What the network card has counted, with the framing that the line adds.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Traffic {
    pub down: Count,
    pub up: Count,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Count {
    pub bytes: u64,
    pub packets: u64,
}

/// Limits in bytes per second. `None` means none is needed so far.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Limits {
    pub down: Option<f64>,
    pub up: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    Down,
    Up,
}

/// One direction of the line.
#[derive(Debug, Clone, Default)]
struct Direction {
    limit: Option<f64>,
    /// The speed at which the modem's queue last filled.
    ceiling: f64,
    /// Share of the limit to use while the modem's queue empties.
    draining: Option<f64>,
    wait: f64,
    try_at: Time,
    peak: f64,
    late_ticks: u32,
    /// The queue when this direction was last lowered or looked at, and when to look again.
    checked: Option<(f64, Time)>,
}

/// Traffic of one direction over the last moments, in bytes per second.
#[derive(Debug, Clone, Copy, Default)]
struct Flow {
    rate: f64,
    packet: f64,
}

impl Direction {
    fn busy(&self, flow: Flow) -> bool {
        let used = flow.rate / self.limit.unwrap_or(self.peak);
        // Acknowledgements for the other direction are small. They fill a queue only near the limit.
        flow.rate > BUSY && used > if flow.packet > 250.0 { 0.3 } else { 0.8 }
    }

    /// How likely this direction is the one whose queue fills. Data comes in large packets, and
    /// the acknowledgements for the other direction in small ones.
    fn suspicion(&self, flow: Flow) -> f64 {
        let used = self.limit.map_or(1.0, |limit| flow.rate / limit);
        used * (flow.packet / 1000.0).min(1.0)
    }

    fn cut(&mut self, now: Time, speed: f64, queue: f64, base: f64) {
        // What comes through is the line's speed only if a queue really stands there. A short one may
        // be a hiccup of the radio, so the shorter it is, the more the earlier limit counts.
        let sure = ((queue - QUEUE) / SURE_QUEUE).clamp(0.0, 1.0);
        let least = self.limit.map_or(0.0, |limit| {
            limit * (SMALL_CUT + (LARGEST_CUT - SMALL_CUT) * sure)
        });
        let speed = speed.max(least);
        let tried_more = self
            .limit
            .is_some_and(|limit| limit > self.ceiling * CRUISE);
        self.wait = if !tried_more && sure < 1.0 {
            self.wait.max(FIRST_WAIT)
        } else if (speed / self.ceiling - 1.0).abs() < 0.15 {
            (self.wait * WAIT_GROWS).min(LONGEST_WAIT)
        } else {
            FIRST_WAIT
        };
        // A hiccup lowers the limit for a moment, but not what is known about the line.
        self.ceiling = speed.max(self.ceiling * (1.0 - sure) + speed * sure);
        self.limit = Some((speed * CRUISE).max(FLOOR));
        let share = 1.0 - queue / (DRAIN_TIME + base);
        let most = 1.0 + (MOST_DRAIN - 1.0) * sure;
        self.draining = Some(share.min(most).max(LEAST_DRAIN));
        self.try_at = now + self.wait;
    }

    fn grow(&mut self, now: Time, flow: Flow, dt: f64) {
        let Some(limit) = &mut self.limit else {
            return;
        };
        if self.draining.is_some() || flow.rate < USING * *limit {
            return;
        }
        let target = self.ceiling * CRUISE;
        if *limit < target {
            *limit = (*limit * (1.0 + RECOVERY * dt)).min(target);
        } else if now >= self.try_at {
            // Slowly past the old limit, then ever faster: the line must have changed.
            let step = (FIRST_STEP * (STEP_DOUBLES * (now - self.try_at)).exp2()).min(LARGEST_STEP);
            *limit *= 1.0 + step * dt;
        }
    }

    fn applied(&self) -> Option<f64> {
        let limit = self.limit?;
        Some((limit * self.draining.unwrap_or(1.0)).max(FLOOR))
    }
}

/// A limit just lowered. If the delay doesn't fall, this direction was not the cause.
#[derive(Debug)]
struct Trial {
    way: Way,
    before: Direction,
    /// The added delay when it was lowered or last looked at.
    queue: f64,
    judge_at: Time,
}

/// One look at the line.
#[derive(Debug, Clone, Copy)]
struct Moment {
    at: Time,
    traffic: Traffic,
    /// Seconds of queue: each direction's own if known, or else the whole for both.
    queue: (f64, f64),
}

/// Decides the limits from delay and traffic, ten times a second.
#[derive(Debug, Default)]
pub struct Control {
    down: Direction,
    up: Direction,
    history: VecDeque<Moment>,
    late_ticks: u32,
    jitter: f64,
    seen_at: Time,
    trial: Option<Trial>,
}

impl Control {
    /// Takes the counters and the added delay, and returns the limits to apply. `base` is the round
    /// trip of the quiet line in seconds.
    pub fn tick(&mut self, now: Time, traffic: Traffic, added: Option<Added>, base: f64) -> Limits {
        let dt = self
            .history
            .back()
            .map_or(0.0, |m| (now - m.at).clamp(0.0, LONGEST_TICK));
        let total = added.map_or(0.0, |a| a.total);
        let split = added.and_then(|a| a.split);
        let queue = split.unwrap_or((total, total));
        self.history.push_back(Moment {
            at: now,
            traffic,
            queue,
        });
        while self.history.front().is_some_and(|m| now - m.at > HISTORY) {
            self.history.pop_front();
        }
        let (down, up) = (self.flow(Way::Down, now, 0.5), self.flow(Way::Up, now, 0.5));
        for (dir, flow) in [(&mut self.down, down), (&mut self.up, up)] {
            dir.peak = (dir.peak * (1.0 - 0.1 * dt)).max(flow.rate);
        }
        let threshold = (QUEUE.max(4.0 * self.jitter)).min(MOST_QUEUE);
        let busy = (self.down.busy(down), self.up.busy(up));
        if !busy.0 && !busy.1 && added.is_some() {
            self.jitter += (total.min(MOST_QUEUE) - self.jitter) * 0.05;
        }
        if let Some(queues) = split {
            self.trial = None;
            self.settle(Way::Down, now, queues.0, busy.0, threshold, base);
            self.settle(Way::Up, now, queues.1, busy.1, threshold, base);
        } else {
            self.late_ticks = if total > threshold {
                self.late_ticks + 1
            } else {
                0
            };
            if total < threshold / 2.0 {
                self.down.draining = None;
                self.up.draining = None;
                self.trial = None;
            }
            for dir in [&mut self.down, &mut self.up] {
                dir.late_ticks = self.late_ticks;
            }
            let late = self.late_ticks >= 2;
            if late && self.trial.as_ref().is_none_or(|t| now >= t.judge_at) {
                self.find_cause(
                    now,
                    total,
                    base,
                    [(Way::Down, busy.0, down), (Way::Up, busy.1, up)],
                );
            }
        }
        if added.is_some() {
            self.seen_at = now;
        } else if now - self.seen_at < IN_THE_DARK {
            return self.limits();
        }
        if queue.0 < threshold * CALM {
            self.down.grow(now, down, dt);
        }
        if queue.1 < threshold * CALM {
            self.up.grow(now, up, dt);
        }
        self.limits()
    }

    fn limits(&self) -> Limits {
        Limits {
            down: self.down.applied(),
            up: self.up.applied(),
        }
    }

    /// Looks after one direction whose own queue is known.
    fn settle(&mut self, way: Way, now: Time, queue: f64, busy: bool, threshold: f64, base: f64) {
        let dir = self.direction_mut(way);
        dir.late_ticks = if queue > threshold {
            dir.late_ticks + 1
        } else {
            0
        };
        if queue < threshold / 2.0 {
            dir.draining = None;
            dir.checked = None;
        }
        if dir.late_ticks < 2 || !busy || dir.checked.is_some_and(|(_, until)| now < until) {
            return;
        }
        let until = now + LOOK_AGAIN + base;
        if let Some((before, _)) = dir.checked {
            if queue < WORKING * before {
                // It is working, but the queue was long.
                dir.checked = Some((queue, until));
                return;
            }
        }
        dir.checked = Some((queue, until));
        let speed = self.line_speed(way, now);
        self.direction_mut(way).cut(now, speed, queue, base);
    }

    /// Lowers the direction that most likely fills the queue, or corrects the last guess.
    fn find_cause(&mut self, now: Time, queue: f64, base: f64, ways: [(Way, bool, Flow); 2]) {
        let judge_at = now + 0.4 + 1.5 * base;
        let last = self.trial.take();
        if let Some(trial) = &last {
            if queue < 0.8 * trial.queue {
                // It is working, but the queue was long.
                self.trial = Some(Trial {
                    queue,
                    judge_at,
                    ..last.expect("just matched")
                });
                return;
            }
        }
        let tried = last.as_ref().map(|t| t.way);
        let suspect = ways
            .into_iter()
            .filter(|(_, busy, _)| *busy)
            .max_by(|a, b| {
                let score = |(way, _, flow): &(Way, bool, Flow)| {
                    // Lowering this one has just not helped, so look at the other first.
                    let doubt = if Some(*way) == tried { 0.0 } else { 1.0 };
                    doubt + self.direction(*way).suspicion(*flow)
                };
                score(a).total_cmp(&score(b))
            });
        let Some((way, ..)) = suspect else { return };
        let speed = self.line_speed(way, now);
        if let Some(wrong) = last.filter(|t| t.way != way) {
            *self.direction_mut(wrong.way) = wrong.before;
        }
        let before = self.direction(way).clone();
        self.direction_mut(way).cut(now, speed, queue, base);
        self.trial = Some(Trial {
            way,
            before,
            queue,
            judge_at,
        });
    }

    fn direction(&self, way: Way) -> &Direction {
        match way {
            Way::Down => &self.down,
            Way::Up => &self.up,
        }
    }

    fn direction_mut(&mut self, way: Way) -> &mut Direction {
        match way {
            Way::Down => &mut self.down,
            Way::Up => &mut self.up,
        }
    }

    /// The most that came through in any short part of the last moments, while the queue filled.
    fn line_speed(&self, way: Way, now: Time) -> f64 {
        (0..4)
            .map(|back| {
                let end = now - f64::from(back) * 0.1;
                let speed = self.flow(way, end, 0.3).rate;
                match way {
                    Way::Down => speed,
                    // The card counts an upload when it enters the modem. What the queue grew by
                    // in that time has not left it yet.
                    Way::Up => speed / (1.0 + self.queue_growth(end, 0.3).clamp(0.0, 3.0)),
                }
            })
            .fold(0.0, f64::max)
    }

    fn span(&self, end: Time, seconds: f64) -> Option<[&Moment; 2]> {
        let last = self.history.iter().rfind(|m| m.at <= end + 0.01)?;
        let first = self
            .history
            .iter()
            .rfind(|m| end - m.at >= seconds - 0.01)
            .or(self.history.front())?;
        (last.at - first.at > 0.05).then_some([first, last])
    }

    fn flow(&self, way: Way, end: Time, seconds: f64) -> Flow {
        let Some([first, last]) = self.span(end, seconds) else {
            return Flow::default();
        };
        let pick = |t: &Traffic| match way {
            Way::Down => t.down,
            Way::Up => t.up,
        };
        let (a, b) = (pick(&first.traffic), pick(&last.traffic));
        let bytes = b.bytes.saturating_sub(a.bytes) as f64;
        let packets = b.packets.saturating_sub(a.packets).max(1) as f64;
        Flow {
            rate: bytes / (last.at - first.at),
            packet: bytes / packets,
        }
    }

    /// Seconds of upload queue added per second.
    fn queue_growth(&self, end: Time, seconds: f64) -> f64 {
        self.span(end, seconds)
            .map_or(0.0, |[a, b]| (b.queue.1 - a.queue.1) / (b.at - a.at))
    }
}

#[cfg(test)]
mod tests;
