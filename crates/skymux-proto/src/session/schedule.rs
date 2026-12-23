//! Which piece goes out next on a carrier.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;

use tokio::sync::Notify;
use tokio::time::Instant;

use super::link::{Lane, Link, MIN_PIECE};
use super::ACK_DELAY;
use crate::flow::ByteQueue;
use crate::frame::{Frame, FrameType, HEADER_LEN};

/// Streams that sent less than each of these go ahead of those that sent more.
const LEVELS: [u64; 4] = [16 * 1024, 64 * 1024, 256 * 1024, 1024 * 1024];
/// Levels that belong to pages rather than large transfers.
const PAGE_LEVELS: usize = 3;
/// How far to look for a page's piece among the late ones of a carrier.
const PAGE_SCAN: usize = 64;
/// The first bytes of a stream are sent on two carriers at once: a TLS hello, or its answer.
pub(super) const EAGER_BYTES: u64 = 4 * 1024;
/// Pieces of a page stay small on a fast link too. An idle connection sends only about 14 KB in
/// its first round trip, so a reply arrives soonest when every carrier takes a little of it.
const PAGE_PIECE: usize = 8 * 1024;
/// Copies of a piece that may be on their way over carriers that still work.
const MAX_COPIES: u8 = 3;

/// Whether a frame opens the stream it names.
fn opens_stream(frame_type: FrameType) -> bool {
    matches!(frame_type, FrameType::Open | FrameType::ExpressReq)
}

pub(super) struct Item {
    pub(super) frame: Frame,
    /// Carriers it was sent on that are still open.
    pub(super) lanes: Vec<u32>,
    pub(super) copies: u8,
    /// Worth sending twice at once.
    pub(super) eager: bool,
}

pub(super) struct OutStream {
    /// Bytes not sent yet.
    pub(super) queue: ByteQueue,
    pub(super) limit: u64,
    /// The request to open the stream, until it is acknowledged, and the carriers it is on. No
    /// other frame of the stream may reach the other end before it.
    pub(super) open: Option<(Frame, Vec<u32>)>,
    pub(super) finished: bool,
    /// Frames sent and not acknowledged.
    pub(super) in_flight: usize,
    pub(super) closed: bool,
    /// Bytes sent since the stream was last quiet.
    pub(super) recent: u64,
    pub(super) last_sent: Instant,
    pub(super) scheduled: bool,
    pub(super) changed: Arc<Notify>,
}

impl OutStream {
    pub(super) fn has_work(&self) -> bool {
        self.queue.len() > 0 || self.finished
    }

    pub(super) fn level(&self) -> usize {
        LEVELS
            .iter()
            .position(|limit| self.recent < *limit)
            .unwrap_or(LEVELS.len())
    }
}

pub(super) struct State {
    pub(super) lanes: BTreeMap<u32, Lane>,
    pub(super) streams: HashMap<u32, OutStream>,
    pub(super) items: HashMap<u64, Item>,
    pub(super) next_item: u64,
    pub(super) control: VecDeque<Frame>,
    /// Items that no open carrier holds any more.
    pub(super) lost: VecDeque<u64>,
    /// Items waiting for their second carrier.
    pub(super) eager: VecDeque<u64>,
    /// Streams with something to send, by how much they sent lately.
    pub(super) ready: [VecDeque<u32>; LEVELS.len() + 1],
    pub(super) link: Link,
    /// Bytes waiting or not acknowledged.
    pub(super) memory: usize,
    pub(super) rescued: u64,
}

impl State {
    /// Wakes up to `n` waiting carriers, best first.
    pub(super) fn wake(&mut self, n: usize) {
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
    pub(super) fn occupied(&self, now: Instant) -> usize {
        let lanes = self.lanes.values().filter(|l| !l.is_late(now));
        lanes.map(|l| l.in_flight).sum()
    }

    /// Marks an item as arrived over `lane`, and returns the bytes that left that carrier.
    pub(super) fn deliver(&mut self, id: u64, lane: u32) -> usize {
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

    pub(super) fn lose_lane(&mut self, lane: u32) {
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
    pub(super) fn schedule(&mut self, id: u32) {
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
    pub(super) fn deadline(&self, lane: u32, now: Instant) -> Option<Instant> {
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
    pub(super) fn put(&mut self, lane: u32, id: u64, now: Instant, out: &mut Vec<Frame>) {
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

    pub(super) fn track(&mut self, lane: u32, id: u64, frame: &Frame, now: Instant) {
        let l = self.lanes.get_mut(&lane).expect("the caller's carrier");
        l.sent.push_back((id, now));
        l.in_flight += HEADER_LEN + frame.payload.len();
    }

    /// Sends the request to open `sid` on `lane`, unless it went there before or has arrived.
    pub(super) fn put_open(&mut self, lane: u32, sid: u32, now: Instant, out: &mut Vec<Frame>) {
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

    pub(super) fn add(&mut self, frame: Frame, eager: bool) -> u64 {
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
    pub(super) fn is_wanted(&mut self, id: u64) -> bool {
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

    pub(super) fn forget_bytes(&mut self, frame: &Frame) {
        if frame.frame_type == FrameType::Data {
            self.memory -= frame.payload.len();
        }
    }

    pub(super) fn fill(&mut self, lane: u32, now: Instant, fair: bool, out: &mut Vec<Frame>) {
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
    pub(super) fn pick(&mut self, lane: u32, now: Instant, fair: bool, max: usize) -> Option<u64> {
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

    pub(super) fn new_piece(
        &mut self,
        level: usize,
        now: Instant,
        fair: bool,
        max: usize,
    ) -> Option<u64> {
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
    pub(super) fn is_urgent(&self, item: &Item) -> bool {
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
    pub(super) fn late_page_piece(&self, lane: u32, now: Instant) -> Option<u64> {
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
    pub(super) fn late_piece(&mut self, lane: u32, now: Instant) -> Option<u64> {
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
    pub(super) fn may_copy(&self, id: u64, now: Instant) -> bool {
        let item = &self.items[&id];
        item.copies < MAX_COPIES
            || item
                .lanes
                .iter()
                .all(|l| self.lanes.get(l).is_none_or(|l| l.is_late(now)))
    }
}
