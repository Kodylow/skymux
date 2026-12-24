//! Tells a queue of our own from one that other people keep full, and takes a share of the latter.
//!
//! Sending less empties our own queue. A download of someone else on the same Wi-Fi fills up
//! whatever room that leaves, so this end would send less and less until nearly nothing is left.
//! The two look the same from here, so it takes an experiment: send more for a moment, and see
//! whether more arrives. On a link of our own it can't, because the queue already kept it busy.

use std::collections::VecDeque;
use std::time::Duration;

use tokio::time::Instant;

/// How much more the first experiment sends. Kept small, because it lengthens a queue of our own.
const FIRST_STEP: f64 = 1.1;
/// The same once it is clear that the link is shared.
const STEP: f64 = 2.0;
/// How much of the extra has to arrive. With half of the link, doubling what is on the way brings
/// a third more, and that is where it should stop.
const PAYS: f64 = 0.36;
/// How much less is sent now and then, to see whether the others are still there.
const CHECK_STEP: f64 = 0.65;
const CHECK_EVERY: Duration = Duration::from_secs(5);
/// The first time comes sooner, because a transfer that was still speeding up looks like a share.
const FIRST_CHECK: Duration = Duration::from_millis(500);
/// A transfer that gained more than this since the last round is still speeding up.
const STEADY: f64 = 1.05;
/// Round trips after which an experiment that changed nothing is over.
const TEST_ROUNDS: u32 = 5;
/// Pause after an experiment that brought nothing. It doubles each time.
const FIRST_PAUSE: Duration = Duration::from_secs(2);
const MAX_PAUSE: Duration = Duration::from_secs(30);

/// Below this round trip, look for queues that other people fill. It takes a few round trips with
/// a longer queue to find out, which pages would feel on a satellite link.
const NEARBY: Duration = Duration::from_millis(200);
/// How long the shortest round trip counts for that. Much longer than an epoch, because a queue that
/// others keep full can hide how near the other end is for a long time.
const NEARNESS_LASTS: Duration = Duration::from_secs(300);

/// Shortest time to count over, in round trips and at least. Data arrives in pieces, so a shorter
/// one says little about its speed.
const COUNT_ROUNDS: u32 = 2;
const COUNT_TIME: Duration = Duration::from_millis(100);

/// How close by the other end is, whatever queue there is at the moment.
#[derive(Default)]
pub(super) struct Nearest(Option<(Duration, Instant)>);

impl Nearest {
    pub(super) fn note(&mut self, rtt: Duration, now: Instant) {
        let keep = |(least, at): (Duration, Instant)| rtt > least && now - at < NEARNESS_LASTS;
        if !self.0.is_some_and(keep) {
            self.0 = Some((rtt, now));
        }
    }

    pub(super) fn is_near(&self) -> bool {
        self.0.is_some_and(|(rtt, _)| rtt < NEARBY)
    }

    /// The shortest round trip, or `lately` if that is shorter.
    pub(super) fn or(&self, lately: Duration) -> Duration {
        self.0.map_or(lately, |(rtt, _)| rtt.min(lately))
    }
}

/// What a finished round trip says.
pub(super) struct Round {
    pub(super) now: Instant,
    pub(super) bytes: usize,
    /// Its shortest round trip.
    pub(super) rtt: Duration,
    /// The same without what acknowledgements waited on their way back.
    pub(super) there: Duration,
    /// As much as allowed was on the way.
    pub(super) full: bool,
    /// Everything waited, though what this end sends would not explain a queue.
    pub(super) waited: bool,
    pub(super) call: bool,
    /// What may be on the way there without this module.
    pub(super) limit: usize,
}

/// Leaves it to the connections, which compete like everyone else's.
const NO_LIMIT: usize = usize::MAX / 4;

struct Test {
    from: usize,
    to: usize,
    rate: f64,
    /// When what was sent under the new limit starts to arrive.
    begins: Instant,
    ends: Instant,
    /// A check found that the link is shared.
    checked: bool,
    /// A share was taken before.
    holding: bool,
}

enum State {
    Alone {
        until: Option<Instant>,
    },
    Testing(Test),
    Holding {
        limit: usize,
        check_at: Instant,
        checked: bool,
    },
}

pub(super) struct Share {
    pub(super) nearest: Nearest,
    /// The connections found a queue that nothing sent here explains, and compete for room in it.
    crowded: bool,
    state: State,
    pause: Duration,
    /// Since when every round waited. On a link that loses packets some do and some don't.
    waited_since: Option<Instant>,
    /// Bytes a second when the last round ended.
    last_rate: f64,
    /// When the latest rounds ended, and what arrived in each. They all had the same limit.
    counted: VecDeque<(Instant, usize)>,
}

impl Share {
    pub(super) fn new() -> Self {
        Self {
            nearest: Nearest::default(),
            crowded: false,
            state: State::Alone { until: None },
            pause: FIRST_PAUSE,
            waited_since: None,
            last_rate: 0.0,
            counted: VecDeque::new(),
        }
    }

    /// Whether to look for a share of a queue that others fill.
    pub(super) fn is_open(&self, call: bool) -> bool {
        self.nearest.is_near() || self.crowded && !call
    }

    /// Whether most connections compete now. Without a crowd they must not fill the queue.
    pub(super) fn set_crowded(&mut self, crowded: bool) {
        self.crowded = crowded;
        if !crowded && self.limit() == Some(NO_LIMIT) {
            self.state = State::Alone { until: None };
        }
    }

