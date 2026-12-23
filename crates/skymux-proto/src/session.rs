//! The sending side of a session: every stream of a device, over all its carriers together.
//!
//! A stream does not belong to a carrier. Streams put bytes into the [`Outbox`], and each carrier
//! takes the next piece when its connection has room, so the carrier that drains fastest sends
//! most. The other end counts what arrives on each carrier. TCP keeps order, so that count says
//! exactly which pieces are still missing when a carrier stalls or dies, and those go out again on
//! another one.
//!
//! What goes first, whichever stream it belongs to:
//! 1. control frames, and pieces that a dead carrier lost;
//! 2. the start of every stream, which is where pages are won, then streams that have sent little,
//!    then large transfers;
//! 3. when nothing new is waiting, second copies of pieces that are late on their carrier.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{anyhow, Result};
use bytes::Bytes;
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::flow::ByteQueue;
use crate::frame::{Frame, FrameType, HEADER_LEN, MAX_CHUNK_LEN};

/// Bytes a stream may keep waiting for a carrier. More would only sit in memory.
const MAX_QUEUED: usize = 256 * 1024;
/// How long an acknowledgement waits for company.
const ACK_DELAY: Duration = Duration::from_millis(25);
/// Received bytes that are acknowledged without waiting.
const ACK_EVERY: usize = 64 * 1024;
/// Streams that sent less than each of these go ahead of those that sent more.
const LEVELS: [u64; 4] = [16 * 1024, 64 * 1024, 256 * 1024, 1024 * 1024];
/// Levels that belong to pages rather than large transfers.
const PAGE_LEVELS: usize = 3;
/// How far to look for a page's piece among the late ones of a carrier.
const PAGE_SCAN: usize = 64;
/// A stream that was quiet for this long starts over as a new one, because a connection that
/// loaded a video a minute ago may be loading a page now.
const QUIET: Duration = Duration::from_secs(1);
/// The first bytes of a stream are sent on two carriers at once: a TLS hello, or its answer.
const EAGER_BYTES: u64 = 4 * 1024;
/// Smallest piece, and the size on a slow link. A late piece holds up everything after it.
const MIN_PIECE: usize = 4 * 1024;
/// Pieces of a page stay small on a fast link too. An idle connection sends only about 14 KB in
/// its first round trip, so a reply arrives soonest when every carrier takes a little of it.
const PAGE_PIECE: usize = 8 * 1024;
/// Pieces a carrier's round trip is cut into.
const PIECES_PER_ROUND: usize = 8;
/// Copies of a piece that may be on their way over carriers that still work.
const MAX_COPIES: u8 = 3;
/// How long a lowest round trip counts.
const RTT_EPOCH: Duration = Duration::from_secs(10);
/// Rounds over which the fastest one tells the speed of the link.
const RATE_ROUNDS: usize = 8;
/// How much more than the link holds large transfers may have on the way, so that they find out
/// when it gets faster, and keep it busy while some carriers wait for a lost packet.
const BULK_GAIN: f64 = 1.75;
/// The same until the speed of the link is known.
const STARTUP_GAIN: f64 = 3.0;
const MIN_BULK: usize = 128 * 1024;
/// Guess at the round trip before anything was acknowledged.
const FIRST_RTT: Duration = Duration::from_millis(600);
/// How often a stream held up by its session's memory looks again.
const MEMORY_POLL: Duration = Duration::from_millis(50);

/// Whether the receiver counts a frame. Everything else belongs to one carrier only.
pub fn is_counted(frame_type: FrameType) -> bool {
    use FrameType::*;
    matches!(
        frame_type,
        Open | ExpressReq | OpenOk | Data | Fin | Rst | WindowUpdate | LaneClosed | LaneStalled
    )
}

/// What the link behind all carriers together can take.
struct Link {
    /// Lowest round trip lately, in the current and the previous epoch.
    min_rtt: [Option<Duration>; 2],
    epoch_start: Instant,
    /// When the newest piece that was acknowledged went out.
    newest_acked: Option<Instant>,
    round_start: Instant,
    round_bytes: usize,
    /// Large transfers filled their share at some point of this round, so its rate says how fast
    /// the link is rather than how much there was to send.
    round_full: bool,
    /// Bytes per second of the last full rounds.
    rates: VecDeque<f64>,
    /// Full rounds since the link last looked much faster than before.
    steady_rounds: u32,
}

impl Link {
    fn new(now: Instant) -> Self {
        Self {
            min_rtt: [None; 2],
            epoch_start: now,
            newest_acked: None,
            round_start: now,
            round_bytes: 0,
            round_full: false,
            rates: VecDeque::new(),
            steady_rounds: 0,
        }
    }

    fn min_rtt(&self) -> Duration {
        self.min_rtt
            .iter()
            .flatten()
            .min()
            .copied()
            .unwrap_or(FIRST_RTT)
    }

