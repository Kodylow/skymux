use super::link::{FIRST_WINDOW, START_PIECE};
use super::schedule::EAGER_BYTES;
use super::schedule::PAGE_LEVELS;
use super::schedule::PROBE_PIECES;
use super::*;
use crate::flow::{Received, RecvHalf};

mod arrivals;
mod two_networks;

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
        self.near.open_lane(lane, Network::Main);
        self.far.open_lane(lane, Network::Main);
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
                            to.acknowledge(&frame);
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
        self.near.open_lane(lane, Network::Main);
        self.far.open_lane(lane, Network::Main);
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
                    FrameType::Ack => to.acknowledge(&frame),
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
    let send = pair.near.stream(
        1,
        1 << 24,
        Some(Frame::open(1, "a", 443, Purpose::Ordinary)),
    );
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
    let send = pair.near.stream(
        1,
        1 << 24,
        Some(Frame::open(1, "a", 443, Purpose::Ordinary)),
    );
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
    let send = pair.near.stream(
        1,
        1 << 20,
        Some(Frame::open(1, "a", 443, Purpose::Ordinary)),
    );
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
    crowded: bool,
) -> (Duration, Duration) {
    let router = Router::new(625_000.0);
    let back = Router::new(125_000.0);
    let pair = Pair::new();
    for lane in 0..8 {
        pair.near_lane(lane, &router, &back);
    }
    pair.near.probe(Network::Main);
    tokio::time::sleep(Duration::from_secs(1)).await;
    router.other_download(others);
    back.other_download(uploads);
    tokio::time::sleep(Duration::from_secs(1)).await;
    // The device is the far end, so the sender has to be told.
    pair.far.set_call(call);
    tokio::time::sleep(back.wait() + NEAR * 2).await;
    assert_eq!(pair.near.in_call(), call);
    for lane in 0..8 {
        pair.near.lane_crowded(lane, crowded);
    }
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
    let (took, _) = download_through_router(150, 0, false, false).await;
    // 8 s without them, so 16 s is half of the link.
    assert!(took < Duration::from_secs(22), "{took:?}");
}

#[tokio::test(start_paused = true)]
async fn a_long_queue_of_someone_else_leaves_us_a_fair_share() {
    // 400 packets of theirs take 0.9 s, which looks like a link far away.
    let (took, _) = download_through_router(400, 0, false, true).await;
    assert!(took < Duration::from_secs(16), "{took:?}");
}

#[tokio::test(start_paused = true)]
async fn a_crowd_counts_only_the_connections_there_are() {
    let near = Pair::new().near;
    let crowded = || {
        let mut st = near.lock();
        st.networks.get_mut(Network::Main).link.share.is_open(false)
    };
    for lane in 0..3 {
        near.open_lane(lane, Network::Main);
        near.lane_crowded(lane, true);
    }
    assert!(crowded());
    // New ones start without a crowd.
    (3..6).for_each(|lane| near.open_lane(lane, Network::Main));
    assert!(!crowded());
    near.close_lane(5);
    assert!(crowded());
    near.lane_closed(4, 0);
    (0..3).for_each(|lane| near.close_lane(lane));
    assert!(!crowded());
    near.close_lane(3);
    near.open_lane(6, Network::Main);
    assert!(!crowded());
}

#[tokio::test(start_paused = true)]
async fn an_upload_does_not_slow_a_download() {
    // Acknowledgements wait for almost half a second, but the download has the link to itself.
    let (took, wait) = download_through_router(0, 40, false, false).await;
    assert!(took < Duration::from_secs(10), "{took:?}");
    assert!(wait < Duration::from_millis(100), "{wait:?}");
}

#[tokio::test(start_paused = true)]
async fn an_upload_on_a_slow_link_builds_no_long_queue() {
    // 0.25 Mbps, which nobody told the sender. Every carrier soon waits in the same queue, and that
    // must not look like carriers that stopped working.
    let router = Router::new(31_250.0);
    let back = Router::new(1_000_000.0);
    let pair = Pair::new();
    for lane in 0..8 {
        pair.near_lane(lane, &router, &back);
    }
    let send = pair.near.stream(1, 1 << 24, None);
    let sent = body(300_000);
    let mut longest = Duration::ZERO;
    let transfer = async { tokio::join!(pair.receive(), write(&send, &sent)).0 };
    tokio::pin!(transfer);
    let got = loop {
        tokio::select! {
            got = &mut transfer => break got,
            () = tokio::time::sleep(Duration::from_millis(10)) => longest = longest.max(router.wait()),
        }
    };
    assert!(got == sent);
    // Most of this is the experiment that looks for other people's downloads.
    assert!(longest < Duration::from_millis(2500), "{longest:?}");
    let copies = *pair.copies.lock().unwrap();
    assert!(copies < sent.len() * 11 / 10, "{copies} bytes sent");
}

