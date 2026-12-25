//! Decides what one direction of the link carries next, and when it arrives.

use super::recording::Track;
use bytes::Bytes;
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// What the link adds to each piece of a split connection.
const HEADER_BYTES: usize = 60;
/// How far the link may run ahead of the clock. Waking up for every packet would cost more
/// processor time than fast links leave.
const AHEAD: f64 = 0.001;

/// A piece of a connection that equipment on the plane has split.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Piece {
    Open(std::net::SocketAddrV4),
    Data(Bytes),
    End,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Item {
    Packet(Vec<u8>),
    Piece(u32, Piece),
}

impl Item {
    fn len(&self) -> usize {
        match self {
            Self::Packet(p) => p.len(),
            Self::Piece(_, Piece::Data(d)) => d.len() + HEADER_BYTES,
            Self::Piece(..) => HEADER_BYTES,
        }
    }
}

struct Arrival {
    at: f64,
    order: u64,
    item: Item,
}

impl Ord for Arrival {
    /// The earliest is the greatest, because a heap hands out its greatest.
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .at
            .total_cmp(&self.at)
            .then(other.order.cmp(&self.order))
    }
}
impl PartialOrd for Arrival {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for Arrival {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for Arrival {}

struct Waiting {
    /// One queue for all packets, or, where TCP is split, one for each connection and each pair of
    /// addresses. They take turns.
    lanes: HashMap<u64, VecDeque<Item>>,
    turns: VecDeque<u64>,
    packet_bytes: usize,
    free_at: f64,
    /// Nothing in a lane overtakes what was sent before it.
    last_arrival: HashMap<(u64, bool), f64>,
    /// Split connections to the far relay.
    far: std::collections::HashSet<u64>,
    random: u64,
    sent: u64,
}

#[derive(Default)]
pub struct Counters {
    pub bytes: AtomicU64,
    pub lost: AtomicU64,
    pub queue_full: AtomicU64,
}

/// One direction of the link.
pub struct Direction {
    pub is_down: bool,
    /// Address of a relay that is farther away than the websites, and by how many seconds one way.
    pub detour: Option<([u8; 4], f64)>,
    track: Track,
    start: Instant,
    from: f64,
    waiting: Mutex<Waiting>,
    more: Condvar,
    arriving: Mutex<BinaryHeap<Arrival>>,
    sooner: Condvar,
    stop: AtomicBool,
    pub counters: Counters,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Direction {
    pub fn new(track: Track, start: Instant, from: Duration, seed: u64) -> Self {
        Self {
            is_down: seed % 2 == 1,
            detour: None,
            track,
            start,
            from: from.as_secs_f64(),
            waiting: Mutex::new(Waiting {
                lanes: HashMap::new(),
                turns: VecDeque::new(),
                packet_bytes: 0,
                free_at: 0.0,
                last_arrival: HashMap::new(),
                far: Default::default(),
                random: seed,
                sent: 0,
            }),
            more: Condvar::new(),
            arriving: Mutex::default(),
            sooner: Condvar::new(),
            stop: AtomicBool::new(false),
            counters: Counters::default(),
        }
    }

    fn now(&self) -> f64 {
        self.start.elapsed().as_secs_f64() + self.from
    }

    pub fn push(&self, lane: u64, item: Item) {
        let mut w = lock(&self.waiting);
        if let Item::Packet(p) = &item {
            if w.packet_bytes + p.len() > self.track.queue_bytes() {
                self.counters.queue_full.fetch_add(1, Relaxed);
                return;
            }
            w.packet_bytes += p.len();
        }
        let queue = w.lanes.entry(lane).or_default();
        if let Item::Piece(c, p) = &item {
            match p {
                Piece::Open(to) => skymux_proto::trace::note(format_args!("o {c} {to}")),
                Piece::Data(d) => skymux_proto::trace::note(format_args!(
                    "{} {c} {}",
                    if self.is_down { 'p' } else { 'u' },
                    d.len()
                )),
                Piece::End => {}
            }
        }
        queue.push_back(item);
        if queue.len() == 1 {
            w.turns.push_back(lane);
        }
        drop(w);
        self.more.notify_one();
    }

    /// Marks a split connection as one to the far relay.
    pub fn goes_far(&self, lane: u64) {
        lock(&self.waiting).far.insert(lane);
    }

    pub fn stop(&self) {
        self.stop.store(true, Relaxed);
        self.more.notify_all();
        self.sooner.notify_all();
    }

    /// Puts what waits on the link, one after the other, until [`Self::stop`].
    pub fn send_loop(&self) {
        let mut w = lock(&self.waiting);
        while !self.stop.load(Relaxed) {
            let now = self.now();
            if w.turns.is_empty() {
                w = self.more.wait(w).unwrap_or_else(|e| e.into_inner());
                continue;
            }
            if w.free_at > now + AHEAD {
                let pause = Duration::from_secs_f64(w.free_at - now);
                drop(w);
                std::thread::sleep(pause.min(Duration::from_millis(100)));
                w = lock(&self.waiting);
                continue;
            }
            if let Some(arrival) = self.send_next(&mut w, now) {
                lock(&self.arriving).push(arrival);
                self.sooner.notify_one();
            }
        }
    }

    /// Sends the next item. Returns nothing if it is lost.
    fn send_next(&self, w: &mut Waiting, now: f64) -> Option<Arrival> {
        let lane = w.turns.pop_front()?;
        let queue = w.lanes.get_mut(&lane)?;
        let item = queue.pop_front()?;
        if queue.is_empty() {
            w.lanes.remove(&lane);
        } else {
            w.turns.push_back(lane);
        }
        let len = item.len();
        self.counters.bytes.fetch_add(len as u64, Relaxed);
        w.free_at = self.track.sent(w.free_at.max(now), len);
        let sent = w.free_at;
        let far = w.far.contains(&lane)
            || matches!((&item, self.detour), (Item::Packet(p), Some((relay, _)))
                if p.get(12..16) == Some(&relay) || p.get(16..20) == Some(&relay));
        let extra = self.detour.filter(|_| far).map_or(0.0, |(_, s)| s);
        let one_way = |t| match item {
            Item::Packet(_) => self.track.one_way(t) + extra,
            Item::Piece(..) => self.track.one_way_split(t) + extra,
        };
        let mut at = sent + one_way(sent);
        let mut lost = self.track.loses(sent, next_unit(&mut w.random));
        if lost {
            self.counters.lost.fetch_add(1, Relaxed);
        }
        if let Item::Packet(p) = &item {
            w.packet_bytes -= p.len();
            if lost {
                return None;
            }
        }
        // Equipment that splits TCP notices a loss after a round trip and sends the piece again.
        let mut again = sent;
        while lost {
            again += 2.0 * one_way(again).max(0.005);
            w.free_at = self.track.sent(w.free_at, len);
            at = again + one_way(again);
            lost = self.track.loses(again, next_unit(&mut w.random));
        }
        w.sent += 1;
        let last = w.last_arrival.entry((lane, far)).or_default();
        *last = last.max(at);
        let arrival = Arrival {
            at: *last,
            order: w.sent,
            item,
        };
        if w.sent.is_multiple_of(4096) {
            w.last_arrival.retain(|_, at| *at > now);
        }
        Some(arrival)
    }

    /// Hands over what arrives, when it arrives, until [`Self::stop`].
    pub fn arrive_loop(&self, mut take: impl FnMut(Item)) {
        let mut heap = lock(&self.arriving);
        while !self.stop.load(Relaxed) {
            let wait = heap.peek().map(|a| a.at - self.now());
            heap = match wait {
                Some(wait) if wait <= 0.0 => {
                    let arrival = heap.pop();
                    drop(heap);
                    if let Some(a) = arrival {
                        if let Item::Piece(c, Piece::Data(d)) = &a.item {
                            skymux_proto::trace::note(format_args!(
                                "{} {c} {}",
                                if self.is_down { 'd' } else { 'g' },
                                d.len()
                            ));
                        }
                        take(a.item);
                    }
                    lock(&self.arriving)
                }
                Some(wait) => {
                    let wait = Duration::from_secs_f64(wait);
                    let woken = self.sooner.wait_timeout(heap, wait);
                    woken.unwrap_or_else(|e| e.into_inner()).0
                }
                None => self.sooner.wait(heap).unwrap_or_else(|e| e.into_inner()),
            };
        }
    }
}

/// SplitMix64, scaled to `0.0..1.0`.
fn next_unit(state: &mut u64) -> f64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    (z >> 11) as f64 / (1u64 << 53) as f64
}

#[cfg(test)]
mod tests {
    use super::super::Recording;
    use super::*;

