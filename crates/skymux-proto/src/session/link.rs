//! What the acknowledgements say about each carrier, and about the link behind them all.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::Instant;

use crate::frame::{Frame, Network, MAX_CHUNK_LEN};
use crate::slots::Key;

use super::share::{Round, Share};

/// How long an acknowledgement waits for company: a tenth of a round trip, between these. Planes
/// often have 50 times less upload than download, and there it is acknowledgements that hold
/// downloads up.
const ACK_DELAY: (Duration, Duration) = (Duration::from_millis(25), Duration::from_millis(60));
/// Smallest piece, and the size on a slow link. A late piece holds up everything after it.
pub(super) const MIN_PIECE: usize = 3 * 1024;
/// Pieces of the start of a reply fill two packets, and each goes to the carrier with the least on
/// the way. BBR lets an idle connection send one packet at a time, 20 ms apart at a round trip of
/// 600 ms, however much it accepts at once.
pub(super) const START_PIECE: usize = 2300;
/// Pieces a carrier's round trip is cut into.
const PIECES_PER_ROUND: u32 = 8;
/// Pieces that take less time than this only cost work.
const PIECE_TIME: Duration = Duration::from_millis(5);
/// How long a lowest round trip counts.
const RTT_EPOCH: Duration = Duration::from_secs(10);
/// Rounds over which the fastest one tells the speed of the link.
const RATE_ROUNDS: usize = 6;
/// How much of what the link holds large transfers may have on the way. More than 1 finds out when
/// it gets faster, and keeps it busy while some carriers wait for a lost packet. It moves between
/// these two: down while every piece of a round waited in a queue, up again when one did not.
const MIN_GAIN: f64 = 1.05;
const MAX_GAIN: f64 = 2.1;
const FIRST_GAIN: f64 = 1.6;
const GAIN_STEP: f64 = 0.2;
/// The largest transfers may have only this share of that while a page is on its way and the last
/// round waited in a queue. Without a queue they are in nobody's way.
const BESIDE_PAGE: f64 = 0.7;
/// A page counts as on its way for this many round trips after its last piece. Most pages ask for
/// more as soon as something arrives.
const PAGE_LASTS: u32 = 6;
/// The same for the first round of each epoch. It empties the queue, so that the lowest round trip
/// is that of the link and not of the link plus our own queue.
const DRAIN_GAIN: f64 = 0.75;
/// The same during a call, which waits in every queue we make. These steps are smaller, because each
/// one too many can be heard.
const CALL_GAIN: (f64, f64) = (0.6, 1.0);
const CALL_STEP: f64 = 0.05;
/// How much data may go out at once during a call. The rest is spread over time, because a burst
/// makes the call wait even while the link is not full.
const CALL_BURST: Duration = Duration::from_millis(10);
/// How much more pages may have on the way than large transfers.
const PAGE_SHARE: f64 = 1.25;
/// Least that may be on the way, even if the link seems to hold less.
pub(super) const MIN_WINDOW: usize = 32 * 1024;
/// The same during a call.
const CALL_MIN_WINDOW: usize = 8 * 1024;
/// The same below a round trip of `NEARBY`. At 1 Mbps it takes 0.13 s to arrive, and pages wait
/// behind it.
const MIN_NEAR_WINDOW: usize = 16 * 1024;
/// The same once enough full rounds have told how slow the link is. At 0.25 Mbps, `MIN_WINDOW` is a
/// second of queue that everything else waits in. Not where many packets get lost: rounds with
/// losses look slower than the link is, and less on the way would make the next one slower still.
const MIN_SLOW_WINDOW: usize = 12 * 1024;
/// What may be on the way while nothing is known about the link. At 0.36 Mbps it already takes
/// 1.5 s to arrive.
pub(super) const FIRST_WINDOW: usize = 64 * 1024;
/// The same where no padding will tell the speed before something large goes out. That is the way
/// from a device to the relay, which is often 10 to 100 times slower than the way back. With more,
/// TCP takes the queue for lost packets and sends everything again.
const UNPROBED_WINDOW: usize = 16 * 1024;
/// A link is a fast one if it carries this much in a small part of its round trip. How far apart
/// the pieces of a burst arrive tells how fast it is at least. Large transfers may then send what
/// such a link holds. Pages are only limited by TCP until a queue shows, because one page seldom
/// fills a link for long.
const PROOF: usize = 16 * 1024;
/// Enough to tell how fast a slow link is at least.
const SLOW_PROOF: usize = 12 * 1024;
/// How long sent bytes count as one burst.
const BURST_TIME: Duration = Duration::from_millis(100);
/// A queue shows when this many acknowledgements in a row took longer, on this many carriers. One
/// carrier alone may be waiting for a lost packet.
const QUEUED_ACKS: u32 = 12;
const QUEUED_LANES: usize = 4;
/// Ten packets, the first flight of a TCP connection, less what headers take.
const FIRST_FLIGHT: usize = 12 * 1024;
/// A connection that sent nothing for this long starts slowly again.
const FLIGHT_EXPIRES: Duration = Duration::from_secs(1);
/// A piece that arrives before one sent this much earlier has overtaken it. The link keeps the
/// order, so the earlier one waits for a lost packet, or for its connection to let it out.
const OVERTAKEN: Duration = Duration::from_millis(50);
/// Over how many pieces losses are averaged.
const LOSS_PIECES: f64 = 32.0;
/// Share of pieces that wait for a lost packet from which on a link loses a lot. With no loss at
/// all, slow connections reach half of this. With 6% of packets lost, most links exceed it.
const LOSES_A_LOT: f64 = 0.2;
/// Below this round trip, look for queues that other people fill. It takes a few round trips with
/// a longer queue to find out, which pages would feel on a satellite link.
const NEARBY: Duration = Duration::from_millis(200);
/// Guess at the round trip before anything was acknowledged.
const FIRST_RTT: Duration = Duration::from_millis(600);

