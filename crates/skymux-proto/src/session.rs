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
//! 3. when nothing new is waiting, second copies of pieces on carriers that went silent.
//!
//! All of it waits while the link has enough to carry: see [`link::Link`]. A device can use two
//! networks at once, each with carriers and a link of its own: see [`networks`].

mod behind;
mod lane;
mod lanes;
mod link;
mod networks;
mod out_stream;
mod report;
mod room;
mod schedule;
mod share;
#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{anyhow, Result};
use bytes::Bytes;
use tokio::sync::Notify;
use tokio::time::Instant;

use self::lane::Lane;
use self::lanes::Lanes;
use self::link::Acked;
use self::networks::Networks;
use self::out_stream::{Kind, Opening, OutStream};
use self::schedule::State;
use crate::budget::{Held, Part};
use crate::flow::ByteQueue;
use crate::frame::{Arrived, Frame, FrameType, Network, Purpose, HEADER_LEN};
use crate::slots::{Key, Slots};
use crate::tuning::Changes;

/// A stream that was quiet for this long starts over as a new one, because a connection that
/// loaded a video a minute ago may be loading a page now.
const QUIET: Duration = Duration::from_secs(1);
/// How often to try, because a lost packet spoils the result.
const PROBES: usize = 2;
/// Frames that may wait to be sent or acknowledged. Far more than any link holds, so the other end
/// takes them without ever acknowledging one.
const MAX_UNACKNOWLEDGED: usize = 64 * 1024;
/// How often a stream held up by its session's memory looks again.
const MEMORY_POLL: Duration = Duration::from_millis(50);

