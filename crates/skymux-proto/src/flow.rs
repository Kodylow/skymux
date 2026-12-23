//! Per-stream credit, so one stalled stream never blocks the others on its carrier.
//!
//! Every stream starts with [`DEFAULT_STREAM_WINDOW`] bytes of credit each way. The receiver grants
//! more with `WindowUpdate` as it drains data, and the sender stops when its credit runs out.

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

use crate::frame::{DEFAULT_STREAM_WINDOW, MAX_CHUNK_LEN};

/// The least credit a `Data` frame uses. It bounds how many tiny frames fit in a window.
const MIN_FRAME_COST: usize = 256;
/// Frames that fit in `window` bytes of credit, plus the one that may overshoot it.
const fn frames_in(window: u32) -> usize {
    (window as usize + MAX_CHUNK_LEN) / MIN_FRAME_COST
}

/// The smallest window a receiver shrinks to on a slow link.
const MIN_RECV_WINDOW: u32 = 256 * 1024;
/// The largest window a receiver grows to: 600 ms at about 110 Mbps.
pub const MAX_RECV_WINDOW: u32 = 8 * 1024 * 1024;
/// How many of the latest round trips a [`WindowTuner`] looks back over.
const TUNER_ROUNDS: usize = 5;
/// Bytes per round trip at which a window fully covers a repair: 12 Mbps at 600 ms. On slower
/// links a larger window gains little speed and makes other streams wait longer.
const FULL_REPAIR_PER_RTT: f64 = 900_000.0;
/// Queue slots that hold any `Data` a peer within [`MAX_RECV_WINDOW`] can send, with spare slots
/// for the frames that end a stream.
pub const RECV_QUEUE_FRAMES: usize = frames_in(MAX_RECV_WINDOW) + 8;

/// Credit used by a `Data` frame with this many payload bytes.
pub fn frame_cost(payload_len: usize) -> u32 {
    payload_len.clamp(MIN_FRAME_COST, u32::MAX as usize) as u32
}

/// The sending side of one stream's window.
///
/// A sender may send one frame of up to [`MAX_CHUNK_LEN`] bytes whenever any credit is left, so
/// frames are never split to fit.
#[derive(Debug)]
pub struct SendCredit {
    available: AtomicI64,
    closed: AtomicBool,
    changed: Notify,
}

impl SendCredit {
    pub fn new(window: u32) -> Self {
        Self {
            available: AtomicI64::new(i64::from(window)),
            closed: AtomicBool::new(false),
            changed: Notify::new(),
        }
    }

    /// Waits until a frame may be sent. Cancel safe; only one task may wait at a time.
    pub async fn ready(&self) {
        while !self.closed.load(Ordering::Acquire) && self.available.load(Ordering::Acquire) <= 0 {
            self.changed.notified().await;
        }
    }

    pub fn consume(&self, payload_len: usize) {
        self.available
            .fetch_sub(i64::from(frame_cost(payload_len)), Ordering::AcqRel);
    }

    pub fn grant(&self, credit: u32) {
        self.available
            .fetch_add(i64::from(credit), Ordering::AcqRel);
        self.changed.notify_one();
    }

    /// Releases a waiting sender because the stream is over.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.changed.notify_one();
    }
}

/// The receiving side of one stream's window, shared by the carrier reader that queues frames and
/// the consumer that drains them.
#[derive(Debug)]
pub struct RecvWindow {
    granted: AtomicU64,
    received: AtomicU64,
    consumed: AtomicU64,
}

impl RecvWindow {
    pub fn new(window: u32) -> Self {
        Self {
            granted: AtomicU64::new(u64::from(window)),
            received: AtomicU64::new(0),
            consumed: AtomicU64::new(0),
        }
    }

    /// Records an arriving frame. Returns false if the peer sent more than it was granted.
    #[must_use]
    pub fn receive(&self, payload_len: usize) -> bool {
        let cost = u64::from(frame_cost(payload_len));
        let received = self.received.fetch_add(cost, Ordering::AcqRel) + cost;
        received <= self.granted.load(Ordering::Acquire) + MAX_CHUNK_LEN as u64
    }

    pub fn consume(&self, payload_len: usize) {
        self.consumed
            .fetch_add(u64::from(frame_cost(payload_len)), Ordering::AcqRel);
    }

    /// The credit to grant so the peer has `target` bytes open, or `None` while the difference is
    /// too small to be worth a frame.
    pub fn grant_due(&self, target: u32) -> Option<u32> {
        let open = self
            .granted
            .load(Ordering::Acquire)
            .saturating_sub(self.consumed.load(Ordering::Acquire));
        let missing = u64::from(target).saturating_sub(open) as u32;
        (missing > 0 && missing >= target / 4).then_some(missing)
    }

    /// Records a grant. Call it before the `WindowUpdate` can reach the peer.
    pub fn record_grant(&self, credit: u32) {
        self.granted.fetch_add(u64::from(credit), Ordering::AcqRel);
    }
}