    fn acknowledged(&mut self, sent: Instant, bytes: usize, now: Instant) {
        if now - self.epoch_start >= RTT_EPOCH {
            self.min_rtt = [None, self.min_rtt[0]];
            self.epoch_start = now;
        }
        let rtt = now - sent;
        self.min_rtt[0] = Some(self.min_rtt[0].map_or(rtt, |min| min.min(rtt)));
        self.newest_acked = self.newest_acked.max(Some(sent));
        self.round_bytes += bytes;
        let elapsed = now - self.round_start;
        if elapsed < self.min_rtt() {
            return;
        }
        let rate = self.round_bytes as f64 / elapsed.as_secs_f64();
        let before = self.rate();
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

    /// Bytes of large transfers worth having on the way. More would only wait in a queue on the
    /// way, and pages behind them.
    fn bulk_limit(&self) -> usize {
        let fits = self.rate() * self.min_rtt().as_secs_f64();
        let gain = if self.steady_rounds < 3 {
            STARTUP_GAIN
        } else {
            BULK_GAIN
        };
        ((fits * gain) as usize).max(MIN_BULK)
    }
}

/// Whether a frame opens the stream it names.
fn opens_stream(frame_type: FrameType) -> bool {
    matches!(frame_type, FrameType::Open | FrameType::ExpressReq)
}

struct Item {
    frame: Frame,
    /// Carriers it was sent on that are still open.
    lanes: Vec<u32>,
    copies: u8,
    /// Worth sending twice at once.
    eager: bool,
}

struct Lane {
    wake: Arc<Notify>,
    /// Its writer waits for something to send.
    idle: bool,
    /// Frames that must use this carrier.
    direct: VecDeque<Frame>,
    /// Counted frames the other end has not acknowledged, oldest first.
    sent: VecDeque<(u64, Instant)>,
    /// How many of `sent`, from the front, were considered for a copy elsewhere.
    copied: usize,
    acked: u64,
    in_flight: usize,
    rtt: Option<(Duration, Duration)>,
    round_start: Instant,
    round_bytes: usize,
    piece: usize,
    /// The owner heard nothing from it for too long.
    stalled: bool,
    /// Counted frames that arrived here, and the bytes the other end was not told about yet.
    received: u64,
    unreported_bytes: usize,
    /// When to report them. Reports use the carrier they are about: if that has died, the other
    /// end must find out anyway.
    report_at: Option<Instant>,
}

impl Lane {
    fn new(now: Instant) -> Self {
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

    fn sample_rtt(&mut self, sample: Duration) {
        self.rtt = Some(match self.rtt {
            None => (sample, sample / 2),
            Some((rtt, var)) => ((rtt * 7 + sample) / 8, (var * 3 + rtt.abs_diff(sample)) / 4),
        });
    }

    /// How long an acknowledgement may take before a piece counts as late.
    fn patience(&self) -> Duration {
        let (rtt, var) = self.rtt.unwrap_or((FIRST_RTT, FIRST_RTT / 2));
        rtt + (4 * var).max(rtt / 4).max(Duration::from_millis(50))
    }

    /// When something sent at `sent` counts as late. Everything takes longer while a queue on the
    /// way grows, so there is no hurry until something sent after it has arrived.
    fn late_from(&self, sent: Instant, newest_acked: Option<Instant>) -> Instant {
        let patience = self.patience();
        if self.stalled {
            sent
        } else if newest_acked.is_some_and(|newest| newest > sent + patience / 4) {
            sent + patience
        } else {
            sent + patience * 2
        }
    }

    fn late_at(&self) -> Option<Instant> {
        Some(self.sent.front()?.1 + self.patience())
    }

    fn is_late(&self, now: Instant) -> bool {
        self.stalled || self.late_at().is_some_and(|at| at <= now)
    }
}

struct OutStream {
    /// Bytes not sent yet.
    queue: ByteQueue,
    limit: u64,
    /// The request to open the stream, until it is acknowledged, and the carriers it is on. No
    /// other frame of the stream may reach the other end before it.
    open: Option<(Frame, Vec<u32>)>,
    finished: bool,
    /// Frames sent and not acknowledged.
    in_flight: usize,
    closed: bool,
    /// Bytes sent since the stream was last quiet.
    recent: u64,
    last_sent: Instant,
    scheduled: bool,
    changed: Arc<Notify>,
}

impl OutStream {
    fn has_work(&self) -> bool {
        self.queue.len() > 0 || self.finished
    }

    fn level(&self) -> usize {
        LEVELS
            .iter()
            .position(|limit| self.recent < *limit)
            .unwrap_or(LEVELS.len())
    }
}

struct State {
    lanes: BTreeMap<u32, Lane>,
    streams: HashMap<u32, OutStream>,
    items: HashMap<u64, Item>,
    next_item: u64,
    control: VecDeque<Frame>,
    /// Items that no open carrier holds any more.
    lost: VecDeque<u64>,
    /// Items waiting for their second carrier.
    eager: VecDeque<u64>,
    /// Streams with something to send, by how much they sent lately.
    ready: [VecDeque<u32>; LEVELS.len() + 1],
    link: Link,
    /// Bytes waiting or not acknowledged.
    memory: usize,
    rescued: u64,
}

/// See the [module documentation](self).
pub struct Outbox {
    state: Mutex<State>,
    max_memory: usize,
    fair: bool,
}

impl Outbox {
    /// With `pages_first` unset, streams take turns however much they sent.
    pub fn new(max_memory: usize, pages_first: bool) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                lanes: BTreeMap::new(),
                streams: HashMap::new(),
                items: HashMap::new(),
                next_item: 0,
                control: VecDeque::new(),
                lost: VecDeque::new(),
                eager: VecDeque::new(),
                ready: Default::default(),
                link: Link::new(Instant::now()),
                memory: 0,
                rescued: 0,
            }),
            max_memory,
            fair: !pages_first,
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Adds a carrier. Its writer calls [`next`](Self::next) until that returns false.
    pub fn open_lane(&self, lane: u32) {
        let now = Instant::now();
        self.lock().lanes.insert(lane, Lane::new(now));
    }

