//! Runs the controller against a model of a modem with a large queue and people who always want
//! more: senders speed up until something holds them back, as TCP does.

use super::*;
use crate::delay::{Delay, Stamps};

const STEP: f64 = 0.001;

/// A repeatable random number between 0 and 1.
struct Random(u64);

impl Random {
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// One direction, in bytes and seconds.
struct Pipe {
    speed: f64,
    queue: f64,
    longest_queue: f64,
    wanted: bool,
    rate: f64,
    /// What this router lets through is felt by the sender a round trip later.
    felt: VecDeque<f64>,
    passed: f64,
    counted: Count,
    through: f64,
}

impl Pipe {
    fn new(mbps: f64, longest_queue_seconds: f64, wanted: bool) -> Self {
        let speed = mbps * 125_000.0;
        Self {
            speed,
            queue: 0.0,
            longest_queue: speed * longest_queue_seconds,
            wanted,
            rate: 60_000.0,
            felt: VecDeque::new(),
            passed: 0.0,
            counted: Count::default(),
            through: 0.0,
        }
    }

    /// Moves one step. `limit` is this router's. `up` limits before the modem, `down` after it.
    fn step(&mut self, limit: Option<f64>, up: bool, rtt: f64, acks_for: f64) {
        let limit = limit.unwrap_or(f64::INFINITY);
        let offered = if self.wanted {
            self.rate
        } else {
            4_000.0 + acks_for / 40.0
        };
        let sent = if up { offered.min(limit) } else { offered };
        self.queue += (sent - self.speed) * STEP;
        let lost = self.queue > self.longest_queue;
        self.queue = self.queue.clamp(0.0, self.longest_queue);
        let left = if self.queue > 0.0 {
            self.speed
        } else {
            sent.min(self.speed)
        };
        self.through += left.min(limit) * STEP;
        let seen = if up { sent } else { left };
        self.passed += seen * STEP;
        let size = if self.wanted { 1_400.0 } else { 90.0 };
        self.counted = Count {
            bytes: self.passed as u64,
            packets: (self.passed / size) as u64,
        };
        let held = if lost {
            0.7
        } else if offered > limit * 1.02 && up || !up && left > limit * 1.02 {
            // CAKE drops until the sender fits.
            1.0 - 0.7 * STEP / rtt.max(0.02)
        } else {
            1.0
        };
        self.felt.push_back(held);
        while self.felt.len() as f64 * STEP > rtt + self.queue / self.speed {
            let held = self.felt.pop_front().unwrap_or(1.0);
            self.rate *= held;
            if held < 0.9 {
                // One loss episode counts once.
                self.felt.iter_mut().for_each(|h| *h = h.max(0.999));
            }
        }
        // Doubling each round trip at first, then a few percent at a time.
        let growth = if self.rate < 0.7 * self.speed {
            0.7 / rtt.max(0.02)
        } else {
            0.3
        };
        self.rate = (self.rate * (1.0 + growth * STEP)).clamp(20_000.0, 4.0 * self.speed);
    }