#[tokio::test(start_paused = true)]
async fn our_own_download_builds_no_queue() {
    let (took, wait) = download_through_router(0, 0, false, false).await;
    assert!(took < Duration::from_secs(9), "{took:?}");
    assert!(wait < Duration::from_millis(60), "{wait:?}");
}

#[tokio::test(start_paused = true)]
async fn a_busy_way_back_slows_a_download_during_a_call() {
    let (fast, _) = download_through_router(0, 40, false, false).await;
    let (took, wait) = download_through_router(0, 40, true, false).await;
    assert!(took > fast.mul_f64(1.3), "{took:?} {fast:?}");
    assert!(wait < Duration::from_millis(20), "{wait:?}");
}

#[tokio::test(start_paused = true)]
async fn a_download_stays_out_of_the_way_of_a_call() {
    let (took, wait) = download_through_router(0, 0, true, false).await;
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
    outbox.open_lane(0, Network::Main);
    outbox.probe(Network::Main);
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
    outbox.open_lane(0, Network::Main);
    outbox.probe(Network::Main);
    let download = outbox.stream(1, 1 << 24, None);
    download.write(body(1 << 20).into()).unwrap();
    let sent = all_from(&outbox, 0).await;
    let bytes: usize = sent.iter().map(|f| f.payload.len()).sum();
    let most = FIRST_WINDOW * 3 / 2;
    assert!((FIRST_WINDOW..most).contains(&bytes), "{bytes}");
    let page = outbox.stream(2, 1 << 24, None);
    page.write(body(20_000).into()).unwrap();
    tokio::time::sleep(LINK).await;
    outbox.acknowledge(&Frame::ack(0, sent.len() as u64));
    let sent = all_from(&outbox, 0).await;
    assert!(sent[..3].iter().all(|f| f.stream_id == 2));
}

#[tokio::test(start_paused = true)]
async fn connections_that_accept_everything_still_share_a_page() {
    let outbox = Outbox::new(1 << 24, true);
    (0..8).for_each(|lane| outbox.open_lane(lane, Network::Main));
    outbox.probe(Network::Main);
    let page = outbox.stream(1, 1 << 24, None);
    page.write(body(200_000).into()).unwrap();
    let mut writers = Vec::new();
    for lane in 0..8 {
        let outbox = outbox.clone();
        writers.push(tokio::spawn(async move {
            let frames = all_from(&outbox, lane).await;
            frames.iter().map(|f| f.payload.len()).sum::<usize>()
        }));
    }
    let mut used = 0;
    for writer in writers {
        let bytes = writer.await.unwrap();
        // A quarter of the 80 KB a page may have on the way, and the piece that crosses it.
        assert!(bytes <= 28 * 1024, "{bytes} bytes on one connection");
        used += usize::from(bytes > 0);
    }
    assert!(used >= 4, "only {used} connections used");
}

/// BBR lets an idle connection send one packet every 20 ms, however much it accepts at once. A reply
/// left to one connection would take a third of a second longer than the link needs.
#[tokio::test(start_paused = true)]
async fn start_of_a_reply_is_split_evenly_between_idle_connections() {
    let outbox = Outbox::new(1 << 24, true);
    (0..8).for_each(|lane| outbox.open_lane(lane, Network::Main));
    let mut writers = Vec::new();
    for lane in 0..8 {
        let outbox = outbox.clone();
        writers.push(tokio::spawn(async move {
            let frames = all_from(&outbox, lane).await;
            frames.iter().map(|f| f.payload.len()).sum::<usize>()
        }));
    }
    tokio::time::sleep(Duration::from_millis(1)).await;
    let reply = outbox.stream(1, 1 << 24, None);
    reply.write(body(24_000).into()).unwrap();
    for writer in writers {
        let bytes = writer.await.unwrap();
        // An eighth is 3 KB. The first two pieces go out twice.
        assert!(bytes <= 3 * START_PIECE, "{bytes} bytes on one connection");
    }
}