    /// Gives up on a carrier. What the other end did not acknowledge goes out on another one, and
    /// the other end learns what arrived here, so that it does the same.
    pub fn close_lane(&self, lane: u32) {
        let mut st = self.lock();
        if let Some(count) = st.lanes.get(&lane).map(|l| l.received) {
            st.control.push_back(Frame::lane_closed(lane, count));
            st.lose_lane(lane);
        }
    }

    /// The other end gave up on a carrier after receiving `count` frames on it.
    pub fn lane_closed(&self, lane: u32, count: u64) {
        self.acknowledge(lane, count);
        self.lock().lose_lane(lane);
    }

    /// Whether to keep new data off a carrier until it is heard from again. The other end is told,
    /// because it cannot see that nothing arrives.
    pub fn set_stalled(&self, lane: u32, stalled: bool) {
        let mut st = self.lock();
        if let Some(l) = st.lanes.get_mut(&lane) {
            if l.stalled != stalled {
                l.stalled = stalled;
                if stalled {
                    let count = l.received;
                    st.control.push_back(Frame::lane_stalled(lane, count));
                }
                st.wake(2);
            }
        }
    }

    /// The other end received `count` frames on a carrier and then heard nothing for too long.
    pub fn lane_stalled(&self, lane: u32, count: u64) {
        self.acknowledge(lane, count);
        let mut st = self.lock();
        if let Some(l) = st.lanes.get_mut(&lane) {
            l.stalled = true;
            st.wake(2);
        }
    }

    /// Bytes on their way over a carrier.
    pub fn in_flight(&self, lane: u32) -> usize {
        self.lock().lanes.get(&lane).map_or(0, |l| l.in_flight)
    }

    /// First messages that arrived sooner on their second carrier.
    pub fn rescued(&self) -> u64 {
        self.lock().rescued
    }

    /// Sends a frame that every carrier may take, ahead of data.
    pub fn send(&self, frame: Frame) {
        let mut st = self.lock();
        st.control.push_back(frame);
        st.wake(1);
    }

    /// Sends a frame on one carrier. Returns false if that is gone.
    pub fn send_on(&self, lane: u32, frame: Frame) -> bool {
        let mut st = self.lock();
        let Some(l) = st.lanes.get_mut(&lane) else {
            return false;
        };
        l.direct.push_back(frame);
        l.wake.notify_one();
        true
    }

    /// Notes that a frame arrived on `lane`, and counts it if it is one that [`is_counted`].
    pub fn count_received(&self, lane: u32, frame: &Frame) {
        let mut st = self.lock();
        let Some(l) = st.lanes.get_mut(&lane) else {
            return;
        };
        l.stalled = false;
        if !is_counted(frame.frame_type) {
            return;
        }
        l.received += 1;
        l.unreported_bytes += HEADER_LEN + frame.payload.len();
        let now = Instant::now();
        let due = if l.unreported_bytes >= ACK_EVERY {
            now
        } else {
            now + ACK_DELAY
        };
        if l.report_at.is_none_or(|at| due < at) {
            l.report_at = Some(due);
            l.wake.notify_one();
        }
    }

    /// The other end received `count` frames on `lane` so far.
    pub fn acknowledge(&self, lane: u32, count: u64) {
        let now = Instant::now();
        let mut st = self.lock();
        let st = &mut *st;
        let Some(l) = st.lanes.get_mut(&lane) else {
            return;
        };
        let newly = count.saturating_sub(l.acked).min(l.sent.len() as u64) as usize;
        if newly == 0 {
            return;
        }
        l.acked += newly as u64;
        l.copied = l.copied.saturating_sub(newly);
        l.sample_rtt(now - l.sent[newly - 1].1);
        let newest = l.sent[newly - 1].1;
        let delivered: Vec<u64> = l.sent.drain(..newly).map(|(id, _)| id).collect();
        let mut bytes = 0;
        for id in delivered {
            bytes += st.deliver(id, lane);
        }
        let l = st.lanes.get_mut(&lane).expect("looked up above");
        l.in_flight = l.in_flight.saturating_sub(bytes);
        l.round_bytes += bytes;
        let elapsed = now - l.round_start;
        let rtt = l.rtt.map_or(FIRST_RTT, |(rtt, _)| rtt);
        if elapsed >= rtt {
            let per_round = l.round_bytes as f64 * rtt.as_secs_f64() / elapsed.as_secs_f64();
            let piece = per_round as usize / PIECES_PER_ROUND;
            l.piece = piece.clamp(MIN_PIECE, MAX_CHUNK_LEN);
            l.round_start = now;
            l.round_bytes = 0;
        }
        st.link.acknowledged(newest, bytes, now);
        // Large transfers may have waited for this.
        st.wake(1);
    }