    fn delay(&self) -> f64 {
        self.queue / self.speed
    }
}

#[derive(Debug)]
struct Outcome {
    /// Added delay in milliseconds, middle and worst twentieth, after the first five seconds.
    typical_ms: f64,
    late_ms: f64,
    /// Share of the line's speed that was used.
    used_down: f64,
    used_up: f64,
}

/// Runs a line for a minute. `weather` gives the line's speed at each moment, as a share of its best.
fn run(
    rtt: f64,
    down: Pipe,
    up: Pipe,
    weather: impl Fn(f64) -> f64,
    servers_tell_time: bool,
) -> Outcome {
    let (best_down, best_up) = (down.speed, up.speed);
    let (mut down, mut up) = (down, up);
    let mut control = Control::default();
    let mut limits = Limits::default();
    let mut random = Random(0x5eed);
    let (mut delays, mut possible, mut start) = (Vec::new(), 0.0, (0.0, 0.0));
    let mut pings: VecDeque<(Time, u16, Option<Stamps>)> = VecDeque::new();
    let mut measured = Delay::new(1);
    for i in 0..(60.0 / STEP) as u64 {
        let now = i as f64 * STEP;
        let share = weather(now);
        (down.speed, up.speed) = (best_down * share, best_up * share);
        let (d, u) = (down.rate, up.rate);
        down.step(limits.down, false, rtt, if up.wanted { u } else { 0.0 });
        up.step(limits.up, true, rtt, if down.wanted { d } else { 0.0 });
        let delay = down.delay() + up.delay();
        if i % 50 == 0 {
            let seq = (i / 50) as u16;
            measured.sent(0, seq, now);
            let noise = 0.004 * random.next();
            let stamps = Stamps {
                up: rtt / 2.0 + up.delay(),
                down: rtt / 2.0 + down.delay() + noise,
            };
            let at = now + rtt + delay + noise;
            pings.push_back((at, seq, servers_tell_time.then_some(stamps)));
        }
        while pings.front().is_some_and(|p| p.0 <= now) {
            let (_, seq, stamps) = pings.pop_front().expect("just looked");
            measured.answered(0, seq, now, stamps);
        }
        if now >= 5.0 {
            if start.0 == 0.0 {
                start = (down.through, up.through);
            }
            delays.push(delay * 1000.0);
            possible += share * STEP;
        }
        if i % 100 == 0 {
            let traffic = Traffic {
                down: down.counted,
                up: up.counted,
            };
            limits = control.tick(now, traffic, measured.added(now), rtt);
        }
    }
    delays.sort_by(f64::total_cmp);
    let at = |share: f64| delays[(delays.len() as f64 * share) as usize];
    Outcome {
        typical_ms: at(0.5),
        late_ms: at(0.95),
        used_down: (down.through - start.0) / (best_down * possible),
        used_up: (up.through - start.1) / (best_up * possible),
    }
}

/// A 5G line that wanders and twice falls to a third.
fn stormy(now: f64) -> f64 {
    let dip = (20.0..27.0).contains(&now) || (45.0..48.0).contains(&now);
    (0.8 + 0.2 * (now / 3.0).sin()) * if dip { 0.33 } else { 1.0 }
}

fn steady(_: f64) -> f64 {
    1.0
}

/// Each kind of line, with servers that tell the time and with servers that don't.
fn each_way(run: impl Fn(bool) -> Outcome, check: impl Fn(&Outcome) -> bool) {
    for servers_tell_time in [true, false] {
        let outcome = run(servers_tell_time);
        assert!(
            check(&outcome),
            "tell time {servers_tell_time}: {outcome:?}"
        );
    }
}

#[test]
fn an_upload_leaves_the_line_quick_and_still_uses_most_of_it() {
    each_way(
        |told| {
            run(
                0.015,
                Pipe::new(200.0, 0.2, false),
                Pipe::new(20.0, 0.5, true),
                steady,
                told,
            )
        },
        |o| o.typical_ms < 5.0 && o.late_ms < 15.0 && o.used_up > 0.75,
    );
}

#[test]
fn a_download_leaves_the_line_quick_and_still_uses_most_of_it() {
    each_way(
        |told| {
            run(
                0.015,
                Pipe::new(200.0, 0.2, true),
                Pipe::new(20.0, 0.5, false),
                steady,
                told,
            )
        },
        |o| o.typical_ms < 5.0 && o.late_ms < 15.0 && o.used_down > 0.75,
    );
}

#[test]
fn both_at_once_blames_the_right_direction() {
    each_way(
        |told| {
            run(
                0.025,
                Pipe::new(25.0, 0.5, true),
                Pipe::new(5.0, 0.6, true),
                steady,
                told,
            )
        },
        |o| o.typical_ms < 10.0 && o.late_ms < 40.0 && o.used_down > 0.7 && o.used_up > 0.7,
    );
}

#[test]
fn follows_a_wireless_line_down_and_up_again() {
    each_way(
        |told| {
            run(
                0.040,
                Pipe::new(100.0, 0.5, false),
                Pipe::new(12.0, 0.6, true),
                stormy,
                told,
            )
        },
        |o| o.typical_ms < 10.0 && o.late_ms < 150.0 && o.used_up > 0.65,
    );
}

#[test]
fn a_quiet_home_gets_no_limit() {
    let mut control = Control::default();
    for tick in 0..600u64 {
        let count = Count {
            bytes: tick * 500,
            packets: tick * 4,
        };
        // Someone else's trouble: the delay jumps, but nothing here causes it.
        let total = if tick % 100 > 80 { 0.200 } else { 0.002 };
        let added = Added { total, split: None };
        let traffic = Traffic {
            down: count,
            up: count,
        };
        let limits = control.tick(tick as f64 * 0.1, traffic, Some(added), 0.02);
        assert_eq!(limits, Limits::default());
    }
}

#[test]
fn without_answers_to_pings_there_are_no_limits() {
    let mut control = Control::default();
    for tick in 0..600u64 {
        let count = Count {
            bytes: tick * 500_000,
            packets: tick * 400,
        };
        let traffic = Traffic {
            down: count,
            up: count,
        };
        let limits = control.tick(tick as f64 * 0.1, traffic, None, 0.05);
        assert_eq!(limits, Limits::default());
    }
}

#[test]
fn a_moment_without_answers_raises_no_limit() {
    let mut control = Control::default();
    let mut bytes = 0;
    let mut limit = None;
    let mut tick = |at: u64, rate: u64, added: Option<f64>| {
        bytes += rate / 10;
        let up = Count {
            bytes,
            packets: bytes / 1_400,
        };
        let traffic = Traffic {
            up,
            ..Traffic::default()
        };
        let added = added.map(|total| Added {
            total,
            split: Some((0.0, total)),
        });
        control.tick(at as f64 * 0.1, traffic, added, 0.02).up
    };
    for at in 0..100 {
        // A queue at first, then a line that is quick and well used.
        let queue = if at < 5 { 0.200 } else { 0.0 };
        limit = tick(at, 1_000_000, Some(queue));
    }
    assert!(limit.is_some());
    for at in 100..130 {
        assert_eq!(tick(at, 1_000_000, None), limit);
    }
    // But nobody is held back for good when pings stop working.
    for at in 130..400 {
        let rate = limit.map_or(0.0, |l| l * 0.95) as u64;
        limit = tick(at, rate.max(1_000_000), None);
    }
    assert!(limit > Some(3_000_000.0), "{limit:?}");
}