/// Whether the receiver counts a frame. Everything else belongs to one carrier only.
pub fn is_counted(frame_type: FrameType) -> bool {
    use FrameType::*;
    matches!(
        frame_type,
        Open | ExpressReq
            | OpenOk
            | Data
            | Fin
            | Rst
            | WindowUpdate
            | LaneClosed
            | LaneStalled
            | Padding
            | Call
            | CallPath
            | Tune
            | Lesson
            | Note
    )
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
        Self::sharing(max_memory, pages_first, None)
    }

    /// The same for one of many sessions, whose memory also counts toward `part`.
    pub fn sharing(max_memory: usize, pages_first: bool, part: Option<Arc<Part>>) -> Arc<Self> {
        let started = Instant::now();
        Arc::new(Self {
            state: Mutex::new(State {
                lanes: Lanes::default(),
                streams: Slots::default(),
                items: Slots::default(),
                control: VecDeque::new(),
                lost: VecDeque::new(),
                behind: Default::default(),
                eager: VecDeque::new(),
                ready: Default::default(),
                page_at: None,
                asked_at: None,
                click: None,
                held_since: None,
                networks: Networks::new(started),
                memory: Held::new(part),
                rescued: 0,
                call_changes: 0,
                tuned: Default::default(),
            }),
            max_memory,
            fair: !pages_first,
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Adds a carrier. Its writer calls [`next`](Self::next) until that returns false.
    pub fn open_lane(&self, lane: u32, network: Network) {
        let now = Instant::now();
        let mut st = self.lock();
        st.lanes.insert(Lane::new(lane, network, now));
        st.behind.carriers_changed();
        st.count_crowded(network);
    }

    /// Gives up on a carrier. What the other end did not acknowledge goes out on another one, and
    /// the other end learns what arrived here, so that it does the same.
    pub fn close_lane(&self, lane: u32) {
        let mut st = self.lock();
        if let Some(count) = st.lanes.get(lane).map(|l| l.received) {
            st.control.push_back(Frame::lane_closed(lane, count));
            st.lose_lane(lane);
        }
    }

    /// The other end gave up on a carrier after receiving `count` frames on it.
    pub fn lane_closed(&self, lane: u32, count: u64) {
        self.lock().received(lane, count, None, Instant::now());
        self.lock().lose_lane(lane);
    }

    /// Whether to keep new data off a carrier until it is heard from again. The other end is told,
    /// because it cannot see that nothing arrives.
    pub fn set_stalled(&self, lane: u32, stalled: bool) {
        let mut st = self.lock();
        if let Some(l) = st.lanes.get_mut(lane) {
            if l.stalled != stalled {
                l.stalled = stalled;
                if stalled {
                    let count = l.received;
                    st.control.push_back(Frame::lane_stalled(lane, count));
                    st.behind.carriers_changed();
                }
                st.wake(2);
            }
        }
    }

    /// The other end received `count` frames on a carrier and then heard nothing for too long.
    pub fn lane_stalled(&self, lane: u32, count: u64) {
        self.lock().received(lane, count, None, Instant::now());
        let mut st = self.lock();
        if let Some(l) = st.lanes.get_mut(lane).filter(|l| !l.stalled) {
            l.stalled = true;
            st.behind.carriers_changed();
            st.wake(2);
        }
    }

    /// Whether the connection of a carrier found a queue that others keep full, and now competes for
    /// room in it. What this end sends follows once most of a network's connections do.
    pub fn lane_crowded(&self, lane: u32, crowded: bool) {
        let mut st = self.lock();
        if let Some(l) = st.lanes.get_mut(lane) {
            l.crowded = crowded;
            let network = l.network;
            st.count_crowded(network);
        }
    }

    /// Finds out how fast a network is, before anyone waits for it.
    pub fn probe(&self, network: Network) {
        let mut st = self.lock();
        st.networks.get_mut(network).probes = PROBES;
        st.start_probe(network);
    }

    /// Makes room for a call, or stops doing so, and tells the other end to do the same. Calls don't
    /// go through the outbox, but they wait in the same queues on the way. They use the main network.
    pub fn set_call(&self, on: bool) {
        let mut st = self.lock();
        if st.main_link().in_call() != on {
            // Even numbers mean that no call is on.
            st.call_changes += 1;
            st.main_link().set_call(on);
            st.tell_of_call();
        }
    }

    pub fn in_call(&self) -> bool {
        self.lock().main_link().in_call()
    }

    /// Repeats that a call is on, for a relay that knows nothing of the session so far.
    pub fn repeat_call(&self) {
        let mut st = self.lock();
        if st.main_link().in_call() {
            st.tell_of_call();
        }
    }

    /// The other end sent [`Frame::call`].
    pub fn call_changed(&self, changes: u64) {
        let mut st = self.lock();
        if changes > st.call_changes {
            st.call_changes = changes;
            st.main_link().set_call(changes % 2 == 1);
            // More may go out than before.
            st.wake(1);
        }
    }

    /// Works with other numbers from now on, and tells the other end to do the same.
    pub fn tune(&self, changes: Changes) {
        let mut st = self.lock();
        st.tuned = (st.tuned.0 + 1, changes);
        st.apply_tuning();
        st.tell_of_tuning();
    }

    /// Repeats the numbers, for a relay that knows nothing of the session so far.
    pub fn repeat_tuning(&self) {
        let mut st = self.lock();
        if st.tuned.0 > 0 {
            st.tell_of_tuning();
        }
    }

    /// The other end sent [`FrameType::Tune`]. Ignores one that is not valid.
    pub fn tuned(&self, frame: &Frame) {
        let Ok(changes) = serde_json::from_slice(&frame.payload) else {
            return;
        };
        let mut st = self.lock();
        if frame.offset > st.tuned.0 {
            st.tuned = (frame.offset, changes);
            st.apply_tuning();
            // More may go out than before.
            st.wake(1);
        }
    }

    /// Bytes on their way over a carrier.
    pub fn in_flight(&self, lane: u32) -> usize {
        self.lock().lanes.get(lane).map_or(0, |l| l.in_flight)
    }

    /// Bytes of streams kept until the other end acknowledges them.
    pub fn memory(&self) -> usize {
        self.lock().memory.amount()
    }

    /// Whether something went out at least `limit` ago and was not acknowledged since.
    pub fn is_overdue(&self, limit: Duration) -> bool {
        let st = self.lock();
        let mut oldest = st.lanes.iter().filter_map(|l| l.sent.front());
        oldest.any(|sent| sent.at.elapsed() >= limit)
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
        let Some(l) = st.lanes.get_mut(lane) else {
            return false;
        };
        l.direct.push_back(frame);
        l.wake.notify_one();
        true
    }

    /// Notes that a frame arrived on `lane`, and counts it if it is one that [`is_counted`].
    pub fn count_received(&self, lane: u32, frame: &Frame) {
        let mut st = self.lock();
        let st = &mut *st;
        let Some(l) = st.lanes.get_mut(lane) else {
            return;
        };
        l.stalled = false;
        if !is_counted(frame.frame_type) {
            return;
        }
        let now = Instant::now();
        l.received += 1;
        l.received_at = now;
        let state = st.networks.get_mut(l.network);
        let (bytes, delay) = (HEADER_LEN + frame.payload.len(), state.link.ack_delay());
        state.reports.arrived(bytes, delay, &st.lanes, now);
    }

    /// The other end sent an `Ack`.
    pub fn acknowledge(&self, frame: &Frame) {
        let (clock, arrived) = frame.arrived();
        let now = Instant::now();
        // Locked once, because one report can name hundreds of carriers.
        let mut st = self.lock();
        for Arrived { lane, count, held } in arrived {
            // What it says about when is worth nothing without the clock.
            let at = clock.map(|clock| (held, clock.saturating_sub(held)));
            st.received(lane, count, at, now);
        }
    }

    /// Waits for the next frames to write on `lane` and adds them to `out`. Returns false once the
    /// carrier is closed, or if the other end acknowledges nothing. Cancel safe.
    pub async fn next(&self, lane: u32, out: &mut Vec<Frame>) -> bool {
        loop {
            let now = Instant::now();
            let (wake, deadline) = {
                let mut st = self.lock();
                let waiting = st.items.len() + st.control.len();
                if st.lanes.get(lane).is_none() || waiting > MAX_UNACKNOWLEDGED {
                    return false;
                }
                st.lanes.get_mut(lane).expect("checked above").writing = false;
                st.fill(lane, now, self.fair, out);
                if !out.is_empty() {
                    st.lanes.get_mut(lane).expect("checked above").writing = true;
                    st.wake(1);
                    return true;
                }
                let deadline = st.deadline(lane, now);
                let l = st.lanes.get_mut(lane).expect("checked above");
                l.idle = true;
                (l.wake.clone(), deadline)
            };
            match deadline {
                Some(at) => {
                    let _ = tokio::time::timeout_at(at, wake.notified()).await;
                }
                None => wake.notified().await,
            }
            if let Some(l) = self.lock().lanes.get_mut(lane) {
                l.idle = false;
            }
        }
    }

    /// Adds a stream. `open` is sent ahead of it on every carrier it uses.
    pub fn stream(self: &Arc<Self>, id: u32, limit: u64, open: Option<Frame>) -> SendHalf {
        self.add_stream(id, limit, open, Kind::Ordinary)
    }

    /// The same for a stream that may be one nobody waits for. Those use only what is left over, and
    /// stop while a page loads.
    pub fn stream_for(
        self: &Arc<Self>,
        purpose: Purpose,
        id: u32,
        limit: u64,
        open: Option<Frame>,
    ) -> SendHalf {
        let kind = match purpose {
            Purpose::Ordinary => Kind::Ordinary,
            Purpose::Background => Kind::Background,
        };
        self.add_stream(id, limit, open, kind)
    }

    fn add_stream(
        self: &Arc<Self>,
        id: u32,
        limit: u64,
        open: Option<Frame>,
        kind: Kind,
    ) -> SendHalf {
        let mut st = self.lock();
        let changed = Arc::<Notify>::default();
        let eager = open.is_some();
        let key = st.streams.insert(OutStream {
            id,
            queue: ByteQueue::default(),
            limit,
            open: open.map(|frame| {
                Box::new(Opening {
                    frame,
                    lanes: Default::default(),
                })
            }),
            finished: false,
            in_flight: 0,
            closed: false,
            recent: 0,
            old: 0,
            first: false,
            asked: None,
            kind,
            last_sent: Instant::now(),
            scheduled: false,
            changed: changed.clone(),
        });
        if kind != Kind::Background {
            st.page_at = Some(Instant::now());
        }
        if eager {
            st.schedule(key);
        }
        SendHalf {
            outbox: self.clone(),
            id,
            key,
            changed,
        }
    }
}

/// The sending direction of one stream. Dropping it forgets the stream.
pub struct SendHalf {
    outbox: Arc<Outbox>,
    id: u32,
    key: Key,
    changed: Arc<Notify>,
}

impl SendHalf {
    /// Says that everything on this stream is one page someone waits for, however long it is.
    pub fn mark_as_page(&self) {
        if let Some(stream) = self.outbox.lock().streams.get_mut(self.key) {
            stream.kind = Kind::Page;
        }
    }

    /// Waits until `done` holds for the stream, or it is closed.
    async fn wait_until(&self, mut done: impl FnMut(&State, &OutStream) -> bool) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let st = self.outbox.lock();
                match st.streams.get(self.key) {
                    Some(stream) if !done(&st, stream) => {}
                    _ => return,
                }
            }
            changed.await;
        }
    }

    /// Waits until a chunk of up to [`MAX_CHUNK_LEN`] may be written, or the stream is over.
    /// Wait for it before reading data to send, so that a paused stream does not stop its caller.
    pub async fn ready(&self) {
        loop {
            self.wait_until(|st, s| s.queue.end() < s.limit && s.queue.len() < st.max_queued(s))
                .await;
            let full = {
                let st = self.outbox.lock();
                let full = st.memory.amount() >= self.outbox.max_memory || st.memory.is_full();
                full && st.streams.contains(self.key)
            };
            if !full {
                return;
            }
            // Another stream's acknowledgement frees memory, which does not wake this one.
            tokio::time::sleep(MEMORY_POLL).await;
        }
    }

    /// How many bytes to write now, so that no more than needed waits for a carrier.
    pub fn room(&self) -> usize {
        let st = self.outbox.lock();
        let stream = st.streams.get(self.key);
        stream.map_or(0, |s| st.max_queued(s).saturating_sub(s.queue.len()))
    }

    /// Bytes per second that the link to the other end carries, as far as that is known. `None` while
    /// there are two, because nobody knows which one a stream will use.
    pub fn link_speed(&self) -> Option<f64> {
        self.outbox.lock().link_speed()
    }

    /// Waits until at most `left` bytes of the stream have not been sent, or it is over. For a sender
    /// that decides as late as it can what goes next.
    pub async fn nearly_sent(&self, left: usize) {
        self.wait_until(|_, s| s.queue.len() <= left).await;
    }

    /// Waits until the stream is over, at either end.
    pub async fn closed(&self) {
        self.wait_until(|_, s| s.closed).await;
    }

    /// Adds bytes to the stream. Call [`ready`](Self::ready) first.
    pub fn write(&self, bytes: Bytes) -> Result<()> {
        let mut st = self.outbox.lock();
        let st = &mut *st;
        let stream = st
            .streams
            .get_mut(self.key)
            .filter(|s| !s.finished && !s.closed)
            .ok_or_else(|| anyhow!("stream {} is closed", self.id))?;
        if bytes.is_empty() {
            return Ok(());
        }
        if stream.queue.len() == 0 && stream.last_sent.elapsed() >= QUIET {
            stream.recent = 0;
        }
        st.memory.add(bytes.len());
        stream.queue.push(bytes);
        st.schedule(self.key);
        Ok(())
    }

    /// Counts the stream as new. Someone may be waiting for what comes next, while what it sent before
    /// belongs to a page they have left.
    pub fn renew(&self) {
        self.outbox.lock().renew(self.key);
    }

    /// Ends this direction after the bytes written so far.
    pub fn finish(&self) {
        let mut st = self.outbox.lock();
        if let Some(stream) = st.streams.get_mut(self.key) {
            if !stream.closed {
                stream.finished = true;
                stream.closed = true;
                st.schedule(self.key);
            }
        }
    }

    /// Lets the stream send up to `limit`.
    pub fn allow(&self, limit: u64) {
        if let Some(stream) = self.outbox.lock().streams.get_mut(self.key) {
            stream.limit = stream.limit.max(limit);
        }
        self.changed.notify_waiters();
    }

    /// Waits until the other end has everything written so far.
    pub async fn drained(&self) {
        self.wait_until(|_, s| !s.has_work() && s.in_flight == 0)
            .await;
    }

    /// Waits until the other end has everything including the end of the stream.
    pub async fn finished(&self) {
        self.wait_until(|_, s| s.closed && !s.has_work() && s.in_flight == 0)
            .await;
    }

    /// Ends the stream now, releasing its memory and anyone waiting on it.
    pub fn close(&self) {
        let mut st = self.outbox.lock();
        if let Some(stream) = st.streams.remove(self.key) {
            st.memory.give_back(stream.queue.len());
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

impl State {
    /// The other end received `count` frames on `lane` so far. `at` tells how long the last one has
    /// waited for this report, and when it arrived on the other end's clock.
    fn received(&mut self, lane: u32, count: u64, at: Option<(Duration, Duration)>, now: Instant) {
        let Some(l) = self.lanes.get_mut(lane) else {
            return;
        };
        let newly = count.saturating_sub(l.acked).min(l.sent.len() as u64) as usize;
        if newly == 0 {
            return;
        }
        l.acked += newly as u64;
        let last = l.sent[newly - 1];
        let oldest_at = l.sent[0].at;
        l.sample_rtt(now - last.at);
        // Taken out meanwhile, because delivering a frame changes other carriers.
        let mut sent = std::mem::take(&mut l.sent);
        let bytes = sent.drain(..newly).map(|s| self.deliver(s.id, lane)).sum();
        let l = self.lanes.get_mut(lane).expect("looked up above");
        let network = l.network;
        l.sent = sent;
        l.time_oldest();
        l.delivered(bytes, now);
        let link = &mut self.networks.get_mut(network).link;
        let acked = Acked {
            lane,
            sent: last,
            rtt: (now - last.at).saturating_sub(at.map_or(Duration::ZERO, |(held, _)| held)),
            clock: at.map(|(_, clock)| clock),
            oldest_at,
            bytes,
            in_flight: self.lanes.occupied(network, link, now),
            lanes: self.lanes.count(network),
        };
        link.acknowledged(&acked, now);
        self.probe_again(network);
        // Large transfers may have waited for this.
        self.wake(1);
    }
}