/// What the link behind all carriers together can take.
pub(super) struct Link {
    /// Lowest round trip lately, in the current and the previous epoch.
    min_rtt: [Option<Duration>; 2],
    /// The same for the way there alone, in microseconds. The two clocks don't agree, so only
    /// differences between these mean anything.
    min_way: [Option<i64>; 2],
    /// Zero on the sender's clock.
    started: Instant,
    epoch_start: Instant,
    /// This is the first round of an epoch.
    draining: bool,
    /// Bytes that may be on the way while the speed of the link is unknown.
    window: usize,
    /// A burst has told how fast the link is at least.
    pub(super) measured: bool,
    /// That burst was large enough to trust.
    proven: bool,
    /// No queue has shown yet, so the link may be faster than anything seen so far.
    starting: bool,
    /// Acknowledgements in a row that took longer than the link alone, and their carriers.
    queued_acks: u32,
    queued_lanes: Vec<u32>,
    burst_start: Instant,
    /// The newest burst with an acknowledgement.
    arrived: Option<Burst>,
    round_start: Instant,
    round_bytes: usize,
    /// When the newest piece that arrived was sent.
    newest: Instant,
    /// The last trip of a piece that no other had overtaken, without a queue on the way back.
    clear_trip: Duration,
    /// Share of the latest pieces that waited for a lost packet.
    loss: f64,
    /// Lowest in this round, without overtaken pieces. If it waited, everything did.
    round_trip: Option<Trip>,
    /// How long acknowledgements waited on their way back in the last round. What they are about
    /// has left the link, but still counts as on the way.
    behind: Duration,
    /// Everything allowed was on the way at some point of this round, so its rate says how fast
    /// the link is rather than how much there was to send.
    pub(super) round_full: bool,
    /// Bytes per second of the last full rounds.
    rates: VecDeque<f64>,
    /// Between `MIN_GAIN` and `MAX_GAIN`.
    gain: f64,
    share: Share,
    /// A call is on, so stay out of its way.
    call: bool,
    /// When the link has carried everything sent so far, going by its speed.
    carried_at: Instant,
    /// See [`bulk_limit`](Self::bulk_limit). Only an acknowledgement changes it, and every piece
    /// that goes out asks for it.
    limit: usize,
    /// When the last piece of a page went out.
    page_at: Option<Instant>,
    /// Every piece of the last round waited in a queue.
    queued: bool,
}