    pub(super) fn start_over(&mut self) {
        *self = Self {
            nearest: std::mem::take(&mut self.nearest),
            crowded: self.crowded,
            ..Self::new()
        };
    }

    /// Bytes that may be on the way on a link that others fill. `None` on one of our own.
    pub(super) fn limit(&self) -> Option<usize> {
        match &self.state {
            State::Alone { .. } => None,
            State::Testing(test) => Some(test.to),
            State::Holding { limit, .. } => Some(*limit),
        }
    }

    pub(super) fn end_round(&mut self, round: &Round) {
        let now = round.now;
        let compete = match &self.state {
            State::Alone { until } => until.is_none_or(|at| at <= now),
            // Finding the right limit takes several steps, and a step takes seconds here.
            State::Testing(test) => test.to > test.from,
            State::Holding { limit, .. } => *limit < NO_LIMIT,
        };
        if self.crowded && !round.call && compete {
            self.state = State::Holding {
                limit: NO_LIMIT,
                check_at: now + CHECK_EVERY.max(round.rtt * TEST_ROUNDS),
                checked: true,
            };
            self.counted.clear();
        }
        let free = matches!(&self.state, State::Holding { limit, .. } if *limit == NO_LIMIT);
        if !round.full && !free {
            self.counted.clear();
        }
        self.counted.push_back((now, round.bytes));
        if !round.waited {
            self.waited_since = None;
        } else if self.waited_since.is_none() {
            self.waited_since = Some(now);
        }
        let Some(rate) = self.rate(round) else {
            self.give_up_if_unused(now);
            return;
        };
        let keeps_waiting = self
            .waited_since
            .is_some_and(|since| now - since >= round.rtt * COUNT_ROUNDS);
        let steady = rate <= self.last_rate * STEADY;
        self.last_rate = rate;
        match &self.state {
            State::Alone { until } => {
                if keeps_waiting && steady && until.is_none_or(|at| at <= now) {
                    // What is on the way already, which may be more than would be allowed.
                    let on_way = (rate * round.there.as_secs_f64()) as usize;
                    let from = on_way.max(round.limit);
                    self.test(round, rate, from, FIRST_STEP, None);
                }
            }
            State::Holding {
                limit,
                check_at,
                checked,
            } => {
                if !round.waited && !free {
                    self.state = State::Alone { until: None };
                } else if *check_at <= now {
                    let on_way = (rate * round.there.as_secs_f64()) as usize;
                    let from = if free { on_way } else { *limit };
                    self.test(round, rate, from, CHECK_STEP, Some(*checked));
                }
            }
            State::Testing(test) => {
                if self.counted[0].0 >= test.begins {
                    self.judge(rate, round);
                }
            }
        }
    }

    /// Goes back to normal once there has been too little to send for an answer.
    fn give_up_if_unused(&mut self, now: Instant) {
        let over = match &self.state {
            State::Alone { .. } => false,
            State::Testing(test) => now >= test.ends,
            State::Holding { check_at, .. } => now >= *check_at,
        };
        if over {
            self.state = State::Alone { until: None };
        }
    }

    /// Bytes a second over the last few round trips, once they are long enough to tell.
    fn rate(&mut self, round: &Round) -> Option<f64> {
        let enough = (round.rtt * COUNT_ROUNDS).max(COUNT_TIME);
        while self.counted.len() > 2 && round.now - self.counted[1].0 >= enough {
            self.counted.pop_front();
        }
        let took = round.now - self.counted[0].0;
        // The first round only tells when the others began.
        let bytes: usize = self.counted.iter().skip(1).map(|(_, bytes)| bytes).sum();
        (took >= enough).then(|| bytes as f64 / took.as_secs_f64())
    }

    fn test(&mut self, round: &Round, rate: f64, from: usize, step: f64, held: Option<bool>) {
        self.state = State::Testing(Test {
            from,
            to: (from as f64 * step) as usize,
            rate,
            begins: round.now + round.rtt,
            ends: round.now + round.rtt * TEST_ROUNDS,
            checked: held.unwrap_or(false),
            holding: held.is_some(),
        });
    }

    /// Decides what the limit under test brings, now that `rate` is what comes of it.
    fn judge(&mut self, rate: f64, round: &Round) {
        let State::Testing(test) = &self.state else {
            return;
        };
        let (from, to, checked) = (test.from, test.to, test.checked);
        let step = to as f64 / from as f64 - 1.0;
        let matters = (rate / test.rate - 1.0) / step >= PAYS;
        if !matters && round.now < test.ends {
            return;
        }
        if step > 0.0 && matters {
            self.test(round, rate, to, STEP, Some(checked));
        } else if step > 0.0 && !test.holding || step < 0.0 && !matters {
            // Sending more brought nothing, or sending less cost nothing: the queue is ours.
            self.state = State::Alone {
                until: Some(round.now + self.pause),
            };
            self.pause = (self.pause * 2).min(MAX_PAUSE);
        } else {
            let checked = checked || step < 0.0;
            if checked {
                self.pause = FIRST_PAUSE;
            }
            let wait = if checked { CHECK_EVERY } else { FIRST_CHECK };
            self.state = State::Holding {
                limit: from,
                check_at: round.now + wait,
                checked,
            };
        }
    }
}