    /// Waits for the next frames to write on `lane` and adds them to `out`. Returns false once the
    /// carrier is closed. Cancel safe.
    pub async fn next(&self, lane: u32, out: &mut Vec<Frame>) -> bool {
        loop {
            let now = Instant::now();
            let (wake, deadline) = {
                let mut st = self.lock();
                if !st.lanes.contains_key(&lane) {
                    return false;
                }
                st.fill(lane, now, self.fair, out);
                if !out.is_empty() {
                    st.wake(1);
                    return true;
                }
                let deadline = st.deadline(lane, now);
                let l = st.lanes.get_mut(&lane).expect("checked above");
                l.idle = true;
                (l.wake.clone(), deadline)
            };
            match deadline {
                Some(at) => {
                    let _ = tokio::time::timeout_at(at, wake.notified()).await;
                }
                None => wake.notified().await,
            }
            if let Some(l) = self.lock().lanes.get_mut(&lane) {
                l.idle = false;
            }
        }
    }

    /// Adds a stream. `open` is sent ahead of it on every carrier it uses.
    pub fn stream(self: &Arc<Self>, id: u32, limit: u64, open: Option<Frame>) -> SendHalf {
        let mut st = self.lock();
        let changed = Arc::<Notify>::default();
        let eager = open.is_some();
        st.streams.insert(
            id,
            OutStream {
                queue: ByteQueue::default(),
                limit,
                open: open.map(|frame| (frame, Vec::new())),
                finished: false,
                in_flight: 0,
                closed: false,
                recent: 0,
                last_sent: Instant::now(),
                scheduled: false,
                changed: changed.clone(),
            },
        );
        if eager {
            st.schedule(id);
        }
        SendHalf {
            outbox: self.clone(),
            id,
            changed,
        }
    }
}

impl State {
    /// Wakes up to `n` waiting carriers, best first.
    fn wake(&mut self, n: usize) {
        let now = Instant::now();
        for _ in 0..n {
            let best = self
                .lanes
                .values_mut()
                .filter(|l| l.idle)
                .min_by_key(|l| (l.is_late(now), l.in_flight, l.acked));
            let Some(l) = best else { return };
            l.idle = false;
            l.wake.notify_one();
        }
    }

    /// Bytes on the way, except on late carriers, where they no longer occupy the link.
    fn occupied(&self, now: Instant) -> usize {
        let lanes = self.lanes.values().filter(|l| !l.is_late(now));
        lanes.map(|l| l.in_flight).sum()
    }

    /// Marks an item as arrived over `lane`, and returns the bytes that left that carrier.
    fn deliver(&mut self, id: u64, lane: u32) -> usize {
        // Another copy may have been first. The carrier still delivered this one, but how large
        // it was is forgotten, which only makes the estimates a little low.
        let Some(item) = self.items.remove(&id) else {
            return 0;
        };
        let size = HEADER_LEN + item.frame.payload.len();
        for other in item.lanes.iter().filter(|l| **l != lane) {
            if let Some(l) = self.lanes.get_mut(other) {
                l.in_flight = l.in_flight.saturating_sub(size);
            }
        }
        if item.eager && item.lanes.first() != Some(&lane) {
            self.rescued += 1;
        }
        self.forget_bytes(&item.frame);
        if let Some(stream) = self.streams.get_mut(&item.frame.stream_id) {
            match item.frame.frame_type {
                FrameType::Open | FrameType::ExpressReq => stream.open = None,
                FrameType::Data | FrameType::Fin => stream.in_flight -= 1,
                _ => {}
            }
            stream.changed.notify_waiters();
        }
        size
    }

    fn lose_lane(&mut self, lane: u32) {
        let Some(gone) = self.lanes.remove(&lane) else {
            return;
        };
        for (id, _) in gone.sent {
            if let Some(item) = self.items.get_mut(&id) {
                item.lanes.retain(|l| *l != lane);
                if item.lanes.is_empty() {
                    self.lost.push_back(id);
                }
            }
        }
        gone.wake.notify_one();
        self.wake(2);
    }

    /// Puts a stream in line if it has something to send.
    fn schedule(&mut self, id: u32) {
        let Some(stream) = self.streams.get_mut(&id) else {
            return;
        };
        if !stream.scheduled {
            stream.scheduled = true;
            let level = stream.level();
            self.ready[level].push_back(id);
        }
        self.wake(1);
    }

    /// When a waiting carrier should look again though nothing woke it.
    fn deadline(&self, lane: u32, now: Instant) -> Option<Instant> {
        let late = self
            .lanes
            .iter()
            .filter(|(other, l)| **other != lane && l.copied < l.sent.len())
            .map(|(_, l)| l.late_from(l.sent[l.copied].1, self.link.newest_acked))
            .min();
        // What is late already did not suit this carrier. Leave it to the others for a moment.
        let late = late.map(|at| at.max(now + ACK_DELAY));
        let this = &self.lanes[&lane];
        let late = late.filter(|_| !this.stalled);
        [late, this.report_at].into_iter().flatten().min()
    }

