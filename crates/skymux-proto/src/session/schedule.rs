//! Which piece goes out next on a carrier.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use smallvec::SmallVec;
use tokio::sync::Notify;
use tokio::time::Instant;

use super::lane::{Lane, Sent, MIN_PIECE};
use super::lanes::Lanes;
use super::link::{Link, FIRST_WINDOW, START_PIECE};
use super::networks::{other, Choice, Networks, View};
use crate::flow::ByteQueue;
use crate::frame::{Arrived, Frame, FrameType, Network, HEADER_LEN};
use crate::slots::{Key, Slots};
use crate::tuning::{Changes, Tuning};

/// Pieces of padding that are enough to tell a slow link by, 42 KB in all.
pub(super) const PROBE_PIECES: usize = 14;
/// Streams that sent less than each of these go ahead of those that sent more.
const LEVELS: [u64; 4] = [5 * 1024, 64 * 1024, 256 * 1024, 1024 * 1024];
/// Levels that belong to pages rather than large transfers.
pub(super) const PAGE_LEVELS: usize = 3;
/// Where background streams wait, behind everything else.
const BACKGROUND: usize = LEVELS.len() + 1;
/// Background streams wait this many round trips after a page last did something, because the page
/// may be about to ask for more.
const HOLD_ROUNDS: u32 = 2;
const MIN_HOLD: Duration = Duration::from_millis(300);
const MAX_HOLD: Duration = Duration::from_secs(3);
/// Someone who reads for an hour must not stop a backup for an hour, and servers give up on
/// connections that are silent for long.
const HELD_FOR: Duration = Duration::from_secs(20);
const THEN_FREE_FOR: Duration = Duration::from_secs(5);
/// The first bytes of a stream are sent on two carriers at once: a TLS hello, or its answer.
pub(super) const EAGER_BYTES: u64 = 4 * 1024;
/// Pieces of a page stay small on a fast link too. An idle connection sends only about 14 KB in
/// its first round trip, so a reply arrives soonest when every carrier takes a little of it.
const PAGE_PIECE: usize = 8 * 1024;
/// Levels that hold the start of a reply, which is all of it for most replies.
const START_LEVELS: usize = 2;

/// Carriers that something was sent on, almost always one or two.
type LaneSet = SmallVec<[u32; 4]>;

pub(super) struct Item {
    pub(super) frame: Frame,
    /// The stream it is a part of. `None` for frames that matter even without one.
    pub(super) stream: Option<Key>,
    /// Carriers it was sent on that are still open.
    pub(super) lanes: LaneSet,
    /// Worth sending twice at once.
    pub(super) eager: bool,
}

/// A request to open a stream, and the carriers it is on.
pub(super) struct Opening {
    pub(super) frame: Frame,
    pub(super) lanes: LaneSet,
}

/// What a stream is for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    /// A page while it has sent little, and a large transfer after that.
    Ordinary,
    /// Always part of a page, however much it sends.
    Page,
    /// Nobody is waiting for it.
    Background,
}

pub(super) struct OutStream {
    pub(super) id: u32,
    /// Bytes not sent yet.
    pub(super) queue: ByteQueue,
    pub(super) limit: u64,
    /// Until it is acknowledged. No other frame of the stream may reach the other end before it.
    /// Boxed because a stream needs it for its first round trip only.
    pub(super) open: Option<Box<Opening>>,
    pub(super) finished: bool,
    /// Frames sent and not acknowledged.
    pub(super) in_flight: usize,
    pub(super) closed: bool,
    /// Bytes sent since the stream was last quiet.
    pub(super) recent: u64,
    pub(super) kind: Kind,
    pub(super) last_sent: Instant,
    pub(super) scheduled: bool,
    pub(super) changed: Arc<Notify>,
}

impl OutStream {
    pub(super) fn has_work(&self) -> bool {
        self.queue.len() > 0 || self.finished
    }

