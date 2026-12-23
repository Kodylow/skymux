use super::link::{FIRST_WINDOW, MIN_WINDOW};
use super::schedule::EAGER_BYTES;
use super::schedule::PAGE_LEVELS;
use super::schedule::PROBE_PIECES;
use super::*;
use crate::flow::{Received, RecvHalf};

const LINK: Duration = Duration::from_millis(300);
/// The same on ordinary Wi-Fi.
const NEAR: Duration = Duration::from_millis(20);

/// One queue that everybody's data waits in, like the one in a Wi-Fi router.
struct Router {
    rate: f64,
    free_at: Mutex<Instant>,
}

impl Router {
    fn new(rate: f64) -> Arc<Self> {
        Arc::new(Self {
            rate,
            free_at: Mutex::new(Instant::now()),
        })
    }

    /// When data that arrives now has left it.
    fn pass(&self, bytes: usize) -> Instant {
        let mut free_at = self.free_at.lock().unwrap();
        let took = Duration::from_secs_f64(bytes as f64 / self.rate);
        *free_at = (*free_at).max(Instant::now()) + took;
        *free_at
    }

    fn wait(&self) -> Duration {
        self.free_at
            .lock()
            .unwrap()
            .saturating_duration_since(Instant::now())
    }

    /// Someone else's download, which always has this many packets on the way.
    fn other_download(self: &Arc<Self>, packets: usize) {
        for _ in 0..packets {
            let router = self.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep_until(router.pass(1400) + 2 * NEAR).await;
                }
            });
        }
    }
}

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

    /// Adds a carrier to a relay nearby. What it sends goes through `there`, and the
    /// acknowledgements through `back`.
    fn near_lane(&self, lane: u32, there: &Arc<Router>, back: &Arc<Router>) {
        self.near.open_lane(lane);
        self.far.open_lane(lane);
        for forward in [true, false] {
            let (from, to) = if forward {
                (self.near.clone(), self.far.clone())
            } else {
                (self.far.clone(), self.near.clone())
            };
            let router = if forward { there } else { back }.clone();
            let recv = self.recv.clone();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(Instant, Frame)>();
            tokio::spawn(async move {
                let mut out = Vec::new();
                while from.next(lane, &mut out).await {
                    for frame in out.drain(..) {
                        let bytes = HEADER_LEN + frame.payload.len();
                        let _ = tx.send((router.pass(bytes) + NEAR, frame));
                    }
                }
            });
            tokio::spawn(async move {
                while let Some((at, frame)) = rx.recv().await {
                    tokio::time::sleep_until(at).await;
                    to.count_received(lane, &frame);
                    match frame.frame_type {
                        FrameType::Ack => {
                            to.acknowledge(frame.stream_id, frame.offset, frame.arrival());
                        }
                        FrameType::Data => {
                            recv.data(frame.offset, frame.payload).unwrap();
                        }
                        FrameType::Fin => recv.fin(frame.offset).unwrap(),
                        FrameType::Call => to.call_changed(frame.offset),
                        _ => {}
                    }
                }
            });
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
        let (recv, opens, copies) = (self.recv.clone(), self.opens.clone(), self.copies.clone());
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
                    FrameType::Ack => {
                        to.acknowledge(frame.stream_id, frame.offset, frame.arrival())
                    }
                    FrameType::LaneClosed => to.lane_closed(frame.stream_id, frame.offset),
                    FrameType::LaneStalled => to.lane_stalled(frame.stream_id, frame.offset),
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
    assert!(took < Duration::from_secs(10), "{took:?}");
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
        // Nobody notices the silence before this, and three of them are never given up.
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

/// Sends 5 MB through a router that carries 625 KB a second, and returns how long that took and how
/// long data waited in the router on average. Other people keep `others` packets of a download on
/// the way, and `uploads` packets on the way back, which carries 125 KB a second.
async fn download_through_router(
    others: usize,
    uploads: usize,
    call: bool,
) -> (Duration, Duration) {
    let router = Router::new(625_000.0);
    let back = Router::new(125_000.0);
    let pair = Pair::new();
    for lane in 0..8 {
        pair.near_lane(lane, &router, &back);
    }
    pair.near.probe();
    tokio::time::sleep(Duration::from_secs(1)).await;
    router.other_download(others);
    back.other_download(uploads);
    tokio::time::sleep(Duration::from_secs(1)).await;
    // The device is the far end, so the sender has to be told.
    pair.far.set_call(call);
    tokio::time::sleep(back.wait() + NEAR * 2).await;
    assert_eq!(pair.near.in_call(), call);
    let send = pair.near.stream(1, 1 << 24, None);
    let sent = body(5_000_000);
    let started = Instant::now();
    let mut waits = Vec::new();
    let transfer = async { tokio::join!(pair.receive(), write(&send, &sent)).0 };
    tokio::pin!(transfer);
    let got = loop {
        tokio::select! {
            got = &mut transfer => break got,
            () = tokio::time::sleep(Duration::from_millis(10)) => waits.push(router.wait()),
        }
    };
    let wait = waits.iter().sum::<Duration>() / waits.len() as u32;
    assert!(got == sent);
    (started.elapsed(), wait)
}

#[tokio::test(start_paused = true)]
async fn someone_elses_download_leaves_us_a_fair_share() {
    // 150 packets of theirs keep the queue at a third of a second.
    let (took, _) = download_through_router(150, 0, false).await;
    // 8 s without them, so 16 s is half of the link.
    assert!(took < Duration::from_secs(22), "{took:?}");
}

#[tokio::test(start_paused = true)]
async fn an_upload_does_not_slow_a_download() {
    // Acknowledgements wait for almost half a second, but the download has the link to itself.
    let (took, wait) = download_through_router(0, 40, false).await;
    assert!(took < Duration::from_secs(10), "{took:?}");
    assert!(wait < Duration::from_millis(100), "{wait:?}");
}

#[tokio::test(start_paused = true)]
async fn our_own_download_builds_no_queue() {
    let (took, wait) = download_through_router(0, 0, false).await;
    assert!(took < Duration::from_secs(9), "{took:?}");
    assert!(wait < Duration::from_millis(60), "{wait:?}");
}

#[tokio::test(start_paused = true)]
async fn a_busy_way_back_slows_a_download_during_a_call() {
    let (fast, _) = download_through_router(0, 40, false).await;
    let (took, wait) = download_through_router(0, 40, true).await;
    assert!(took > fast.mul_f64(1.3), "{took:?} {fast:?}");
    assert!(wait < Duration::from_millis(20), "{wait:?}");
}

#[tokio::test(start_paused = true)]
async fn a_download_stays_out_of_the_way_of_a_call() {
    let (took, wait) = download_through_router(0, 0, true).await;
    assert!(took < Duration::from_secs(14), "{took:?}");
    assert!(wait < Duration::from_millis(20), "{wait:?}");
}

#[tokio::test(start_paused = true)]
async fn the_newest_word_about_a_call_counts() {
    let outbox = Outbox::new(1 << 24, true);
    // The call ended, but that overtook the news that it began.
    outbox.call_changed(2);
    outbox.call_changed(1);
    assert!(!outbox.in_call());
    outbox.call_changed(3);
    assert!(outbox.in_call());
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

/// Everything `outbox` would send on `lane` without hearing anything back.
async fn all_from(outbox: &Outbox, lane: u32) -> Vec<Frame> {
    let mut all = Vec::new();
    let mut out = Vec::new();
    let wait = Duration::from_millis(10);
    while tokio::time::timeout(wait, outbox.next(lane, &mut out))
        .await
        .is_ok()
    {
        all.append(&mut out);
    }
    all
}

#[tokio::test(start_paused = true)]
async fn page_goes_before_a_download_that_fills_the_link() {
    let outbox = Outbox::new(1 << 24, true);
    outbox.open_lane(0);
    let download = outbox.stream(1, 1 << 24, None);
    download.write(body(1 << 20).into()).unwrap();
    let sent = all_from(&outbox, 0).await;
    let bytes: usize = sent.iter().map(|f| f.payload.len()).sum();
    let most = FIRST_WINDOW * 3 / 2;
    assert!((FIRST_WINDOW..most).contains(&bytes), "{bytes}");
    let page = outbox.stream(2, 1 << 24, None);
    page.write(body(20_000).into()).unwrap();
    tokio::time::sleep(LINK).await;
    outbox.acknowledge(0, sent.len() as u64, None);
    let sent = all_from(&outbox, 0).await;
    assert!(sent[..3].iter().all(|f| f.stream_id == 2));
}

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
            lanes: Vec::from_iter((0..lanes).map(|id| Lane::new(id, now))),
            ids: Slots::default(),
        }
    }

    fn send(&mut self, lane: usize, at: Instant) {
        let id = self.ids.insert(());
        self.lanes[lane].sending(id, Self::PIECE, &mut self.link, at);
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
    (0..PROBE_PIECES).for_each(|lane| seen.send(lane, start));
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
    (0..PROBE_PIECES).for_each(|lane| seen.send(lane, start));
    // The 91 ms that 0.36 Mbps takes for each piece.
    let took = |lane: usize| Duration::from_millis(91) * lane as u32;
    for (i, lane) in [3, 5, 1, 0, 2, 4].into_iter().enumerate() {
        let rtt = 2 * LINK + took(PROBE_PIECES + i);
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
    assert_eq!(
        limits_after_burst(45_000.0, &Vec::from_iter(0..16)).0,
        MIN_WINDOW
    );
}

#[tokio::test(start_paused = true)]
async fn connections_that_accept_everything_still_share_a_page() {
    let outbox = Outbox::new(1 << 24, true);
    (0..8).for_each(|lane| outbox.open_lane(lane));
    let page = outbox.stream(1, 1 << 24, None);
    page.write(body(200_000).into()).unwrap();
    let mut writers = Vec::new();
    for lane in 0..8 {
        let outbox = outbox.clone();
        writers.push(tokio::spawn(
            async move { all_from(&outbox, lane).await.len() },
        ));
    }
    let mut used = 0;
    for writer in writers {
        let pieces = writer.await.unwrap();
        // A quarter of the 80 KB a page may have on the way, and the piece that crosses it.
        assert!(pieces <= 6, "{pieces} on one connection");
        used += usize::from(pieces > 0);
    }
    assert!(used >= 4, "only {used} connections used");
}

#[tokio::test(start_paused = true)]
async fn padding_is_sent_only_while_nobody_waits() {
    let outbox = Outbox::new(1 << 24, true);
    (0..4).for_each(|lane| outbox.open_lane(lane));
    let page = outbox.stream(1, 1 << 24, None);
    outbox.probe();
    assert!(all_from(&outbox, 0).await.is_empty());
    drop(page);
    let mut padding = 0;
    for lane in 0..4 {
        let sent = all_from(&outbox, lane).await;
        assert!(sent.iter().all(|f| f.frame_type == FrameType::Padding));
        padding += sent.len();
    }
    assert_eq!(padding, PROBE_PIECES);
}

/// Answers the padding on four carriers, each `gap` after the one before, and returns how many
/// pieces of padding were sent in all.
async fn padding_sent(gap: Duration) -> usize {
    let outbox = Outbox::new(1 << 24, true);
    (0..4).for_each(|lane| outbox.open_lane(lane));
    outbox.probe();
    let mut counts = [0; 4];
    loop {
        let before: usize = counts.iter().sum();
        for (lane, count) in counts.iter_mut().enumerate() {
            *count += all_from(&outbox, lane as u32).await.len();
        }
        if counts.iter().sum::<usize>() == before {
            return before;
        }
        tokio::time::sleep(2 * LINK).await;
        for (lane, count) in counts.iter().enumerate() {
            outbox.acknowledge(lane as u32, *count as u64, None);
            tokio::time::sleep(gap).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn an_unclear_probe_is_repeated_once() {
    assert_eq!(padding_sent(Duration::ZERO).await, PROBE_PIECES);
    let late = Duration::from_millis(200);
    assert_eq!(padding_sent(late).await, 2 * PROBE_PIECES);
}

#[tokio::test(start_paused = true)]
async fn small_replies_go_out_one_after_the_other() {
    let outbox = Outbox::new(1 << 24, true);
    outbox.open_lane(0);
    let streams: Vec<_> = (1..=3)
        .map(|id| {
            let send = outbox.stream(id, 1 << 24, None);
            send.write(body(15_000).into()).unwrap();
            send
        })
        .collect();
    let sent = all_from(&outbox, 0).await;
    let order: Vec<u32> = sent.iter().map(|f| f.stream_id).collect();
    assert!(order.is_sorted(), "{order:?}");
    drop(streams);
}

#[tokio::test(start_paused = true)]
async fn carrier_the_other_end_hears_nothing_from_is_avoided_until_it_speaks() {
    let outbox = Outbox::new(1 << 24, true);
    outbox.open_lane(0);
    outbox.open_lane(1);
    let first = outbox.stream(1, 1 << 24, None);
    first.write(body(5000).into()).unwrap();
    assert!(!all_from(&outbox, 0).await.is_empty());
    outbox.lane_stalled(0, 0);
    let second = outbox.stream(2, 1 << 24, None);
    second.write(body(5000).into()).unwrap();
    assert!(all_from(&outbox, 0).await.is_empty());
    let ids: Vec<u32> = all_from(&outbox, 1)
        .await
        .iter()
        .map(|f| f.stream_id)
        .collect();
    assert!(ids.contains(&1) && ids.contains(&2), "{ids:?}");
    outbox.count_received(0, &Frame::ping(1, 1));
    let third = outbox.stream(3, 1 << 24, None);
    third.write(body(5000).into()).unwrap();
    assert!(!all_from(&outbox, 0).await.is_empty());
}

#[tokio::test]
async fn an_end_that_acknowledges_nothing_cannot_fill_memory() {
    let outbox = Outbox::new(1 << 24, true);
    outbox.open_lane(1);
    let mut out = Vec::new();
    for sid in 0..=MAX_UNACKNOWLEDGED as u32 {
        outbox.send(Frame::rst(sid));
        if sid % 1000 == 0 {
            assert!(outbox.next(1, &mut out).await);
            out.clear();
        }
    }
    assert!(!outbox.next(1, &mut out).await);
}

/// Two carriers on a link without delay, where acknowledgements wait longer than data travels.
#[tokio::test(start_paused = true)]
async fn waiting_acknowledgements_do_not_look_like_a_slow_link() {
    let near = Outbox::new(1 << 26, false);
    let far = Outbox::new(1 << 26, true);
    for (from, to) in [(&near, &far), (&far, &near)] {
        for lane in 0..2 {
            from.open_lane(lane);
            to.open_lane(lane);
            let (from, to) = (from.clone(), to.clone());
            tokio::spawn(async move {
                let mut out = Vec::new();
                while from.next(lane, &mut out).await {
                    tokio::time::sleep(Duration::from_micros(100)).await;
                    for frame in out.drain(..) {
                        to.count_received(lane, &frame);
                        if frame.frame_type == FrameType::Ack {
                            to.acknowledge(frame.stream_id, frame.offset, frame.arrival());
                        }
                    }
                }
            });
        }
    }
    let upload = near.stream(1, 1 << 26, None);
    let start = Instant::now();
    for _ in 0..200 {
        upload.write(body(128 * 1024).into()).unwrap();
        upload.ready().await;
    }
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
}

/// A connection that was silent for a while must not look full for good, or everything stops.
#[tokio::test(start_paused = true)]
async fn pieces_of_a_closed_stream_leave_no_trace() {
    let outbox = Outbox::new(1 << 24, true);
    (0..2).for_each(|lane| outbox.open_lane(lane));
    let page = outbox.stream(1, 1 << 24, None);
    page.write(body(40_000).into()).unwrap();
    let sent = all_from(&outbox, 0).await.len();
    assert!(outbox.in_flight(0) > 0);
    page.close();
    tokio::time::sleep(Duration::from_secs(10)).await;
    all_from(&outbox, 1).await;
    outbox.acknowledge(0, sent as u64, None);
    assert_eq!(outbox.in_flight(0), 0);
}

/// Large transfers wait for a link that holds little. The end of a page does not.
#[tokio::test(start_paused = true)]
async fn a_long_page_stays_a_page() {
    for (is_page, urgent) in [(false, false), (true, true)] {
        let outbox = Outbox::new(1 << 24, true);
        let stream = outbox.stream(1, 1 << 24, None);
        if is_page {
            stream.mark_as_page();
        }
        let mut st = outbox.lock();
        let sent = st.streams.get_mut(stream.key).unwrap();
        sent.recent = 1 << 21;
        assert_eq!(sent.level() < PAGE_LEVELS, urgent);
    }
}

/// Every unacknowledged frame and open stream keeps one of these. Look for a field that belongs in
/// a box, or a smaller type, before raising a limit.
#[test]
fn rows_stay_small() {
    use super::schedule::{Item, OutStream};
    assert!(size_of::<Item>() <= 96, "{}", size_of::<Item>());
    assert!(size_of::<OutStream>() <= 176, "{}", size_of::<OutStream>());
}