#[tokio::test(start_paused = true)]
async fn padding_is_sent_only_while_nobody_waits() {
    let outbox = Outbox::new(1 << 24, true);
    (0..8).for_each(|lane| outbox.open_lane(lane, Network::Main));
    let page = outbox.stream(1, 1 << 24, None);
    outbox.probe(Network::Main);
    assert!(all_from(&outbox, 0).await.is_empty());
    drop(page);
    let mut padding = 0;
    for lane in 0..8 {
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
    (0..4).for_each(|lane| outbox.open_lane(lane, Network::Main));
    outbox.probe(Network::Main);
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
            outbox.acknowledge(&Frame::ack(lane as u32, *count as u64));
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
    outbox.open_lane(0, Network::Main);
    let streams: Vec<_> = (1..=3)
        .map(|id| {
            let send = outbox.stream(id, 1 << 24, None);
            send.write(body(5_000).into()).unwrap();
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
    outbox.open_lane(0, Network::Main);
    outbox.open_lane(1, Network::Main);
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
    outbox.open_lane(1, Network::Main);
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
            from.open_lane(lane, Network::Main);
            to.open_lane(lane, Network::Main);
            let (from, to) = (from.clone(), to.clone());
            tokio::spawn(async move {
                let mut out = Vec::new();
                while from.next(lane, &mut out).await {
                    tokio::time::sleep(Duration::from_micros(100)).await;
                    for frame in out.drain(..) {
                        to.count_received(lane, &frame);
                        if frame.frame_type == FrameType::Ack {
                            to.acknowledge(&frame);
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
    (0..2).for_each(|lane| outbox.open_lane(lane, Network::Main));
    let page = outbox.stream(1, 1 << 24, None);
    page.write(body(40_000).into()).unwrap();
    let sent = all_from(&outbox, 0).await.len();
    assert!(outbox.in_flight(0) > 0);
    page.close();
    tokio::time::sleep(Duration::from_secs(10)).await;
    all_from(&outbox, 1).await;
    outbox.acknowledge(&Frame::ack(0, sent as u64));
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

/// What `outbox` sends next on lane 1, or `None` if it has nothing for now. `arrived` counts
/// what it sent, and all of that is acknowledged at once.
async fn next_stream(outbox: &Outbox, arrived: &mut u64) -> Option<u32> {
    let mut out = Vec::new();
    let next = tokio::time::timeout(Duration::from_millis(1), outbox.next(1, &mut out));
    next.await.ok()?;
    *arrived += out.iter().filter(|f| is_counted(f.frame_type)).count() as u64;
    outbox.acknowledge(&Frame::ack(1, *arrived));
    out.iter()
        .find(|f| f.frame_type == FrameType::Data)
        .map(|f| f.stream_id)
}

#[tokio::test(start_paused = true)]
async fn background_streams_wait_while_a_page_loads_but_not_forever() {
    let outbox = Outbox::new(1 << 24, true);
    outbox.open_lane(1, Network::Main);
    let mut arrived = 0;
    let backup = outbox.stream_for(Purpose::Background, 1, 1 << 24, None);
    backup.write(vec![0; 64 * 1024].into()).unwrap();
    assert_eq!(
        next_stream(&outbox, &mut arrived).await,
        Some(1),
        "nothing else to do"
    );

    let page = outbox.stream(2, 1 << 24, None);
    let started = Instant::now();
    let mut resumed = None;
    while resumed.is_none() && started.elapsed() < Duration::from_secs(60) {
        page.write(vec![0; 100].into()).unwrap();
        for _ in 0..3 {
            match next_stream(&outbox, &mut arrived).await {
                Some(1) => resumed = Some(started.elapsed()),
                _ => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
    }
    let resumed = resumed.expect("a backup gets a turn");
    assert!(resumed >= Duration::from_secs(19), "{resumed:?}");
}

#[tokio::test(start_paused = true)]
async fn a_waiting_carrier_notices_that_the_page_is_done() {
    let outbox = Outbox::new(1 << 24, true);
    outbox.open_lane(1, Network::Main);
    let _page = outbox.stream(2, 1 << 24, None);
    let backup = outbox.stream_for(Purpose::Background, 1, 1 << 24, None);
    backup.write(vec![0; 1000].into()).unwrap();
    let mut out = Vec::new();
    let waited = tokio::time::timeout(Duration::from_secs(5), outbox.next(1, &mut out)).await;
    assert_eq!(waited, Ok(true));
    assert_eq!(out[0].stream_id, 1);
}