    /// Records that a counted frame goes out on `lane`, and adds it to `out`.
    fn put(&mut self, lane: u32, id: u64, now: Instant, out: &mut Vec<Frame>) {
        let item = self.items.get_mut(&id).expect("items are looked up first");
        let sid = item.frame.stream_id;
        let needs_open = matches!(item.frame.frame_type, FrameType::Data | FrameType::Fin);
        item.lanes.push(lane);
        item.copies += 1;
        let frame = item.frame.clone();
        if needs_open {
            self.put_open(lane, sid, now, out);
        } else if opens_stream(frame.frame_type) {
            if let Some((_, lanes)) = self.streams.get_mut(&sid).and_then(|s| s.open.as_mut()) {
                if !lanes.contains(&lane) {
                    lanes.push(lane);
                }
            }
        }
        self.track(lane, id, &frame, now);
        out.push(frame);
    }

    fn track(&mut self, lane: u32, id: u64, frame: &Frame, now: Instant) {
        let l = self.lanes.get_mut(&lane).expect("the caller's carrier");
        l.sent.push_back((id, now));
        l.in_flight += HEADER_LEN + frame.payload.len();
    }

    /// Sends the request to open `sid` on `lane`, unless it went there before or has arrived.
    fn put_open(&mut self, lane: u32, sid: u32, now: Instant, out: &mut Vec<Frame>) {
        let Some((frame, lanes)) = self.streams.get_mut(&sid).and_then(|s| s.open.as_mut()) else {
            return;
        };
        if lanes.contains(&lane) {
            return;
        }
        lanes.push(lane);
        let frame = frame.clone();
        let id = self.add(frame, false);
        self.put(lane, id, now, out);
    }

    fn add(&mut self, frame: Frame, eager: bool) -> u64 {
        let id = self.next_item;
        self.next_item += 1;
        let item = Item {
            frame,
            lanes: Vec::new(),
            copies: 0,
            eager,
        };
        self.items.insert(id, item);
        id
    }

    /// Whether an item is still worth sending. If not, it is forgotten.
    fn is_wanted(&mut self, id: u64) -> bool {
        let Some(item) = self.items.get(&id) else {
            return false;
        };
        let of_stream = matches!(
            item.frame.frame_type,
            FrameType::Data | FrameType::Fin | FrameType::Open | FrameType::ExpressReq
        );
        if !of_stream || self.streams.contains_key(&item.frame.stream_id) {
            return true;
        }
        let item = self.items.remove(&id).expect("just found");
        self.forget_bytes(&item.frame);
        false
    }

    fn forget_bytes(&mut self, frame: &Frame) {
        if frame.frame_type == FrameType::Data {
            self.memory -= frame.payload.len();
        }
    }

    fn fill(&mut self, lane: u32, now: Instant, fair: bool, out: &mut Vec<Frame>) {
        let this = self.lanes.get_mut(&lane).expect("checked by the caller");
        out.extend(this.direct.drain(..));
        let budget = this.piece;
        if this.report_at.is_some_and(|at| at <= now) {
            out.push(Frame::ack(lane, this.received));
            this.unreported_bytes = 0;
            this.report_at = None;
        }
        if this.is_late(now) && self.lanes.values().any(|l| !l.is_late(now)) {
            // Anything put here would wait behind what is stuck already.
            return;
        }
        while let Some(frame) = self.control.pop_front() {
            let id = self.add(frame, false);
            self.put(lane, id, now, out);
        }
        let mut size = 0;
        while size < budget {
            let Some(id) = self.pick(lane, now, fair, (budget - size).max(MIN_PIECE)) else {
                break;
            };
            let before = out.len();
            self.put(lane, id, now, out);
            size += out[before..]
                .iter()
                .map(|f| HEADER_LEN + f.payload.len())
                .sum::<usize>();
        }
    }

    /// The most useful item to send on `lane` now, of about `max` bytes if it is new.
    fn pick(&mut self, lane: u32, now: Instant, fair: bool, max: usize) -> Option<u64> {
        while let Some(id) = self.lost.pop_front() {
            if self.is_wanted(id) {
                return Some(id);
            }
        }
        for level in 0..self.ready.len() {
            if level == PAGE_LEVELS {
                for _ in 0..self.eager.len() {
                    let id = self.eager.pop_front().expect("within its length");
                    if !self.is_wanted(id) {
                        continue;
                    }
                    if self.items[&id].lanes.contains(&lane) {
                        self.eager.push_back(id);
                    } else {
                        return Some(id);
                    }
                }
                // Pages do not wait for a lost packet behind a download.
                if let Some(id) = self.late_page_piece(lane, now) {
                    return Some(id);
                }
            }
            if level >= PAGE_LEVELS && self.occupied(now) >= self.link.bulk_limit() {
                self.link.round_full = true;
                return None;
            }
            if let Some(id) = self.new_piece(level, now, fair, max) {
                return Some(id);
            }
        }
        self.late_piece(lane, now)
    }

