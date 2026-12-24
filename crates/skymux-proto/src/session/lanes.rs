//! The open carriers of a session.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::Instant;

use super::link::{Link, FIRST_RTT, MIN_PIECE};
use crate::frame::{Frame, Network, MAX_CHUNK_LEN};
use crate::slots::Key;

/// Pieces a carrier's round trip is cut into.
const PIECES_PER_ROUND: u32 = 8;
/// Pieces that take less time than this only cost work.
pub(super) const PIECE_TIME: Duration = Duration::from_millis(5);
/// Ten packets, the first flight of a TCP connection, less what headers take.
const FIRST_FLIGHT: usize = 12 * 1024;
/// A connection that sent nothing for this long starts slowly again.
const FLIGHT_EXPIRES: Duration = Duration::from_secs(1);
/// How long reports say again what arrived on a carrier.
const REPEATS: Duration = Duration::from_secs(1);

/// In one block of memory, by id. There are few, and whatever goes out looks at all of them.
#[derive(Default)]
pub(super) struct Lanes(Vec<Lane>);

impl Lanes {
    fn position(&self, id: u32) -> Result<usize, usize> {
        self.0.binary_search_by_key(&id, |l| l.id)
    }

    /// Adds a carrier, in place of one with the same id.
    pub(super) fn insert(&mut self, lane: Lane) {
        match self.position(lane.id) {
            Ok(at) => self.0[at] = lane,
            Err(at) => self.0.insert(at, lane),
        }
    }

    pub(super) fn get(&self, id: u32) -> Option<&Lane> {
        self.position(id).ok().map(|at| &self.0[at])
    }

    pub(super) fn get_mut(&mut self, id: u32) -> Option<&mut Lane> {
        self.position(id).ok().map(|at| &mut self.0[at])
    }

    pub(super) fn remove(&mut self, id: u32) -> Option<Lane> {
        self.position(id).ok().map(|at| self.0.remove(at))
    }

    /// How many run over a network.
    pub(super) fn count(&self, network: Network) -> usize {
        self.iter().filter(|l| l.network == network).count()
    }

    /// Bytes on the way over a network, except where they no longer occupy its `link`: on stuck
    /// carriers, and behind a lost packet.
    pub(super) fn occupied(&self, network: Network, link: &Link, now: Instant) -> usize {
        let lanes = self.iter().filter(|l| l.network == network && !l.stalled);
        let (on_way, held_up) = lanes.fold((0, 0), |(on_way, held_up), l| {
            let stuck = link.is_stuck(l, now);
            let held = if stuck { l.in_flight } else { link.held_up(l) };
            (on_way + l.in_flight, held_up + held)
        });
        // Some of it may be on the link after all. Without this bound, a long queue makes room for
        // more, which makes it longer still.
        on_way - held_up.min(link.bulk_limit())
    }

    pub(super) fn iter(&self) -> std::slice::Iter<'_, Lane> {
        self.0.iter()
    }

    pub(super) fn iter_mut(&mut self) -> std::slice::IterMut<'_, Lane> {
        self.0.iter_mut()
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
    /// Counted frames that arrived here, and when the last one did.
    pub(super) received: u64,
    pub(super) received_at: Instant,
    /// How many of them the last report counted.
    pub(super) reported: u64,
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
            reported: 0,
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

    /// Whether something arrived that belongs in the next report. Reports repeat what is not old,
    /// because earlier ones may be stuck behind a lost packet.
    pub(super) fn heard_lately(&self, now: Instant) -> bool {
        self.received > self.reported || self.received > 0 && now - self.received_at < REPEATS
    }

    pub(super) fn is_silent(&self, now: Instant) -> bool {
        self.stalled || self.silent_at.is_some_and(|at| at <= now)
    }

    pub(super) fn is_late(&self, now: Instant) -> bool {
        self.stalled || self.late_at.is_some_and(|at| at <= now)
    }
}