/// What is known about the arrival of pieces that went out together.
struct Burst {
    began: Instant,
    /// When its first and last piece arrived, by the other end's clock.
    first: Duration,
    last: Duration,
    first_bytes: usize,
    bytes: usize,
}

/// What one acknowledgement took.
#[derive(Clone, Copy)]
struct Trip {
    rtt: Duration,
    /// What it would be without a queue on the way back. That one is not of our making: other
    /// data goes that way.
    there: Duration,
}

/// What an acknowledgement says about the newest frame it covers.
pub(super) struct Acked {
    pub(super) lane: u32,
    pub(super) sent: Sent,
    /// Its round trip, less what the other end waited before it answered.
    pub(super) rtt: Duration,
    /// When it arrived, by the other end's clock.
    pub(super) clock: Option<Duration>,
    /// When the oldest frame went out that is newly acknowledged.
    pub(super) oldest_at: Instant,
    /// Newly acknowledged.
    pub(super) bytes: usize,
    /// Still on the way.
    pub(super) in_flight: usize,
    /// Open carriers.
    pub(super) lanes: usize,
}

impl Link {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            min_rtt: [None; 2],
            min_way: [None; 2],
            started: now,
            epoch_start: now,
            draining: false,
            window: UNPROBED_WINDOW,
            measured: false,
            proven: false,
            starting: true,
            queued_acks: 0,
            queued_lanes: Vec::new(),
            burst_start: now,
            arrived: None,
            round_start: now,
            round_bytes: 0,
            newest: now,
            clear_trip: FIRST_RTT,
            loss: 0.0,
            round_trip: None,
            behind: Duration::ZERO,
            round_full: false,
            rates: VecDeque::new(),
            gain: FIRST_GAIN,
            share: Share::new(),
            call: false,
            carried_at: now,
            limit: UNPROBED_WINDOW,
            page_at: None,
            queued: false,
        }
    }

    /// Padding is about to tell how fast the link is.
    pub(super) fn probed(&mut self) {
        if self.starting && !self.measured {
            self.window = self.window.max(FIRST_WINDOW);
            self.limit = self.work_out_limit();
        }
    }

    pub(super) fn in_call(&self) -> bool {
        self.call
    }

    pub(super) fn set_call(&mut self, on: bool) {
        self.call = on;
        self.behind = Duration::ZERO;
        // Whatever waits in a queue now goes first.
        self.gain = if on { DRAIN_GAIN } else { FIRST_GAIN };
        self.limit = self.work_out_limit();
    }

    /// Whether the next piece has to wait because of a call.
    pub(super) fn holds_back(&self, now: Instant) -> bool {
        self.next_piece_at().is_some_and(|at| at > now)
    }

    /// When the next piece may go out. Without a call, that is always at once.
    pub(super) fn next_piece_at(&self) -> Option<Instant> {
        self.call.then(|| self.carried_at - CALL_BURST)
    }

    /// Notes that a new piece goes out.
    pub(super) fn sends_piece(&mut self, bytes: usize, now: Instant) {
        let rate = self.rate() * self.gain;
        if self.call && rate > 0.0 {
            let takes = Duration::from_secs_f64(bytes as f64 / rate);
            self.carried_at = self.carried_at.max(now) + takes;
        }
    }

    pub(super) fn min_rtt(&self) -> Duration {
        let known = self.min_rtt.iter().flatten().min();
        known.copied().unwrap_or(FIRST_RTT)
    }

    /// How long the other end's acknowledgements wait, and ours. A call needs to know of a queue
    /// early.
    pub(super) fn ack_delay(&self) -> Duration {
        let known = self.min_rtt.iter().flatten().min().filter(|_| !self.call);
        known.map_or(ACK_DELAY.0, |rtt| {
            (*rtt / 10).clamp(ACK_DELAY.0, ACK_DELAY.1)
        })
    }

    /// How long after a piece goes out its acknowledgement is here, without a queue.
    fn answers_in(&self) -> Duration {
        self.min_rtt() + self.ack_delay()
    }

    fn least(&self) -> usize {
        let unprobed = self.starting && !self.measured;
        if self.call {
            CALL_MIN_WINDOW
        } else if self.min_rtt() < NEARBY {
            MIN_NEAR_WINDOW
        } else if unprobed || self.rates.len() >= RATE_ROUNDS / 2 && self.loss < LOSES_A_LOT / 2.0 {
            MIN_SLOW_WINDOW
        } else {
            MIN_WINDOW
        }
    }

    /// Notes that something goes out, and returns when its burst began.
    fn sending(&mut self, now: Instant) -> Instant {
        if now - self.burst_start > BURST_TIME {
            self.burst_start = now;
        }
        self.burst_start
    }

    /// How long the pieces of a burst took to arrive after the first one, once there are enough of
    /// them to tell. The first one may have waited behind others, so its own time says little.
    fn burst_spread(&mut self, acked: &Acked) -> Option<(usize, Duration)> {
        let burst = acked.sent.burst;
        // The other end knows best when something arrived there.
        let at = acked
            .clock
            .unwrap_or_else(|| acked.sent.at + acked.rtt - self.started);
        match &mut self.arrived {
            Some(known) if known.began == burst => {
                // Reports overtake each other, because each carrier brings its own.
                if at < known.first {
                    known.first = at;
                    known.first_bytes = acked.bytes;
                }
                known.last = known.last.max(at);
                known.bytes += acked.bytes;
                let bytes = known.bytes - known.first_bytes;
                (bytes >= 2 * MIN_PIECE).then(|| (bytes, known.last - known.first))
            }
            Some(known) if known.began > burst => None,
            // A tiny frame takes less time on a slow connection than a piece does.
            _ if acked.bytes < START_PIECE => None,
            newest => {
                *newest = Some(Burst {
                    began: burst,
                    first: at,
                    last: at,
                    first_bytes: acked.bytes,
                    bytes: acked.bytes,
                });
                None
            }
        }
    }

    pub(super) fn acknowledged(&mut self, acked: &Acked, now: Instant) {
        self.learn(acked, now);
        self.limit = self.work_out_limit();
    }

    fn learn(&mut self, acked: &Acked, now: Instant) {
        if now - self.epoch_start >= RTT_EPOCH {
            self.min_rtt = [None, self.min_rtt[0]];
            self.min_way = [None, self.min_way[0]];
            self.epoch_start = now;
            self.draining = true;
        }
        let rtt = acked.rtt;
        // What waited behind a lost packet comes all at once, however slow the link is.
        let spread = if self.is_overtaken(acked.oldest_at) {
            None
        } else {
            self.burst_spread(acked)
        };
        self.min_rtt[0] = Some(self.min_rtt[0].map_or(rtt, |min| min.min(rtt)));
        let there = self.way_there(acked);
        let overtaken = self.is_overtaken(acked.sent.at);
        self.newest = self.newest.max(acked.sent.at);
        if acked.sent.at_once {
            self.count_loss(there, overtaken);
            if !overtaken {
                let lowest = self.round_trip.filter(|trip| trip.there <= there);
                self.round_trip = Some(lowest.unwrap_or(Trip { rtt, there }));
            }
            if self.starting && self.queue_shows(acked, there, spread) {
                self.starting = false;
                self.queued_acks = 0;
                self.queued_lanes.clear();
                self.window = self.window.min(acked.in_flight.max(self.least()));
                self.rates.clear();
                self.start_round(now);
                return;
            }
        }
        self.round_bytes += acked.bytes;
        if now - self.round_start >= self.min_rtt().max(self.ack_delay()) {
            self.end_round(now);
        }
    }

    /// The round trip of an acknowledgement, less what it waited on its way back.
    fn way_there(&mut self, acked: &Acked) -> Duration {
        let Some(clock) = acked.clock else {
            return acked.rtt;
        };
        let micros = |time: Duration| i64::try_from(time.as_micros()).unwrap_or(i64::MAX);
        let way = micros(clock).saturating_sub(micros(acked.sent.at - self.started));
        self.min_way[0] = Some(self.min_way[0].map_or(way, |min| min.min(way)));
        let min = self.min_way.iter().flatten().min().copied().unwrap_or(way);
        if self.call {
            // The call goes both ways. What we send brings acknowledgements that make it wait on
            // the way back too.
            return acked.rtt;
        }
        let waited = Duration::from_micros(way.saturating_sub(min).unsigned_abs());
        (self.min_rtt() + waited).min(acked.rtt)
    }

    /// Whether something sent later has arrived already.
    fn is_overtaken(&self, sent_at: Instant) -> bool {
        sent_at + OVERTAKEN < self.newest
    }

    /// Whether a carrier holds what is on it up, while the link carries on. Without the second half
    /// it may just wait in a long queue like everything else, and making room for more would
    /// lengthen that queue until every carrier looks late.
    pub(super) fn is_stuck(&self, lane: &Lane, now: Instant) -> bool {
        let passed = |sent: &Sent| self.is_overtaken(sent.at);
        lane.stalled || lane.is_late(now) && lane.sent.front().is_some_and(passed)
    }

    /// Repairing a loss takes at least a round trip more. Anything shorter was held back by its
    /// connection.
    fn count_loss(&mut self, there: Duration, overtaken: bool) {
        let lost = overtaken && there > self.clear_trip + self.min_rtt() * 7 / 10;
        self.loss += (f64::from(u8::from(lost)) - self.loss) / LOSS_PIECES;
        if !overtaken {
            self.clear_trip = there;
        }
    }

    /// Bytes of `lane` that have left the link, though the other end can't report them before a
    /// lost packet is repaired. Zero unless the link loses a lot, because connections hold
    /// pieces back too, and those are still to come. Zero during a call, which waits behind any
    /// wrong guess.
    pub(super) fn held_up(&self, lane: &Lane) -> usize {
        if self.starting || self.call || self.loss < LOSES_A_LOT {
            return 0;
        }
        let overtaken = lane
            .sent
            .iter()
            .take_while(|sent| self.is_overtaken(sent.at));
        let held_up = overtaken.filter(|sent| sent.at_once).map(|sent| sent.bytes);
        held_up.sum::<usize>().min(lane.in_flight)
    }

    /// Whether everything sent lately waited in a queue. Allows more on the way if it did not.
    fn queue_shows(
        &mut self,
        acked: &Acked,
        there: Duration,
        spread: Option<(usize, Duration)>,
    ) -> bool {
        let min = self.min_rtt();
        let little = (min / 6).max(PIECE_TIME * 2);
        let queued = there > min + (min / 13).max(PIECE_TIME * 2);
        // Bytes a second. Even two pieces tell a fast link, because nothing arrives closer
        // together than the link carries it.
        let rate = spread.map(|(bytes, took)| bytes as f64 / took.max(PIECE_TIME).as_secs_f64());
        let fast = rate.filter(|rate| rate * little.as_secs_f64() >= PROOF as f64);
        if let Some(rate) = fast.filter(|_| !queued || !self.measured) {
            // Two pieces may come together by chance, so they count only until there is more.
            let enough = spread.is_some_and(|(bytes, _)| bytes >= PROOF);
            if enough || !self.proven {
                let holds = (rate * self.answers_in().as_secs_f64()) as usize;
                let replaces = enough && self.measured && !self.proven;
                self.window = holds.max(if replaces { FIRST_WINDOW } else { self.window });
                self.proven = enough;
            }
            self.measured = true;
            if !queued {
                // That is only the least it can do, because the burst may have been sent slowly.
                self.window = self.window.saturating_add(acked.bytes);
            }
        } else if queued {
            return self.count_queued(acked);
        } else {
            // Quickly up to what a probed link starts with, and then like TCP.
            let times = if self.window < FIRST_WINDOW { 2 } else { 1 };
            self.window = self.window.saturating_add(times * acked.bytes);
            // Not a fast link, but it carries at least what it just did.
            let told = spread.filter(|(bytes, _)| *bytes >= SLOW_PROOF).and(rate);
            if let Some(rate) = told {
                let holds = rate * self.answers_in().as_secs_f64();
                self.window = self.window.max((holds as usize).min(FIRST_WINDOW));
            }
        }
        self.queued_acks = 0;
        self.queued_lanes.clear();
        false
    }

    /// Whether enough acknowledgements in a row waited in a queue, this one included.
    fn count_queued(&mut self, acked: &Acked) -> bool {
        // With so little on the way, any queue belongs to someone else.
        let ours = if self.measured && self.min_rtt() < NEARBY {
            PROOF.max(self.window / 2)
        } else if !self.measured {
            PROOF.min(self.window / 2)
        } else {
            PROOF
        };
        if acked.in_flight < ours {
            return false;
        }
        self.queued_acks += 1;
        if !self.queued_lanes.contains(&acked.lane) {
            self.queued_lanes.push(acked.lane);
        }
        self.queued_acks >= QUEUED_ACKS && self.queued_lanes.len() >= acked.lanes.min(QUEUED_LANES)
    }

    /// How much longer than `min` a round trip may take before it counts as time in a queue.
    fn little_wait(&self, min: Duration) -> Duration {
        let rate = self.rate();
        if !self.call || rate == 0.0 {
            return (min / 8).max(PIECE_TIME);
        }
        // A few pieces on different carriers may meet.
        let pieces = Duration::from_secs_f64((3 * MIN_PIECE) as f64 / rate);
        (min / 16).max(pieces)
    }

    fn start_round(&mut self, now: Instant) {
        self.round_start = now;
        self.round_bytes = 0;
        self.round_trip = None;
        self.round_full = false;
    }

    fn end_round(&mut self, now: Instant) {
        let rate = self.round_bytes as f64 / (now - self.round_start).as_secs_f64();
        let min = self.min_rtt();
        let wait = self.little_wait(min);
        let queued = self.round_trip.is_some_and(|trip| trip.there > min + wait);
        if self.round_trip.is_some() {
            self.queued = queued;
        }
        // Held back by a low gain, a round says how little was sent rather than what fits. Only at
        // the lowest one is the link itself what is slow.
        let tells = !self.call || self.gain >= 1.0 || self.gain <= CALL_GAIN.0;
        if self.call {
            let step = if queued { -2.0 * CALL_STEP } else { CALL_STEP };
            self.gain = (self.gain + step).clamp(CALL_GAIN.0, CALL_GAIN.1);
        } else if queued {
            self.gain = (self.gain * 0.85).max(MIN_GAIN);
        } else if self.round_full && !self.starting {
            self.gain = (self.gain + GAIN_STEP).min(MAX_GAIN);
        }
        self.draining = false;
        if let Some(trip) = self.round_trip {
            self.behind = trip.rtt - trip.there;
        }
        // A round with little to send says nothing, unless it was faster than what is known.
        if self.round_full && tells || self.rates.len() >= 2 && rate > self.rate() {
            self.rates.push_back(rate);
            if self.rates.len() > RATE_ROUNDS {
                self.rates.pop_front();
            }
        }
        if let Some(Trip { rtt, there }) = self
            .round_trip
            .filter(|_| min < NEARBY && self.rates.len() >= 2)
        {
            let little = (min / 8).max(PIECE_TIME * 2);
            self.share.end_round(&Round {
                now,
                bytes: self.round_bytes,
                rtt,
                full: self.round_full,
                waited: self.gain < FIRST_GAIN * 0.85 && there > min + little,
                there,
                limit: self.limit_ahead(),
            });
        }
        self.start_round(now);
    }

    /// The fastest of the last full rounds. Two at a time, because data that waited for a lost
    /// packet is counted in the next round.
    fn rate(&self) -> f64 {
        match self.rates.len() {
            0 => 0.0,
            1 => self.rates[0],
            _ => {
                let pairs = self.rates.iter().zip(self.rates.iter().skip(1));
                pairs.map(|(a, b)| (a + b) / 2.0).fold(0.0, f64::max)
            }
        }
    }

    /// Bytes per second it carries, as far as that is known.
    pub(super) fn speed(&self) -> f64 {
        if self.rates.len() >= 2 && !self.starting {
            return self.rate().max(1.0);
        }
        self.rate()
            .max(self.window as f64 / self.answers_in().as_secs_f64())
    }

    fn average_rate(&self) -> f64 {
        self.rates.iter().sum::<f64>() / self.rates.len().max(1) as f64
    }

    /// Bytes that may be on the way before large transfers wait. More would only sit in a queue,
    /// and pages behind them.
    pub(super) fn bulk_limit(&self) -> usize {
        self.limit
    }

    fn work_out_limit(&self) -> usize {
        // What has arrived stays on the books until the other end reports it.
        let arrived = self.average_rate() * self.behind.as_secs_f64();
        self.limit_ahead().saturating_add(arrived as usize)
    }

    /// The part of the limit that is for data that has not arrived.
    fn limit_ahead(&self) -> usize {
        let share = self.share.limit().filter(|_| self.min_rtt() < NEARBY);
        if let Some(limit) = share {
            return limit.max(self.least());
        }
        let gain = if self.draining { DRAIN_GAIN } else { self.gain };
        let fits = self.rate() * self.answers_in().as_secs_f64();
        let limit = ((fits * gain) as usize).max(self.least());
        if self.starting || self.rates.len() < 2 {
            limit.max(self.window)
        } else {
            limit
        }
    }

    /// Notes that a piece of a page goes out.
    pub(super) fn sends_page(&mut self, now: Instant) {
        self.page_at = Some(now);
    }

    /// The same for the largest transfers, which make room for pages.
    pub(super) fn largest_limit(&self, now: Instant) -> usize {
        let lasts = self.answers_in() * PAGE_LASTS;
        if self.queued && self.page_at.is_some_and(|at| now - at < lasts) {
            (self.limit as f64 * BESIDE_PAGE) as usize
        } else {
            self.limit
        }
    }

    /// The same for pages. A queue that overflows costs them more than waiting here.
    pub(super) fn page_limit(&self) -> usize {
        if self.call {
            return self.bulk_limit();
        }
        if self.starting && self.measured {
            return usize::MAX;
        }
        let share = (self.bulk_limit() as f64 * PAGE_SHARE) as usize;
        share.max(self.bulk_limit() + 2 * MIN_PIECE)
    }
}