    fn new_piece(&mut self, level: usize, now: Instant, fair: bool, max: usize) -> Option<u64> {
        while let Some(sid) = self.ready[level].pop_front() {
            let Some(stream) = self.streams.get_mut(&sid) else {
                continue;
            };
            stream.scheduled = false;
            let offset = stream.queue.start();
            let size = if level < PAGE_LEVELS && !fair {
                PAGE_PIECE.min(max)
            } else {
                max
            };
            let (frame, eager) = if let Some(chunk) = stream.queue.take(size) {
                let len = chunk.len() as u64;
                stream.recent += if fair { 0 } else { len };
                (Frame::data(sid, offset, chunk), offset < EAGER_BYTES)
            } else if stream.finished {
                stream.finished = false;
                (Frame::fin(sid, offset), offset < EAGER_BYTES)
            } else if let Some((frame, lanes)) = &mut stream.open {
                // Nothing to send yet, but the destination can be reached meanwhile.
                if !lanes.is_empty() {
                    continue;
                }
                let frame = frame.clone();
                let small = frame.payload.len() as u64 <= EAGER_BYTES;
                let id = self.add(frame, small);
                if small {
                    self.eager.push_back(id);
                }
                return Some(id);
            } else {
                continue;
            };
            stream.in_flight += 1;
            stream.last_sent = now;
            stream.changed.notify_waiters();
            if stream.has_work() {
                stream.scheduled = true;
                let next = stream.level();
                // Small replies arrive sooner one after the other than all at once, and what a
                // page asked for first matters most.
                if next == level && level < PAGE_LEVELS && !fair {
                    self.ready[next].push_front(sid);
                } else {
                    self.ready[next].push_back(sid);
                }
            }
            let id = self.add(frame, eager);
            if eager {
                self.eager.push_back(id);
            }
            return Some(id);
        }
        None
    }

    /// Whether an item is part of a page, or says something about a stream or carrier.
    fn is_urgent(&self, item: &Item) -> bool {
        let known = self.streams.contains_key(&item.frame.stream_id);
        match item.frame.frame_type {
            FrameType::Data | FrameType::Fin => {
                known && item.frame.offset < LEVELS[PAGE_LEVELS - 1]
            }
            FrameType::Open | FrameType::ExpressReq => known,
            _ => true,
        }
    }

    /// An urgent late item that was sent only once, or only on carriers that went silent.
    fn late_page_piece(&self, lane: u32, now: Instant) -> Option<u64> {
        // In a long queue everything looks late, and a copy would only make it longer.
        let queued = self.occupied(now) > self.link.bulk_limit() * 5 / 4;
        if self.lanes[&lane].stalled || queued {
            return None;
        }
        for (other, l) in &self.lanes {
            if *other == lane || !l.is_late(now) {
                continue;
            }
            for (id, sent) in l.sent.iter().take(PAGE_SCAN) {
                if l.late_from(*sent, self.link.newest_acked) > now {
                    break;
                }
                let silent = |l: &u32| self.lanes.get(l).is_none_or(|l| l.stalled);
                let page = self.items.get(id).is_some_and(|item| {
                    (item.copies == 1 || item.lanes.iter().all(silent))
                        && !item.lanes.contains(&lane)
                        && self.is_urgent(item)
                });
                if page {
                    return Some(*id);
                }
            }
        }
        None
    }

    /// The oldest late piece on another carrier. It is probably being resent there, which takes
    /// a round trip or more, so with nothing better to do this carrier may beat it.
    fn late_piece(&mut self, lane: u32, now: Instant) -> Option<u64> {
        if self.lanes[&lane].stalled {
            return None;
        }
        let mut late: Vec<_> = self
            .lanes
            .iter()
            .filter(|(other, l)| **other != lane && l.copied < l.sent.len())
            .map(|(other, l)| {
                (
                    l.late_from(l.sent[l.copied].1, self.link.newest_acked),
                    *other,
                )
            })
            .filter(|(late_at, _)| *late_at <= now)
            .collect();
        late.sort_unstable();
        for (_, from) in late {
            while let Some(&(id, sent)) = self.lanes[&from].sent.get(self.lanes[&from].copied) {
                if self.lanes[&from].late_from(sent, self.link.newest_acked) > now {
                    break;
                }
                let wanted = self.is_wanted(id);
                if wanted && self.items[&id].lanes.contains(&lane) {
                    break;
                }
                self.lanes.get_mut(&from).expect("listed above").copied += 1;
                if wanted && self.may_copy(id, now) {
                    return Some(id);
                }
            }
        }
        None
    }

    /// Whether another copy helps: after a few, only if every carrier with one is late.
    fn may_copy(&self, id: u64, now: Instant) -> bool {
        let item = &self.items[&id];
        item.copies < MAX_COPIES
            || item
                .lanes
                .iter()
                .all(|l| self.lanes.get(l).is_none_or(|l| l.is_late(now)))
    }
}

/// The sending direction of one stream. Dropping it forgets the stream.
pub struct SendHalf {
    outbox: Arc<Outbox>,
    id: u32,
    changed: Arc<Notify>,
}