    /// 8 Mbps, a round trip of 100 ms, and nothing arrives between 200 and 300 ms.
    fn link() -> Direction {
        let line = r#"{"schema":"skymux.link-recording.v1","id":"a","kind":"test","seconds":10,"step_ms":100,"down_mbps":[8],"up_mbps":[8],"rtt_ms":[100],"loss_down":[0],"loss_up":[0],"outages_down":[[200,100]],"queue_ms":100,"splits_tcp":true}"#;
        let recording = Recording::parse_all(line).unwrap().remove(0);
        let track = Track::new(&recording, true);
        Direction::new(track, Instant::now(), Duration::ZERO, 1)
    }

    fn data(len: usize) -> Piece {
        Piece::Data(vec![0; len].into())
    }

    fn sent_at(link: &Direction, now: f64) -> Option<(f64, Item)> {
        let arrival = link.send_next(&mut lock(&link.waiting), now)?;
        Some((arrival.at, arrival.item))
    }

    fn near(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-6, "{a} is not {b}");
    }

    #[test]
    fn connections_take_turns() {
        let link = link();
        for conn in [1, 1, 1, 2] {
            link.push(conn, Item::Piece(conn as u32, data(940)));
        }
        let order: Vec<_> = (0..4)
            .map(|_| match sent_at(&link, 0.0).unwrap() {
                (at, Item::Piece(conn, _)) => (conn, (at * 1000.0).round()),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(order, [(1, 51.0), (2, 52.0), (1, 53.0), (1, 54.0)]);
    }

    #[test]
    fn a_lost_packet_is_gone_but_a_split_connection_gets_its_data_later_and_in_order() {
        let link = link();
        link.push(0, Item::Packet(vec![0; 1000]));
        assert_eq!(sent_at(&link, 0.22), None);
        link.push(1, Item::Piece(1, data(940)));
        link.push(1, Item::Piece(1, Piece::End));
        // Sent again after 100 ms, when the outage is over.
        let (at, _) = sent_at(&link, 0.25).unwrap();
        near(at, 0.251 + 0.1 + 0.05);
        let (end, item) = sent_at(&link, 0.31).unwrap();
        assert_eq!(item, Item::Piece(1, Piece::End));
        near(end, at);
    }

    #[test]
    fn packets_that_find_the_queue_full_are_dropped() {
        let link = link();
        for _ in 0..200 {
            link.push(0, Item::Packet(vec![0; 1000]));
        }
        // 100 ms at 8 Mbps is 100 packets.
        assert_eq!(link.counters.queue_full.load(Relaxed), 100);
    }
}