/// A counted frame on its way.
#[derive(Clone, Copy)]
pub(super) struct Sent {
    pub(super) id: Key,
    pub(super) bytes: usize,
    pub(super) at: Instant,
    /// The connection could send it at once, so its round trip is that of the link. TCP holds
    /// the rest back until earlier bytes were acknowledged.
    pub(super) at_once: bool,
    /// When the burst it belongs to began.
    pub(super) burst: Instant,
}

pub(super) struct Lane {
    pub(super) id: u32,
    pub(super) network: Network,
    pub(super) wake: Arc<Notify>,
    /// Its writer waits for something to send.
    pub(super) idle: bool,
    /// Its connection has not taken the last frames yet.
    pub(super) writing: bool,
    /// Frames that must use this carrier.
    pub(super) direct: VecDeque<Frame>,
    /// Counted frames the other end has not acknowledged, oldest first.
    pub(super) sent: VecDeque<Sent>,
    /// When the oldest of them counts as late. Every piece that goes out asks this of every
    /// carrier, so it is kept here rather than worked out each time.
    pub(super) late_at: Option<Instant>,
    /// When to give up waiting for it, if the carrier's owner did not notice by then. Later than
    /// `late_at`, because sending twice costs data.
    pub(super) silent_at: Option<Instant>,
    pub(super) acked: u64,
    pub(super) in_flight: usize,
    /// What TCP lets out at once: ten packets at first, and more with everything that arrives.
    flight: usize,
    last_sent: Instant,
    pub(super) rtt: Option<(Duration, Duration)>,
    pub(super) round_start: Instant,
    pub(super) round_bytes: usize,
    pub(super) piece: usize,
    /// The owner heard nothing from it for too long.
    pub(super) stalled: bool,
    /// Counted frames that arrived here, and the bytes the other end was not told about yet.
    pub(super) received: u64,
    pub(super) received_at: Instant,
    pub(super) unreported_bytes: usize,
    /// When to report them. Reports use the carrier they are about: if that has died, the other
    /// end must find out anyway.
    pub(super) report_at: Option<Instant>,
}

