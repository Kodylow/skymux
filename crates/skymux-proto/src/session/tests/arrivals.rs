//! What the sender makes of arrivals written out by hand.

use super::super::link::{Link, FIRST_WINDOW, MIN_WINDOW};
use super::super::schedule::PROBE_PIECES;
use super::super::*;
use super::{LINK, NEAR};

/// Several carriers seen from the sender, with arrivals written out by hand.
struct Arrivals {
    link: Link,
    lanes: Vec<Lane>,
    ids: Slots<()>,
}

impl Arrivals {
    const PIECE: usize = 4 * 1024;

    fn new(lanes: u32) -> Self {
        let now = Instant::now();
        Self {
            link: Link::new(now),
            lanes: Vec::from_iter((0..lanes).map(|id| Lane::new(id, Network::Main, now))),
            ids: Slots::default(),
        }
    }

    fn send(&mut self, lane: usize, at: Instant) {
        let id = self.ids.insert(());
        self.lanes[lane].sending(id, Self::PIECE, self.link.sending(at), at);
    }

    /// The oldest piece of a carrier arrives, and took `rtt` there and back.
    fn arrive(&mut self, lane: usize, rtt: Duration) {
        self.arrive_at(lane, rtt, None);
    }

    /// The same, with the time of its arrival on the other end's clock.
    fn arrive_at(&mut self, lane: usize, rtt: Duration, clock: Option<Duration>) {
        let l = &mut self.lanes[lane];
        let sent = l.sent.pop_front().unwrap();
        l.delivered(Self::PIECE, sent.at + rtt);
        let acked = Acked {
            lane: lane as u32,
            sent,
            rtt,
            clock,
            oldest_at: sent.at,
            bytes: Self::PIECE,
            in_flight: self.lanes.iter().map(|l| l.in_flight).sum(),
            lanes: self.lanes.len(),
        };
        self.link.acknowledged(&acked, sent.at + rtt);
    }
}

/// Twice what 2.5 Mbps holds on the way makes the first page during a download wait for seconds.
#[tokio::test(start_paused = true)]
async fn two_pieces_that_arrive_together_do_not_make_a_link_fast() {
    let mut seen = Arrivals::new(8);
    let start = Instant::now();
    (0..6).for_each(|lane| seen.send(lane, start));
    // The first three come 4 ms apart, and the rest at the 13 ms that 2.5 Mbps takes.
    for (lane, ms) in [0, 4, 8, 21, 34, 47].into_iter().enumerate() {
        seen.arrive(lane, 2 * LINK + Duration::from_millis(ms));
    }
    let limit = seen.link.bulk_limit();
    assert!((150_000..350_000).contains(&limit), "{limit}");
}

/// Every carrier brings its own reports, so they come in any order.
#[tokio::test(start_paused = true)]
async fn reports_out_of_order_do_not_make_a_link_fast() {
    let mut seen = Arrivals::new(8);
    let start = Instant::now();
    (0..6).for_each(|lane| seen.send(lane, start));
    // The 91 ms that 0.36 Mbps takes for each piece.
    let took = |lane: usize| Duration::from_millis(91) * lane as u32;
    for (i, lane) in [3, 5, 1, 0, 2, 4].into_iter().enumerate() {
        let rtt = 2 * LINK + took(6 + i);
        seen.arrive_at(lane, rtt, Some(LINK + took(lane)));
    }
    let limit = seen.link.bulk_limit();
    assert!(limit <= FIRST_WINDOW * 3 / 2, "{limit}");
}

/// One carrier loses a packet of every piece. The other delivers what was sent later, which shows
/// that the first one's piece has left the link.
#[tokio::test(start_paused = true)]
async fn pieces_behind_a_lost_packet_make_room_on_a_link_that_loses_a_lot() {
    let mut seen = Arrivals::new(8);
    let start = Instant::now();
    // A slow link first, so that a queue shows and ends the start.
    (0..24).for_each(|i| seen.send(i % 8, start));
    for i in 0..24 {
        seen.arrive(i % 8, 2 * LINK + Duration::from_millis(100) * i as u32);
    }
    let mut held_up = Vec::new();
    for round in 0..40 {
        let at = start + 4 * LINK * (round + 2);
        seen.send(0, at);
        seen.send(1, at + LINK);
        seen.arrive(1, 2 * LINK);
        held_up.push(seen.link.held_up(&seen.lanes[0]));
        seen.arrive(0, 4 * LINK);
    }
    // One loss says little about a link.
    assert_eq!(held_up[0], 0);
    assert_eq!(held_up[39], Arrivals::PIECE);
    // What nothing has overtaken may still be on its way.
    seen.send(0, start + 400 * LINK);
    assert_eq!(seen.link.held_up(&seen.lanes[0]), 0);
}

/// Sends pieces at once over a link of `rate` bytes a second, and returns what large transfers and
/// pages may have on the way afterwards. They arrive in the order `arrival` gives.
fn limits_after_burst(rate: f64, arrival: &[usize]) -> (usize, usize) {
    let mut seen = Arrivals::new(8);
    let start = Instant::now();
    (0..arrival.len()).for_each(|i| seen.send(i % 8, start));
    for (i, piece) in arrival.iter().enumerate() {
        let carried = ((i + 1) * Arrivals::PIECE) as f64 / rate;
        seen.arrive(piece % 8, 2 * LINK + Duration::from_secs_f64(carried));
    }
    (seen.link.bulk_limit(), seen.link.page_limit())
}

#[tokio::test(start_paused = true)]
async fn a_short_burst_tells_a_fast_link_from_a_slow_one() {
    let in_order = Vec::from_iter(0..PROBE_PIECES);
    // 2.5 Mbps holds 190 KB in 600 ms. More would only make new connections wait behind it.
    let (bulk, page) = limits_after_burst(312_500.0, &in_order);
    assert!((150_000..300_000).contains(&bulk), "{bulk}");
    assert_eq!(page, usize::MAX);
    // 20 Mbps holds 1.5 MB.
    let (bulk, _) = limits_after_burst(2_500_000.0, &in_order);
    assert!(bulk > 1_200_000, "{bulk}");
    // 0.36 Mbps holds 27 KB in 600 ms.
    let (bulk, _) = limits_after_burst(45_000.0, &in_order);
    assert!(bulk <= FIRST_WINDOW * 3 / 2, "{bulk}");
    // Even if the first piece to arrive was not the first one sent.
    let (_, page) = limits_after_burst(45_000.0, &[3, 5, 1, 0, 2, 4]);
    assert!(page <= FIRST_WINDOW * 3 / 2, "{page}");
    let (bulk, _) = limits_after_burst(45_000.0, &Vec::from_iter(0..16));
    assert!(bulk <= MIN_WINDOW, "{bulk}");
}

/// On a link near by, a page is over before a queue shows.
#[tokio::test(start_paused = true)]
async fn a_large_transfer_near_by_makes_room_for_others_at_once() {
    let mut seen = Arrivals::new(8);
    let start = Instant::now();
    (0..8).for_each(|lane| seen.send(lane, start));
    (0..8).for_each(|lane| seen.arrive(lane, 2 * NEAR));
    let [page, download] = [(); 2].map(|()| Some(seen.ids.insert(())));
    let full = seen.link.bulk_limit();
    let mut limit_after = |sender, time| {
        seen.link.sends_page(sender, start);
        seen.link.largest_limit(download, start + time)
    };
    assert!(limit_after(page, NEAR) < full / 2);
    assert_eq!(limit_after(page, 20 * NEAR), full);
    assert_eq!(limit_after(download, NEAR), full, "its own start");
}