    pub(super) fn level(&self) -> usize {
        let last = match self.kind {
            Kind::Background => return BACKGROUND,
            Kind::Page => PAGE_LEVELS - 1,
            Kind::Ordinary => LEVELS.len(),
        };
        let level = LEVELS.iter().position(|limit| self.recent < *limit);
        level.map_or(last, |level| level.min(last))
    }
}

pub(super) struct State {
    /// Zero on the clock that acknowledgements tell the other end.
    pub(super) started: Instant,
    pub(super) lanes: Lanes,
    pub(super) streams: Slots<OutStream>,
    pub(super) items: Slots<Item>,
    pub(super) control: VecDeque<Frame>,
    /// Items that no open carrier holds any more.
    pub(super) lost: VecDeque<Key>,
    /// Items waiting for their second carrier.
    pub(super) eager: VecDeque<Key>,
    /// Streams with something to send, by how much they sent lately.
    pub(super) ready: [VecDeque<Key>; BACKGROUND + 1],
    /// When a page last opened a stream or sent something.
    pub(super) page_at: Option<Instant>,
    /// Since when background streams have been held back.
    pub(super) held_since: Option<Instant>,
    pub(super) networks: Networks,
    /// Bytes waiting or not acknowledged.
    pub(super) memory: usize,
    pub(super) rescued: u64,
    /// How often a call began or ended. Odd while one is on.
    pub(super) call_changes: u64,
    /// How often the numbers of the sender changed, and what they are.
    pub(super) tuned: (u64, Changes),
}

impl State {
    /// Until when background streams wait for pages. `None` if they need not.
    fn held_until(&mut self, now: Instant) -> Option<Instant> {
        let rtt = self.main_link().min_rtt();
        let hold = (rtt * HOLD_ROUNDS).clamp(MIN_HOLD, MAX_HOLD);
        let until = self.page_at.map(|at| at + hold).filter(|at| *at > now);
        let Some(until) = until else {
            self.held_since = None;
            return None;
        };
        let since = *self.held_since.get_or_insert(now);
        let free_at = since + HELD_FOR;
        if now < free_at {
            return Some(until.min(free_at));
        }
        if now >= free_at + THEN_FREE_FOR {
            self.held_since = Some(now);
            return Some(until);
        }
        None
    }

    /// Wakes up to `n` waiting carriers of each network, best first.
    pub(super) fn wake(&mut self, n: usize) {
        if !self.lanes.iter().any(|l| l.idle) {
            return;
        }
        self.wake_on(Network::Main, n);
        self.wake_on(Network::Extra, n);
    }

    fn wake_on(&mut self, network: Network, n: usize) {
        let now = Instant::now();
        for _ in 0..n {
            let best = self
                .lanes
                .iter_mut()
                .filter(|l| l.idle && l.network == network)
                .min_by_key(|l| (l.is_late(now), l.in_flight, l.acked));
            let Some(l) = best else { return };
            l.idle = false;
            l.wake.notify_one();
        }
    }