/// What one round trip delivered.
#[derive(Clone, Copy, Debug)]
struct Round {
    per_rtt: f64,
    /// Whether data stopped for as long as resending a lost packet takes.
    paused: bool,
}

/// Sizes a receive window to twice what the link delivered in its best recent round trip.
///
/// Twice is enough to keep a smooth link full. More than that only queues in the modem, where it
/// delays every other stream. While most of the window arrives every round trip there is no such
/// queue, so the window grows faster to find the link's limit.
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
            // Holds the starting window until real rounds replace it.
            recent: [Round {
                per_rtt: f64::from(DEFAULT_STREAM_WINDOW) / 2.0,
                paused: false,
            }; TUNER_ROUNDS],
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

    /// Records consumed bytes. `min_rtt` must exclude queueing, or the window chases its own queue.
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
        let gain = if per_rtt > f64::from(self.target) * 0.75 {
            4.0
        } else {
            2.0
        };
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
        self.target =
            ((best * gain * (1.0 + repair)) as u32).clamp(MIN_RECV_WINDOW, MAX_RECV_WINDOW);
        self.round_start = Some(now);
        self.round_bytes = 0;
        self.longest_pause = Duration::ZERO;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RTT: Duration = Duration::from_millis(600);

    async fn is_ready(credit: &SendCredit) -> bool {
        tokio::time::timeout(Duration::from_millis(20), credit.ready())
            .await
            .is_ok()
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

    #[tokio::test]
    async fn sender_stops_at_zero_credit_and_resumes_on_grant() {
        let credit = SendCredit::new(1000);
        credit.consume(999);
        assert!(is_ready(&credit).await, "any credit left allows one frame");
        credit.consume(MAX_CHUNK_LEN);
        assert!(!is_ready(&credit).await);
        credit.grant(1000);
        assert!(
            !is_ready(&credit).await,
            "an overshoot must be repaid first"
        );
        credit.grant(MAX_CHUNK_LEN as u32);
        assert!(is_ready(&credit).await);
    }

    #[tokio::test]
    async fn closing_releases_a_waiting_sender() {
        let credit = SendCredit::new(0);
        assert!(!is_ready(&credit).await);
        credit.close();
        assert!(is_ready(&credit).await);
    }

    #[test]
    fn receiver_allows_one_frame_of_overshoot_and_rejects_more() {
        let window = RecvWindow::new(1000);
        assert!(window.receive(999));
        assert!(window.receive(MAX_CHUNK_LEN));
        assert!(!window.receive(MAX_CHUNK_LEN));
    }

    #[test]
    fn tiny_frames_cannot_outnumber_the_queue() {
        let window = RecvWindow::new(MAX_RECV_WINDOW);
        let accepted = (0..).take_while(|_| window.receive(1)).count();
        assert!(accepted < RECV_QUEUE_FRAMES);
    }

    #[test]
    fn grants_are_batched_and_restore_the_target() {
        let window = RecvWindow::new(400_000);
        assert!(window.receive(50_000));
        window.consume(50_000);
        assert_eq!(window.grant_due(400_000), None);
        assert!(window.receive(60_000));
        window.consume(60_000);
        assert_eq!(window.grant_due(400_000), Some(110_000));
        window.record_grant(110_000);
        assert_eq!(window.grant_due(400_000), None);
        assert_eq!(window.grant_due(200_000), None, "shrinking grants nothing");
    }

    #[test]
    fn tuner_settles_at_twice_the_link() {
        // 2.5, 4.5, 20 and 50 Mbps over 600 ms.
        for per_rtt in [187_500, 337_500, 1_500_000, 3_750_000] {
            let target = settled_target(per_rtt);
            assert!(target.abs_diff(per_rtt * 2) < 1000, "{per_rtt}: {target}");
        }
    }

    #[test]
    fn repairing_lost_packets_widens_the_window() {
        // 20 Mbps gets the whole allowance, and 2.5 Mbps only a fifth of it.
        assert!(lossy_target(1_500_000).abs_diff(6_000_000) < 1000);
        assert!(lossy_target(187_500).abs_diff(453_125) < 1000);
    }

    #[test]
    fn window_shrinks_once_the_link_stays_slower() {
        let mut tuner = WindowTuner::default();
        let mut now = Instant::now();
        tuner.consume(0, RTT, now);
        for (rounds, link) in [(10, 1_500_000), (TUNER_ROUNDS, 200_000)] {
            for _ in 0..rounds {
                smooth_round(&mut tuner, &mut now, link);
            }
        }
        assert!(tuner.target().abs_diff(400_000) < 1000);
    }

    #[test]
    fn tuner_stays_within_its_bounds() {
        assert_eq!(settled_target(1000), MIN_RECV_WINDOW);
        assert_eq!(settled_target(100_000_000), MAX_RECV_WINDOW);
    }
}