impl Lane {
    pub(super) fn new(id: u32, network: Network, now: Instant) -> Self {
        Self {
            id,
            network,
            wake: Arc::default(),
            idle: false,
            writing: false,
            direct: VecDeque::new(),
            sent: VecDeque::new(),
            late_at: None,
            silent_at: None,
            acked: 0,
            in_flight: 0,
            flight: FIRST_FLIGHT,
            last_sent: now,
            rtt: None,
            round_start: now,
            round_bytes: 0,
            piece: MIN_PIECE,
            stalled: false,
            received: 0,
            received_at: now,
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

    /// Notes that a frame goes out.
    pub(super) fn sending(&mut self, id: Key, bytes: usize, link: &mut Link, now: Instant) {
        if self.in_flight == 0 && now - self.last_sent > FLIGHT_EXPIRES {
            self.flight = FIRST_FLIGHT;
        }
        self.last_sent = now;
        self.in_flight += bytes;
        self.sent.push_back(Sent {
            id,
            bytes,
            at: now,
            at_once: self.in_flight <= self.flight,
            burst: link.sending(now),
        });
        if self.sent.len() == 1 {
            self.time_oldest();
        }
    }

    /// Notes that `bytes` arrived, and sizes pieces by how much gets through.
    pub(super) fn delivered(&mut self, bytes: usize, now: Instant) {
        self.in_flight = self.in_flight.saturating_sub(bytes);
        self.flight += bytes;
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

    /// How long an acknowledgement takes, give or take what it usually varies.
    pub(super) fn usual_rtt(&self) -> Option<Duration> {
        self.rtt.map(|(rtt, var)| rtt + var)
    }

    /// How long an acknowledgement may take before a piece counts as late.
    pub(super) fn patience(&self) -> Duration {
        let (rtt, var) = self.rtt.unwrap_or((FIRST_RTT, FIRST_RTT / 2));
        rtt + (4 * var).max(rtt / 4).max(Duration::from_millis(50))
    }

    /// Call it when the oldest frame or the round trip changed.
    pub(super) fn time_oldest(&mut self) {
        let oldest = self.sent.front().map(|sent| sent.at);
        let patience = self.patience();
        self.late_at = oldest.map(|at| at + patience);
        self.silent_at = oldest.map(|at| at + 2 * patience);
    }

    pub(super) fn is_silent(&self, now: Instant) -> bool {
        self.stalled || self.silent_at.is_some_and(|at| at <= now)
    }

    pub(super) fn is_late(&self, now: Instant) -> bool {
        self.stalled || self.late_at.is_some_and(|at| at <= now)
    }
}