    fn view(&self, here: Network, now: Instant) -> View<'_> {
        View {
            networks: &self.networks,
            lanes: &self.lanes,
            here,
            now,
        }
    }

    /// Where calls go.
    pub(super) fn main_link(&mut self) -> &mut Link {
        &mut self.networks.get_mut(Network::Main).link
    }

    pub(super) fn tell_of_call(&mut self) {
        self.control.push_back(Frame::call(self.call_changes));
        self.wake(1);
    }

    pub(super) fn apply_tuning(&mut self) {
        let tuning = Tuning::from(&self.tuned.1);
        for network in [Network::Main, Network::Extra] {
            self.networks.get_mut(network).link.set_tuning(tuning);
        }
    }

    pub(super) fn tell_of_tuning(&mut self) {
        let (count, changes) = &self.tuned;
        self.control.push_back(Frame::tune(*count, changes));
        self.wake(1);
    }

    pub(super) fn start_probe(&mut self, network: Network) {
        let state = self.networks.get_mut(network);
        state.probes -= 1;
        state.link.probed();
        state.padding = PROBE_PIECES;
        self.wake_on(network, PROBE_PIECES);
    }

    /// Sends padding once more if everything arrived and the speed of the link is still unknown.
    pub(super) fn probe_again(&mut self, network: Network) {
        let state = self.networks.get(network);
        let idle = self.items.is_empty() && self.streams.is_empty() && state.padding == 0;
        if idle && state.probes > 0 && !state.link.measured {
            self.start_probe(network);
        }
    }

    /// Marks an item as arrived over `lane`, and returns the bytes that left that carrier.
    pub(super) fn deliver(&mut self, id: Key, lane: u32) -> usize {
        // Another copy may have been first. The carrier still delivered this one, but how large
        // it was is forgotten, which only makes the estimates a little low.
        let Some(item) = self.items.remove(id) else {
            return 0;
        };
        let size = HEADER_LEN + item.frame.payload.len();
        let others = item.lanes.iter().filter(|l| **l != lane);
        self.off_the_books(others, size);
        if item.eager && item.lanes.first() != Some(&lane) {
            self.rescued += 1;
        }
        self.forget_bytes(&item.frame);
        if let Some(stream) = item.stream.and_then(|key| self.streams.get_mut(key)) {
            match item.frame.frame_type {
                FrameType::Open | FrameType::ExpressReq => stream.open = None,
                FrameType::Data | FrameType::Fin => stream.in_flight -= 1,
                _ => {}
            }
            stream.changed.notify_waiters();
        }
        size
    }

    /// Stops counting a forgotten item as on its way. Its acknowledgement no longer tells its size.
    fn off_the_books<'a>(&mut self, lanes: impl Iterator<Item = &'a u32>, size: usize) {
        for lane in lanes {
            if let Some(l) = self.lanes.get_mut(*lane) {
                l.in_flight = l.in_flight.saturating_sub(size);
            }
        }
    }

    pub(super) fn lose_lane(&mut self, lane: u32) {
        let Some(gone) = self.lanes.remove(lane) else {
            return;
        };
        for Sent { id, .. } in gone.sent {
            if let Some(item) = self.items.get_mut(id) {
                item.lanes.retain(|l| *l != lane);
                if item.lanes.is_empty() {
                    self.lost.push_back(id);
                }
            }
        }
        gone.wake.notify_one();
        if self.networks.get(gone.network).reporter == Some(lane) {
            self.choose_reporter(gone.network, Instant::now());
        }
        self.count_crowded(gone.network);
        self.wake(2);
    }

    /// Works out again whether most connections of a network compete with others for room.
    pub(super) fn count_crowded(&mut self, network: Network) {
        let here = self.lanes.iter().filter(|l| l.network == network);
        let compete = here.filter(|l| l.crowded).count();
        let most = compete * 2 > self.lanes.count(network);
        let share = &mut self.networks.get_mut(network).link.share;
        share.set_crowded(most);
    }

    /// Puts a stream in line if it has something to send.
    pub(super) fn schedule(&mut self, key: Key) {
        let Some(stream) = self.streams.get_mut(key) else {
            return;
        };
        if !stream.scheduled {
            stream.scheduled = true;
            let level = stream.level();
            self.ready[level].push_back(key);
        }
        self.wake(1);
    }

    /// When a waiting carrier should look again though nothing woke it.
    pub(super) fn deadline(&mut self, lane: u32, now: Instant) -> Option<Instant> {
        let this = self.lanes.get(lane)?;
        let state = self.networks.get_mut(this.network);
        if state.report_at.is_some() && state.reporter.is_none() && this.heard_lately(now) {
            // All were busy when something arrived.
            state.reporter = Some(lane);
        }
        let held = if self.ready[BACKGROUND].is_empty() {
            None
        } else {
            self.held_until(now)
        };
        // What a late carrier holds no longer counts against the limits.
        let waiting = self.ready.iter().any(|streams| !streams.is_empty());
        let here = self.lanes.get(lane)?.network;
        let late = self.lanes.iter().filter(|l| waiting || l.network != here);
        let late = late.filter_map(|l| l.late_at).filter(|at| *at > now).min();
        let others = self.lanes.iter().filter(|l| l.id != lane);
        let silent = others.filter_map(|l| l.silent_at);
        let silent = silent.filter(|at| *at > now).min();
        let state = self.networks.get(here);
        let link = &state.link;
        let paced = link.next_piece_at().filter(|at| waiting && *at > now);
        [
            held,
            paced,
            late,
            silent,
            state.report_at.filter(|_| state.reporter == Some(lane)),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Records that a counted frame goes out on `lane`, and adds it to `out`.
    pub(super) fn put(&mut self, lane: u32, id: Key, now: Instant, out: &mut Vec<Frame>) {
        let item = self.items.get_mut(id).expect("items are looked up first");
        let stream = item.stream;
        item.lanes.push(lane);
        let frame = item.frame.clone();
        if let Some(key) = stream {
            if matches!(frame.frame_type, FrameType::Data | FrameType::Fin) {
                self.put_open(lane, key, now, out);
            } else if let Some(open) = self.streams.get_mut(key).and_then(|s| s.open.as_mut()) {
                if !open.lanes.contains(&lane) {
                    open.lanes.push(lane);
                }
            }
        }
        let bytes = HEADER_LEN + frame.payload.len();
        let l = self.lanes.get_mut(lane).expect("the caller's carrier");
        let link = &mut self.networks.get_mut(l.network).link;
        l.sending(id, bytes, link.sending(now), now);
        out.push(frame);
    }

    /// Sends the request to open a stream on `lane`, unless it went there before or has arrived.
    pub(super) fn put_open(&mut self, lane: u32, key: Key, now: Instant, out: &mut Vec<Frame>) {
        let Some(open) = self.streams.get_mut(key).and_then(|s| s.open.as_mut()) else {
            return;
        };
        if open.lanes.contains(&lane) {
            return;
        }
        open.lanes.push(lane);
        let frame = open.frame.clone();
        let id = self.add(frame, Some(key), false);
        self.put(lane, id, now, out);
    }

    pub(super) fn add(&mut self, frame: Frame, stream: Option<Key>, eager: bool) -> Key {
        self.items.insert(Item {
            frame,
            stream,
            lanes: LaneSet::new(),
            eager,
        })
    }

    /// Whether an item is still worth sending. If not, it is forgotten.
    pub(super) fn is_wanted(&mut self, id: Key) -> bool {
        let Some(item) = self.items.get(id) else {
            return false;
        };
        if item.stream.is_none_or(|key| self.streams.contains(key)) {
            return true;
        }
        let item = self.items.remove(id).expect("just found");
        self.off_the_books(item.lanes.iter(), HEADER_LEN + item.frame.payload.len());
        self.forget_bytes(&item.frame);
        false
    }

    pub(super) fn forget_bytes(&mut self, frame: &Frame) {
        if frame.frame_type == FrameType::Data {
            self.memory -= frame.payload.len();
        }
    }

    pub(super) fn fill(&mut self, lane: u32, now: Instant, fair: bool, out: &mut Vec<Frame>) {
        let this = self.lanes.get_mut(lane).expect("checked by the caller");
        out.extend(this.direct.drain(..));
        let (budget, here) = (this.piece, this.network);
        let state = self.networks.get(here);
        let due = state.report_at.is_some_and(|at| at <= now);
        if due && self.lanes.get(lane).is_some_and(|l| l.heard_lately(now)) {
            out.push(self.report(here, now));
        }
        let late = |l: &Lane| l.is_late(now);
        if self.lanes.get(lane).is_some_and(late) && !self.lanes.iter().all(late) {
            // Anything put here would wait behind what is stuck already.
            return;
        }
        if !(self.control.is_empty() && self.lost.is_empty())
            && self.view(here, now).is_faster_elsewhere()
        {
            self.wake_on(other(here), 1);
            return;
        }
        while let Some(frame) = self.control.pop_front() {
            let id = self.add(frame, None, false);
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
        // It costs less along with something else.
        let state = self.networks.get(here);
        if !out.is_empty() && state.reporter == Some(lane) && state.report_at.is_some() {
            out.push(self.report(here, now));
        }
    }

    /// Picks the carrier that sends the next report. It has to be one that something arrived on,
    /// because any other may have died. If all are busy, the first one that is not takes it.
    pub(super) fn choose_reporter(&mut self, network: Network, now: Instant) {
        let waiting = self.lanes.iter().filter(|l| l.idle && l.network == network);
        let heard = waiting.filter(|l| l.heard_lately(now));
        let best = heard.min_by_key(|l| (l.is_late(now), l.received == l.reported, l.in_flight));
        self.networks.get_mut(network).reporter = best.map(|l| l.id);
        if let Some(best) = best {
            best.wake.notify_one();
        }
    }

    /// Says what arrived over a network lately, including what earlier reports may have said.
    fn report(&mut self, network: Network, now: Instant) -> Frame {
        let state = self.networks.get_mut(network);
        state.report_at = None;
        state.reporter = None;
        state.unreported = 0;
        let lanes = self.lanes.iter_mut();
        let lanes = lanes.filter(|l| l.network == network && l.heard_lately(now));
        let arrived = lanes.map(|l| {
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

    /// The most useful item to send on `lane` now, of about `max` bytes if it is new.
    pub(super) fn pick(&mut self, lane: u32, now: Instant, fair: bool, max: usize) -> Option<Key> {
        while let Some(id) = self.lost.pop_front() {
            if self.is_wanted(id) {
                return Some(id);
            }
        }
        let here = self.lanes.get(lane)?.network;
        for level in 0..self.ready.len() {
            if level == PAGE_LEVELS {
                if let Some(id) = self.second_copy(lane, now) {
                    return Some(id);
                }
            }
            if self.ready[level].is_empty() {
                continue;
            }
            if level == BACKGROUND && self.held_until(now).is_some() {
                continue;
            }
            let link = &mut self.networks.get_mut(here).link;
            let limit = match level {
                0..PAGE_LEVELS => link.page_limit(),
                PAGE_LEVELS => link.bulk_limit(),
                _ => link.largest_limit(now),
            };
            if self.lanes.occupied(here, link, now) >= limit {
                // Making room for a page says nothing about the link.
                link.round_full |= limit >= link.bulk_limit();
                return self.second_copy(lane, now);
            }
            if !link.in_call() && level >= PAGE_LEVELS && link.holds_back(now) {
                link.round_full = true;
                return self.second_copy(lane, now);
            }
            if link.holds_back(now) && link.in_call() || self.yields(lane, now, level) {
                return None;
            }
            let choice = self.view(here, now).choose(level >= PAGE_LEVELS, || {
                let ahead = self.ready[..=level].iter().flatten();
                let streams = ahead.filter_map(|key| self.streams.get(*key));
                streams.map(|stream| stream.queue.len()).sum()
            });
            if matches!(choice, Choice::Leave | Choice::LeaveNow) {
                if choice == Choice::LeaveNow {
                    self.wake_on(other(here), 1);
                }
                return self.second_copy(lane, now);
            }
            if choice == Choice::Last {
                self.ready[level].rotate_right(1);
            }
            if let Some(id) = self.new_piece(here, level, now, fair, max) {
                if level >= PAGE_LEVELS {
                    self.networks.get_mut(here).large_at = Some(now);
                } else {
                    self.networks.get_mut(here).link.sends_page(now);
                }
                return Some(id);
            }
        }
        while let Some(id) = self.stuck(lane, false, now) {
            if self.is_wanted(id) {
                return Some(id);
            }
        }
        if let Some(id) = self.overtaken(here, now) {
            return Some(id);
        }
        let on_way = self.lanes.get(lane)?.in_flight;
        let state = self.networks.get_mut(here);
        if state.padding == 0 || !self.streams.is_empty() || on_way > 2 * MIN_PIECE {
            return None;
        }
        state.padding -= 1;
        self.wake_on(here, 1);
        let frame = Frame::new(FrameType::Padding, 0, vec![0; MIN_PIECE]);
        Some(self.add(frame, None, false))
    }

    pub(super) fn new_piece(
        &mut self,
        here: Network,
        level: usize,
        now: Instant,
        fair: bool,
        max: usize,
    ) -> Option<Key> {
        while let Some(key) = self.ready[level].pop_front() {
            let Some(stream) = self.streams.get_mut(key) else {
                continue;
            };
            stream.scheduled = false;
            let sid = stream.id;
            let offset = stream.queue.start();
            let size = match level {
                _ if fair => max,
                0..START_LEVELS => START_PIECE.min(max),
                START_LEVELS..PAGE_LEVELS => PAGE_PIECE.min(max),
                _ => max,
            };
            let (frame, eager) = if let Some(chunk) = stream.queue.take(size) {
                let len = chunk.len() as u64;
                stream.recent += if fair { 0 } else { len };
                (Frame::data(sid, offset, chunk), offset < EAGER_BYTES)
            } else if stream.finished {
                stream.finished = false;
                (Frame::fin(sid, offset), offset < EAGER_BYTES)
            } else if let Some(open) = &stream.open {
                // Nothing to send yet, but the destination can be reached meanwhile.
                if !open.lanes.is_empty() {
                    continue;
                }
                let frame = open.frame.clone();
                let small = frame.payload.len() as u64 <= EAGER_BYTES;
                let id = self.add(frame, Some(key), small);
                if small {
                    self.eager.push_back(id);
                }
                return Some(id);
            } else {
                continue;
            };
            if level < PAGE_LEVELS {
                self.page_at = Some(now);
            }
            let link = &mut self.networks.get_mut(here).link;
            link.sends_piece(HEADER_LEN + frame.payload.len(), now);
            stream.in_flight += 1;
            stream.last_sent = now;
            stream.changed.notify_waiters();
            if stream.has_work() {
                stream.scheduled = true;
                let next = stream.level();
                // Small replies arrive sooner one after the other than all at once, and what a
                // page asked for first matters most.
                if next == level && level < PAGE_LEVELS && !fair {
                    self.ready[next].push_front(key);
                } else {
                    self.ready[next].push_back(key);
                }
            }
            let id = self.add(frame, Some(key), eager);
            if eager {
                self.eager.push_back(id);
            }
            return Some(id);
        }
        None
    }

    /// Whether an item is part of a page, or says something about a stream or carrier.
    pub(super) fn is_urgent(&self, item: &Item) -> bool {
        let Some(key) = item.stream else {
            return true;
        };
        let part = matches!(item.frame.frame_type, FrameType::Data | FrameType::Fin);
        let early = !part || item.frame.offset < LEVELS[PAGE_LEVELS - 1];
        self.streams.get(key).is_some_and(|s| match s.kind {
            Kind::Page => true,
            Kind::Ordinary => early,
            Kind::Background => !part,
        })
    }

    /// Leaves new data to a carrier that has less on the way and is ready for more, once this one
    /// has its share. A connection may accept everything at once, and would hold up everything if
    /// it froze. Smaller shares recover worse from lost packets, so only the start of a reply is
    /// split evenly.
    fn yields(&mut self, lane: u32, now: Instant, level: usize) -> bool {
        let Some(this) = self.lanes.get(lane) else {
            return false;
        };
        let (mine, here) = (this.in_flight, this.network);
        let limit = self.networks.get(here).link.page_limit();
        let (share, piece) = if level < START_LEVELS {
            (0, START_PIECE)
        } else {
            ((limit / 8 * 3).min(FIRST_WINDOW), MIN_PIECE)
        };
        if mine < share {
            return false;
        }
        let others = self.lanes.iter_mut().filter(|l| {
            l.id != lane
                && l.network == here
                && !l.writing
                && !l.is_late(now)
                && l.in_flight + piece <= mine
        });
        let Some(other) = others.min_by_key(|l| l.in_flight) else {
            return false;
        };
        other.idle = false;
        other.wake.notify_one();
        true
    }

    /// What is worth sending on a second carrier: the start of a stream, or a piece of a page on
    /// a silent carrier.
    fn second_copy(&mut self, lane: u32, now: Instant) -> Option<Key> {
        for _ in 0..self.eager.len() {
            let id = self.eager.pop_front().expect("within its length");
            if !self.is_wanted(id) {
                continue;
            }
            let on = &self.items.get(id)?.lanes;
            if on.contains(&lane) {
                self.eager.push_back(id);
                continue;
            }
            let here = self.lanes.get(lane)?.network;
            let beside = |l: &u32| self.lanes.get(*l).is_some_and(|l| l.network == here);
            if on.iter().any(beside) && self.view(here, now).copy_elsewhere() {
                self.eager.push_back(id);
                self.wake_on(other(here), 1);
                continue;
            }
            return Some(id);
        }
        self.stuck(lane, true, now)
    }

    /// The oldest item that the other network would deliver later than this one if it were sent
    /// again.
    fn overtaken(&self, here: Network, now: Instant) -> Option<Key> {
        if self.lanes.count(other(here)) == 0 {
            return None;
        }
        let beside = |l: &u32| self.lanes.get(*l).is_some_and(|l| l.network == here);
        let view = self.view(here, now);
        // A call may wait behind whatever goes out here, so then only pages are worth it.
        let call = self.networks.get(here).link.in_call();
        let any = !call && (here == Network::Main || view.needs_both());
        view.overtakes()
            .map(|sent| sent.id)
            .filter(|id| {
                self.items.get(*id).is_some_and(|item| {
                    !item.lanes.iter().any(beside) && (any || self.is_urgent(item))
                })
            })
            .min()
    }

    /// The oldest item that is only on silent carriers.
    fn stuck(&self, lane: u32, urgent: bool, now: Instant) -> Option<Key> {
        if self.lanes.get(lane)?.is_late(now) {
            return None;
        }
        let quiet = [Network::Main, Network::Extra].map(|n| self.view(n, now).has_gone_quiet());
        let here = self.lanes.get(lane)?.network;
        // While nothing overtakes a silent carrier, the whole link may be slow, and copies would
        // make it slower. Then one goes out at a time, to find out.
        let nothing_else = self
            .lanes
            .iter()
            .all(|l| l.in_flight == 0 || l.network != here || l.is_silent(now));
        let is_silent = |l: &Lane| {
            let elsewhere = l.network != here && urgent;
            let link = &self.networks.get(l.network).link;
            let gives_up = nothing_else || l.network != here || link.is_stuck(l, now);
            l.is_silent(now) && gives_up
                || (elsewhere || quiet[l.network as usize]) && l.is_late(now)
        };
        let silent = |l: &u32| self.lanes.get(*l).is_none_or(is_silent);
        let sent = self.lanes.iter().filter(|l| is_silent(l));
        sent.flat_map(|l| l.sent.iter().map(|sent| sent.id))
            .filter(|id| {
                self.items.get(*id).is_some_and(|item| {
                    item.lanes.iter().all(silent) && (!urgent || self.is_urgent(item))
                })
            })
            .min()
    }
}
