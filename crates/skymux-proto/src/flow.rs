//! The receiving side of a stream.
//!
//! Every byte has an offset, so a stream's pieces may arrive over any carrier, in any order and
//! more than once. The receiver names the offset up to which it has room, so one stream that
//! nobody reads fills its own window and blocks nothing else.

use std::collections::{BTreeMap, VecDeque};
use std::future::poll_fn;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};

use crate::budget::{Held, Part};
use crate::frame::{DEFAULT_STREAM_WINDOW, MAX_CHUNK_LEN};

/// The smallest window a receiver shrinks to on a slow link.
const MIN_RECV_WINDOW: u32 = 256 * 1024;
/// The largest window a receiver grows to: 600 ms at about 110 Mbps.
pub const MAX_RECV_WINDOW: u32 = 8 * 1024 * 1024;
/// How much larger than one round trip's data a window is.
const WINDOW_GAIN: f64 = 4.0;
/// How many of the latest round trips a [`WindowTuner`] looks back over.
const TUNER_ROUNDS: usize = 5;
/// Bytes per round trip at which a window fully covers a repair: 12 Mbps at 600 ms. On slower
/// links a larger window gains little speed and makes other streams wait longer.
const FULL_REPAIR_PER_RTT: f64 = 900_000.0;
/// Chunks shorter than this are joined, so that tiny writes cannot cost far more memory than
/// their bytes.
const SMALL_CHUNK: usize = 4 * 1024;
/// Frames that may wait for an earlier one.
const MAX_GAPS: usize = 4096;

/// Consecutive bytes of a stream.
#[derive(Debug, Default)]
pub(crate) struct ByteQueue {
    /// Offset of the first byte.
    start: u64,
    len: usize,
    chunks: VecDeque<Bytes>,
    /// Small writes collected into the chunk that follows `chunks`.
    tail: BytesMut,
}