impl SendHalf {
    /// Waits until `done` holds for the stream, or it is closed.
    async fn wait_until(&self, mut done: impl FnMut(&OutStream) -> bool) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            match self.outbox.lock().streams.get(&self.id) {
                Some(stream) if !done(stream) => {}
                _ => return,
            }
            changed.await;
        }
    }

    /// Waits until a chunk of up to [`MAX_CHUNK_LEN`] may be written, or the stream is over.
    /// Wait for it before reading data to send, so that a paused stream does not stop its caller.
    pub async fn ready(&self) {
        loop {
            self.wait_until(|s| s.queue.end() < s.limit && s.queue.len() < MAX_QUEUED)
                .await;
            let full = {
                let st = self.outbox.lock();
                st.memory >= self.outbox.max_memory && st.streams.contains_key(&self.id)
            };
            if !full {
                return;
            }
            // Another stream's acknowledgement frees memory, which does not wake this one.
            tokio::time::sleep(MEMORY_POLL).await;
        }
    }

    /// Adds bytes to the stream. Call [`ready`](Self::ready) first.
    pub fn write(&self, bytes: Bytes) -> Result<()> {
        let mut st = self.outbox.lock();
        let st = &mut *st;
        let stream = st
            .streams
            .get_mut(&self.id)
            .filter(|s| !s.finished && !s.closed)
            .ok_or_else(|| anyhow!("stream {} is closed", self.id))?;
        if bytes.is_empty() {
            return Ok(());
        }
        if stream.queue.len() == 0 && stream.last_sent.elapsed() >= QUIET {
            stream.recent = 0;
        }
        st.memory += bytes.len();
        stream.queue.push(bytes);
        st.schedule(self.id);
        Ok(())
    }

    /// Ends this direction after the bytes written so far.
    pub fn finish(&self) {
        let mut st = self.outbox.lock();
        if let Some(stream) = st.streams.get_mut(&self.id) {
            if !stream.closed {
                stream.finished = true;
                stream.closed = true;
                st.schedule(self.id);
            }
        }
    }

    /// Lets the stream send up to `limit`.
    pub fn allow(&self, limit: u64) {
        if let Some(stream) = self.outbox.lock().streams.get_mut(&self.id) {
            stream.limit = stream.limit.max(limit);
        }
        self.changed.notify_waiters();
    }

    /// Waits until the other end has everything written so far.
    pub async fn drained(&self) {
        self.wait_until(|s| !s.has_work() && s.in_flight == 0).await;
    }

    /// Waits until the other end has everything including the end of the stream.
    pub async fn finished(&self) {
        self.wait_until(|s| s.closed && !s.has_work() && s.in_flight == 0)
            .await;
    }

    /// Ends the stream now, releasing its memory and anyone waiting on it.
    pub fn close(&self) {
        let mut st = self.outbox.lock();
        if let Some(stream) = st.streams.remove(&self.id) {
            st.memory -= stream.queue.len();
        }
        drop(st);
        self.changed.notify_waiters();
    }
}

impl Drop for SendHalf {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flow::{Received, RecvHalf};

    const LINK: Duration = Duration::from_millis(300);

    /// Two ends joined by carriers that each take `LINK` one way.
    struct Pair {
        near: Arc<Outbox>,
        far: Arc<Outbox>,
        recv: Arc<RecvHalf>,
        opens: Arc<Mutex<usize>>,
        copies: Arc<Mutex<usize>>,
    }

    impl Pair {
        fn new() -> Self {
            Self {
                near: Outbox::new(1 << 24, true),
                far: Outbox::new(1 << 24, true),
                recv: Arc::new(RecvHalf::new(1 << 24)),
                opens: Arc::default(),
                copies: Arc::default(),
            }
        }

        /// Adds a carrier that sends `rate` bytes a second. It works until `frozen_at`, and then
        /// swallows everything.
        fn lane(&self, lane: u32, rate: f64, frozen_at: Option<Instant>) {
            self.near.open_lane(lane);
            self.far.open_lane(lane);
            self.pump(lane, rate, frozen_at, true);
            self.pump(lane, rate, frozen_at, false);
        }

        fn pump(&self, lane: u32, rate: f64, frozen_at: Option<Instant>, forward: bool) {
            let (from, to) = if forward {
                (self.near.clone(), self.far.clone())
            } else {
                (self.far.clone(), self.near.clone())
            };
            let (recv, opens, copies) =
                (self.recv.clone(), self.opens.clone(), self.copies.clone());
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(Instant, Frame)>();
            tokio::spawn(async move {
                let mut out = Vec::new();
                while from.next(lane, &mut out).await {
                    for frame in out.drain(..) {
                        let bytes = HEADER_LEN + frame.payload.len();
                        tokio::time::sleep(Duration::from_secs_f64(bytes as f64 / rate)).await;
                        let _ = tx.send((Instant::now() + LINK, frame));
                    }
                }
            });
            tokio::spawn(async move {
                let mut opened = false;
                while let Some((at, frame)) = rx.recv().await {
                    tokio::time::sleep_until(at).await;
                    if frozen_at.is_some_and(|f| Instant::now() >= f) {
                        std::future::pending::<()>().await;
                    }
                    to.count_received(lane, &frame);
                    match frame.frame_type {
                        FrameType::Ack => to.acknowledge(frame.stream_id, frame.offset),
                        FrameType::LaneClosed => to.lane_closed(frame.stream_id, frame.offset),
                        FrameType::Open => {
                            opened = true;
                            *opens.lock().unwrap() += 1;
                        }
                        FrameType::Data => {
                            assert!(opened || *opens.lock().unwrap() > 0, "data before OPEN");
                            *copies.lock().unwrap() += frame.payload.len();
                            recv.data(frame.offset, frame.payload).unwrap();
                        }
                        FrameType::Fin => recv.fin(frame.offset).unwrap(),
                        _ => {}
                    }
                }
            });
        }