impl ByteQueue {
    pub(crate) fn start(&self) -> u64 {
        self.start
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn end(&self) -> u64 {
        self.start + self.len as u64
    }

    fn close_tail(&mut self) {
        if !self.tail.is_empty() {
            self.chunks.push_back(self.tail.split().freeze());
        }
    }

    pub(crate) fn push(&mut self, bytes: Bytes) {
        self.len += bytes.len();
        if bytes.len() < SMALL_CHUNK {
            self.tail.extend_from_slice(&bytes);
            if self.tail.len() >= SMALL_CHUNK {
                self.close_tail();
            }
        } else {
            self.close_tail();
            self.chunks.push_back(bytes);
        }
    }

    fn pop(&mut self) -> Option<Bytes> {
        if self.chunks.is_empty() {
            self.close_tail();
        }
        let chunk = self.chunks.pop_front()?;
        self.start += chunk.len() as u64;
        self.len -= chunk.len();
        Some(chunk)
    }

    /// The next bytes, `max` at most.
    pub(crate) fn take(&mut self, max: usize) -> Option<Bytes> {
        let mut chunk = self.pop()?;
        if chunk.len() > max {
            let rest = chunk.split_off(max);
            self.start -= rest.len() as u64;
            self.len += rest.len();
            self.chunks.push_front(rest);
        }
        Some(chunk)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Received {
    Data(Bytes),
    /// The other end sent everything.
    Fin,
    /// The stream ended early.
    Rst,
}

/// The peer sent more than it was allowed to, or contradicted itself.
#[derive(Debug, PartialEq, Eq)]
pub struct Violation;

struct RecvState {
    /// Bytes in order that nobody read yet. Its end is how much arrived without a gap.
    ready: ByteQueue,
    /// Frames that arrived ahead of an earlier one, by offset.
    early: BTreeMap<u64, Bytes>,
    /// The bytes in both, and those that the reader took last. It may have to wait with them.
    held: Held,
    with_reader: usize,
    end: Option<u64>,
    reset: bool,
    /// The reader has seen how the stream ended.
    over: bool,
    limit: u64,
    reader: Option<Waker>,
}

impl RecvState {
    fn wake(&mut self) {
        if let Some(reader) = self.reader.take() {
            reader.wake();
        }
    }
}

/// The receiving direction of a stream. One task reads; any carrier may deliver.
pub struct RecvHalf {
    state: Mutex<RecvState>,
}

impl RecvHalf {
    pub fn new(limit: u64) -> Self {
        Self::sharing(limit, None)
    }

    /// The same for one of many streams, whose waiting bytes also count toward `part`.
    pub fn sharing(limit: u64, part: Option<Arc<Part>>) -> Self {
        Self {
            state: Mutex::new(RecvState {
                ready: ByteQueue::default(),
                early: BTreeMap::new(),
                held: Held::new(part),
                with_reader: 0,
                end: None,
                reset: false,
                over: false,
                limit,
                reader: None,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, RecvState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes a `Data` frame from any carrier. Repeated bytes are dropped.
    pub fn data(&self, offset: u64, mut bytes: Bytes) -> Result<(), Violation> {
        let mut st = self.lock();
        let end = offset.checked_add(bytes.len() as u64).ok_or(Violation)?;
        if end > st.limit + MAX_CHUNK_LEN as u64 || st.end.is_some_and(|fin| end > fin) {
            return Err(Violation);
        }
        let next = st.ready.end();
        if bytes.is_empty() || end <= next {
            return Ok(());
        }
        if offset > next {
            if st.early.len() >= MAX_GAPS {
                return Err(Violation);
            }
            let known = st.early.get(&offset).map_or(0, Bytes::len);
            if bytes.len() > known {
                st.held.add(bytes.len() - known);
                st.early.insert(offset, bytes);
            }
            return Ok(());
        }
        let new = bytes.split_off((next - offset) as usize);
        st.held.add(new.len());
        st.ready.push(new);
        while let Some(entry) = st.early.first_entry() {
            let next_early = *entry.key();
            let bytes = entry.remove();
            let next = st.ready.end();
            if next_early > next {
                st.early.insert(next_early, bytes);
                break;
            }
            let repeated = (next - next_early) as usize;
            st.held.give_back(repeated.min(bytes.len()));
            if repeated < bytes.len() {
                st.ready.push(bytes.slice(repeated..));
            }
        }
        st.wake();
        Ok(())
    }

    /// Whether the person this counts for holds too much, over all of their streams.
    pub fn is_full(&self) -> bool {
        self.lock().held.is_full()
    }

    /// Bytes that arrived, up to those that the reader is done with.
    pub fn buffered(&self) -> usize {
        self.lock().held.amount()
    }

    /// Takes a `Fin` frame.
    pub fn fin(&self, len: u64) -> Result<(), Violation> {
        let mut st = self.lock();
        let furthest = match st.early.last_key_value() {
            Some((offset, bytes)) => offset + bytes.len() as u64,
            None => st.ready.end(),
        };
        if st.end.is_some_and(|end| end != len) || len < furthest {
            return Err(Violation);
        }
        st.end = Some(len);
        st.wake();
        Ok(())
    }

    /// The stream ended early. What arrived before can still be read.
    pub fn reset(&self) {
        let mut st = self.lock();
        st.reset = true;
        let lost = st.held.amount() - st.ready.len() - st.with_reader;
        st.held.give_back(lost);
        st.early.clear();
        st.wake();
    }

    /// The next bytes, or how the stream ended, or `None` after that.
    pub fn poll_next(&self, cx: &mut Context<'_>) -> Poll<Option<Received>> {
        let mut st = self.lock();
        if st.over {
            return Poll::Ready(None);
        }
        let done = std::mem::take(&mut st.with_reader);
        st.held.give_back(done);
        if let Some(bytes) = st.ready.pop() {
            st.with_reader = bytes.len();
            return Poll::Ready(Some(Received::Data(bytes)));
        }
        let ended = if st.end == Some(st.ready.end()) {
            Received::Fin
        } else if st.reset {
            Received::Rst
        } else {
            st.reader = Some(cx.waker().clone());
            return Poll::Pending;
        };
        st.over = true;
        Poll::Ready(Some(ended))
    }

    /// Cancel safe.
    pub async fn next(&self) -> Option<Received> {
        poll_fn(|cx| self.poll_next(cx)).await
    }

    /// The limit to send now to keep `window` bytes open, if it moved far enough to be worth it.
    pub fn update_due(&self, window: u32) -> Option<u64> {
        let mut st = self.lock();
        let wanted = st.ready.start + u64::from(window);
        if st.reset || st.end.is_some() || wanted < st.limit + u64::from(window / 4).max(1) {
            return None;
        }
        st.limit = wanted;
        Some(wanted)
    }

    /// Whether any part of the stream arrived.
    pub fn has_started(&self) -> bool {
        let st = self.lock();
        st.ready.end() > 0 || st.end.is_some() || !st.early.is_empty()
    }
}

/// What one round trip delivered.
#[derive(Clone, Copy, Debug, Default)]
struct Round {
    per_rtt: f64,
    /// Whether data stopped for as long as resending a lost packet takes.
    paused: bool,
}

/// Sizes a receive window to `WINDOW_GAIN` times what the link delivered in its best recent round
/// trip.
///
/// Twice would keep a smooth link full, but a transfer that speeds up would outgrow it. The window
/// only bounds memory: the sender itself keeps queues in the modem short.
///
/// A lost packet holds back everything behind it for at least a round trip. The window then grows by
/// up to double, to keep the link busy during the repair, and the best recent round is what counts,
/// so the pause does not look like a slower link.
#[derive(Debug)]
pub struct WindowTuner {
    target: u32,
    /// The latest rounds, overwritten in turn.
    recent: [Round; TUNER_ROUNDS],
    next: usize,
    round_start: Option<Instant>,
    round_bytes: u64,
    last_arrival: Option<Instant>,
    longest_pause: Duration,
}

impl Default for WindowTuner {
    fn default() -> Self {
        Self {
            target: DEFAULT_STREAM_WINDOW,
            recent: [Round::default(); TUNER_ROUNDS],
            next: 0,
            round_start: None,
            round_bytes: 0,
            last_arrival: None,
            longest_pause: Duration::ZERO,
        }
    }
}

impl WindowTuner {
    pub fn target(&self) -> u32 {
        self.target
    }

    /// Records consumed bytes. `min_rtt` must exclude a queue of our own, or the window chases its own queue.
    pub fn consume(&mut self, payload_len: usize, min_rtt: Duration, now: Instant) {
        let min_rtt = min_rtt.max(Duration::from_millis(1));
        let start = *self.round_start.get_or_insert(now);
        let pause = now.duration_since(self.last_arrival.replace(now).unwrap_or(now));
        self.longest_pause = self.longest_pause.max(pause);
        self.round_bytes += payload_len as u64;
        let elapsed = now.duration_since(start);
        if elapsed < min_rtt {
            return;
        }
        let per_rtt = self.round_bytes as f64 * min_rtt.as_secs_f64() / elapsed.as_secs_f64();
        self.recent[self.next] = Round {
            per_rtt,
            // Shorter pauses are other streams taking their turn.
            paused: self.longest_pause >= min_rtt,
        };
        self.next = (self.next + 1) % TUNER_ROUNDS;
        let best = self.recent.iter().map(|r| r.per_rtt).fold(0.0, f64::max);
        let repair = if self.recent.iter().any(|r| r.paused) {
            (best / FULL_REPAIR_PER_RTT).min(1.0)
        } else {
            0.0
        };
        // Shrink gradually, because the first rounds of a transfer say little about the link. Start
        // at once, though: on a slow link the first window holds seconds of data.
        self.target = ((best * WINDOW_GAIN * (1.0 + repair)) as u32)
            .max(self.target / 4 * 3)
            .clamp(MIN_RECV_WINDOW, MAX_RECV_WINDOW);
        self.round_start = Some(now);
        self.round_bytes = 0;
        self.longest_pause = Duration::ZERO;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RTT: Duration = Duration::from_millis(600);

    #[test]
    fn bytes_count_until_the_reader_asks_for_more() {
        let budget = crate::budget::Budget::new(1000, usize::MAX, 0);
        let recv = RecvHalf::sharing(1000, Some(budget.part()));
        let mut cx = Context::from_waker(Waker::noop());
        recv.data(0, Bytes::from_static(b"abc")).unwrap();
        recv.data(1, Bytes::from_static(b"bcde")).unwrap();
        recv.data(7, Bytes::from_static(b"h")).unwrap();
        assert_eq!(budget.taken(), 6);
        assert!(recv.poll_next(&mut cx).is_ready());
        assert_eq!(budget.taken(), 6);

        recv.data(5, Bytes::from_static(b"fgh")).unwrap();
        assert!(recv.poll_next(&mut cx).is_ready());
        assert_eq!(budget.taken(), 3);
        assert!(recv.poll_next(&mut cx).is_pending());
        assert_eq!(budget.taken(), 0);

        recv.data(9, Bytes::from_static(b"j")).unwrap();
        recv.reset();
        assert_eq!(budget.taken(), 0);
    }

    async fn read_all(recv: &RecvHalf) -> (Vec<u8>, Received) {
        let mut got = Vec::new();
        loop {
            match recv.next().await.unwrap() {
                Received::Data(bytes) => got.extend_from_slice(&bytes),
                ended => return (got, ended),
            }
        }
    }

    /// Delivers up to `link_bytes`, limited by the window, evenly over one round trip.
    fn smooth_round(tuner: &mut WindowTuner, now: &mut Instant, link_bytes: u32) {
        let bytes = tuner.target().min(link_bytes);
        for _ in 0..10 {
            *now += RTT / 10;
            tuner.consume(bytes as usize / 10, RTT, *now);
        }
    }

    /// Target after 20 round trips on a link that delivers at most `link_bytes` per round trip.
    fn settled_target(link_bytes: u32) -> u32 {
        let mut tuner = WindowTuner::default();
        let mut now = Instant::now();
        tuner.consume(0, RTT, now);
        for _ in 0..20 {
            smooth_round(&mut tuner, &mut now, link_bytes);
        }
        tuner.target()
    }

    /// The smallest target once settled on a link that spends every other round repairing a loss.
    fn lossy_target(link_bytes: u32) -> u32 {
        let mut tuner = WindowTuner::default();
        let mut now = Instant::now();
        tuner.consume(0, RTT, now);
        let mut smallest = u32::MAX;
        for round in 0..40 {
            smooth_round(&mut tuner, &mut now, link_bytes);
            now += RTT;
            tuner.consume(link_bytes as usize / 10, RTT, now);
            if round >= 20 {
                smallest = smallest.min(tuner.target());
            }
        }
        smallest
    }

    #[test]
    fn receiver_puts_frames_in_order_and_drops_repeats() {
        let recv = RecvHalf::new(1000);
        recv.data(3, Bytes::from_static(b"def")).unwrap();
        recv.data(5, Bytes::from_static(b"fgh")).unwrap();
        recv.fin(8).unwrap();
        assert!(recv.lock().ready.len() == 0);
        recv.data(0, Bytes::from_static(b"abcd")).unwrap();
        recv.data(0, Bytes::from_static(b"abcd")).unwrap();
        assert_eq!(&recv.lock().ready.pop().unwrap()[..], b"abcdefgh");
    }

    #[test]
    fn receiver_allows_one_chunk_beyond_the_limit_and_rejects_more() {
        let recv = RecvHalf::new(1000);
        recv.data(999, vec![0; MAX_CHUNK_LEN].into()).unwrap();
        assert_eq!(
            recv.data(2000, vec![0; MAX_CHUNK_LEN].into()),
            Err(Violation)
        );
        assert_eq!(recv.data(u64::MAX, vec![0; 2].into()), Err(Violation));
        assert_eq!(recv.fin(10), Err(Violation), "bytes beyond the end");
    }

    #[test]
    fn scattered_frames_cannot_pile_up() {
        let recv = RecvHalf::new(1 << 20);
        let accepted = (1..)
            .take_while(|i| recv.data(i * 2, vec![0].into()).is_ok())
            .count();
        assert_eq!(accepted, MAX_GAPS);
    }

    #[tokio::test]
    async fn updates_are_batched_and_keep_the_window_open() {
        let recv = RecvHalf::new(400_000);
        recv.data(0, vec![0; 50_000].into()).unwrap();
        assert!(recv.next().await.is_some());
        assert_eq!(recv.update_due(400_000), None);
        recv.data(50_000, vec![0; 60_000].into()).unwrap();
        assert!(recv.next().await.is_some());
        assert_eq!(recv.update_due(400_000), Some(510_000));
        assert_eq!(recv.update_due(400_000), None);
        assert_eq!(recv.update_due(200_000), None, "shrinking grants nothing");
    }

    #[tokio::test]
    async fn reset_comes_after_the_bytes_before_it() {
        let recv = RecvHalf::new(1000);
        recv.data(0, Bytes::from_static(b"abc")).unwrap();
        recv.reset();
        assert_eq!(read_all(&recv).await, (b"abc".to_vec(), Received::Rst));
        assert_eq!(recv.next().await, None);
    }

    #[test]
    fn tuner_settles_at_four_times_the_link() {
        // 2.5, 4.5 and 20 Mbps over 600 ms.
        for per_rtt in [187_500, 337_500, 1_500_000] {
            let target = settled_target(per_rtt);
            assert!(target.abs_diff(per_rtt * 4) < 1000, "{per_rtt}: {target}");
        }
    }

    #[test]
    fn repairing_lost_packets_widens_the_window() {
        // 12 Mbps gets the whole allowance, and 2.5 Mbps only a fifth of it.
        assert!(lossy_target(900_000).abs_diff(7_200_000) < 1000);
        assert!(lossy_target(187_500).abs_diff(906_250) < 1000);
    }

    #[test]
    fn first_window_soon_shrinks_on_a_slow_link() {
        let mut tuner = WindowTuner::default();
        let mut now = Instant::now();
        tuner.consume(0, RTT, now);
        // 2.5 Mbps over 600 ms.
        for _ in 0..4 {
            smooth_round(&mut tuner, &mut now, 187_500);
        }
        assert!(tuner.target().abs_diff(750_000) < 1000);
    }

    #[test]
    fn window_shrinks_once_the_link_stays_slower() {
        let mut tuner = WindowTuner::default();
        let mut now = Instant::now();
        tuner.consume(0, RTT, now);
        for (rounds, link) in [(10, 1_500_000), (TUNER_ROUNDS + 8, 200_000)] {
            for _ in 0..rounds {
                smooth_round(&mut tuner, &mut now, link);
            }
        }
        assert!(tuner.target().abs_diff(800_000) < 1000);
    }

    #[test]
    fn tuner_stays_within_its_bounds() {
        assert_eq!(settled_target(1000), MIN_RECV_WINDOW);
        assert_eq!(settled_target(100_000_000), MAX_RECV_WINDOW);
    }
}