        async fn receive(&self) -> Vec<u8> {
            let mut got = Vec::new();
            while let Some(Received::Data(bytes)) = self.recv.next().await {
                got.extend_from_slice(&bytes);
            }
            got
        }
    }

    fn body(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    async fn write(send: &SendHalf, bytes: &[u8]) {
        for chunk in bytes.chunks(10_000) {
            send.ready().await;
            send.write(Bytes::copy_from_slice(chunk)).unwrap();
        }
        send.finish();
    }

    #[tokio::test(start_paused = true)]
    async fn one_stream_uses_all_carriers_and_arrives_in_order() {
        let pair = Pair::new();
        for lane in 0..8 {
            pair.lane(lane, 20_000.0, None);
        }
        let started = Instant::now();
        let send = pair.near.stream(1, 1 << 24, Some(Frame::open(1, "a", 443)));
        let sent = body(1_000_000);
        let (got, ()) = tokio::join!(pair.receive(), write(&send, &sent));
        assert!(got == sent, "bytes were lost, repeated or reordered");
        // 50 s over one carrier.
        let took = started.elapsed();
        assert!(took < Duration::from_secs(9), "{took:?}");
        let copies = *pair.copies.lock().unwrap() - sent.len();
        assert!(
            copies <= 2 * EAGER_BYTES as usize,
            "{copies} bytes repeated"
        );
        send.finished().await;
        let st = pair.near.lock();
        assert_eq!((st.memory, st.items.len()), (0, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn frozen_carriers_cost_a_round_trip_not_the_stream() {
        let pair = Pair::new();
        let started = Instant::now();
        for lane in 0..8 {
            let frozen = (lane < 6).then(|| started + Duration::from_secs(3));
            pair.lane(lane, 50_000.0, frozen);
        }
        let send = pair.near.stream(1, 1 << 24, Some(Frame::open(1, "a", 443)));
        let sent = body(1_000_000);
        let near = pair.near.clone();
        let dying = async {
            tokio::time::sleep(Duration::from_secs(8)).await;
            (0..3).for_each(|lane| near.close_lane(lane));
        };
        let (got, (), ()) = tokio::join!(pair.receive(), write(&send, &sent), dying);
        assert!(got == sent, "bytes were lost, repeated or reordered");
        send.finished().await;
        assert!(started.elapsed() < Duration::from_secs(15));
        let st = pair.near.lock();
        assert_eq!((st.memory, st.items.len()), (0, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn first_message_arrives_on_time_though_its_carrier_froze() {
        let pair = Pair::new();
        let started = Instant::now();
        // Whichever is asked first, one of the two is frozen from the start.
        pair.lane(0, 1e6, Some(started));
        pair.lane(1, 1e6, None);
        let send = pair.near.stream(1, 1 << 20, Some(Frame::open(1, "a", 443)));
        send.write(body(1500).into()).unwrap();
        assert!(pair.recv.next().await.is_some());
        assert!(started.elapsed() < Duration::from_millis(350));
    }

    #[tokio::test(start_paused = true)]
    async fn page_overtakes_a_download() {
        let outbox = Outbox::new(1 << 24, true);
        outbox.open_lane(0);
        let download = outbox.stream(1, 1 << 24, None);
        download.write(body(200_000).into()).unwrap();
        let mut out = Vec::new();
        for _ in 0..10 {
            outbox.next(0, &mut out).await;
        }
        let page = outbox.stream(2, 1 << 24, None);
        page.write(body(1000).into()).unwrap();
        out.clear();
        outbox.next(0, &mut out).await;
        assert_eq!(out[0].stream_id, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn sender_waits_for_room() {
        let outbox = Outbox::new(1 << 20, true);
        let send = outbox.stream(1, 1000, None);
        let ready = || tokio::time::timeout(Duration::from_millis(200), send.ready());
        send.write(body(1000).into()).unwrap();
        assert!(ready().await.is_err(), "beyond the limit");
        send.allow(1 << 30);
        assert!(ready().await.is_ok());
        send.write(body(MAX_QUEUED).into()).unwrap();
        assert!(ready().await.is_err(), "too much waiting for a carrier");
        let hog = outbox.stream(2, 1 << 30, None);
        hog.write(body(1 << 20).into()).unwrap();
        let other = outbox.stream(3, 1 << 30, None);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), other.ready())
                .await
                .is_err(),
            "too much memory in use"
        );
        drop(hog);
        other.ready().await;
        send.close();
        assert!(ready().await.is_ok());
        assert!(send.write(Bytes::from_static(b"x")).is_err());
    }
}
