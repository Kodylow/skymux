//! A device on Wi-Fi and mobile data at once.

use super::*;

/// Adds four carriers of `network` that carry `rate` bytes a second together and take `delay` one
/// way, until `dies_at`. Returns the router that data for the device waits in.
fn add_network(
    pair: &Pair,
    network: Network,
    rate: f64,
    delay: Duration,
    dies_at: Option<Instant>,
) -> Arc<Router> {
    let first = network as u32 * 10;
    let mut routers = Vec::new();
    for (from, to) in [(&pair.near, &pair.far), (&pair.far, &pair.near)] {
        let router = Router::new(rate);
        routers.push(router.clone());
        for lane in first..first + 4 {
            pair.near.open_lane(lane, network);
            pair.far.open_lane(lane, network);
            let (from, to) = (from.clone(), to.clone());
            let (recv, copies) = (pair.recv.clone(), pair.copies.clone());
            let router = router.clone();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(Instant, Frame)>();
            tokio::spawn(async move {
                let mut out = Vec::new();
                while from.next(lane, &mut out).await {
                    for frame in out.drain(..) {
                        let left = router.pass(HEADER_LEN + frame.payload.len());
                        let _ = tx.send((left + delay, frame));
                    }
                }
            });
            tokio::spawn(async move {
                while let Some((at, frame)) = rx.recv().await {
                    tokio::time::sleep_until(at).await;
                    if dies_at.is_some_and(|dies| Instant::now() >= dies) {
                        std::future::pending::<()>().await;
                    }
                    to.count_received(lane, &frame);
                    match frame.frame_type {
                        FrameType::Ack => {
                            to.acknowledge(frame.stream_id, frame.offset, frame.arrival());
                        }
                        FrameType::Data => {
                            if network == Network::Extra {
                                *copies.lock().unwrap() += frame.payload.len();
                            }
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
    routers.swap_remove(0)
}

/// Bytes a second and delay of each network, and when the main one dies.
type Links = (f64, u64, Option<(f64, u64)>, Option<Duration>);

/// How long `len` bytes take over these networks, and how many of them the extra one carried.
async fn transfer_over((rate, ms, extra, dies): Links, len: usize) -> (Duration, usize) {
    let pair = Pair::new();
    let dies_at = dies.map(|after| Instant::now() + after);
    add_network(
        &pair,
        Network::Main,
        rate,
        Duration::from_millis(ms),
        dies_at,
    );
    if let Some((rate, ms)) = extra {
        add_network(&pair, Network::Extra, rate, Duration::from_millis(ms), None);
    }
    let send = pair.near.stream(1, 1 << 24, None);
    let sent = body(len);
    let started = Instant::now();
    let (got, ()) = tokio::join!(pair.receive(), write(&send, &sent));
    assert!(got == sent, "bytes were lost, repeated or reordered");
    let over_extra = *pair.copies.lock().unwrap();
    (started.elapsed(), over_extra)
}

const WIFI: (f64, u64) = (1_000_000.0, 20);
const MOBILE: (f64, u64) = (1_500_000.0, 30);

#[tokio::test(start_paused = true)]
async fn two_networks_add_up() {
    let len = 10_000_000;
    let (better, _) = transfer_over((MOBILE.0, MOBILE.1, None, None), len).await;
    let (both, _) = transfer_over((WIFI.0, WIFI.1, Some(MOBILE), None), len).await;
    assert!(both < better.mul_f64(0.7), "{both:?} against {better:?}");
}

#[tokio::test(start_paused = true)]
async fn a_slow_second_network_does_no_harm() {
    let slow = (40_000.0, 400);
    for len in [60_000, 500_000, 5_000_000] {
        let (alone, _) = transfer_over((WIFI.0, WIFI.1, None, None), len).await;
        let (both, _) = transfer_over((WIFI.0, WIFI.1, Some(slow), None), len).await;
        let most = alone.mul_f64(1.05) + Duration::from_millis(20);
        assert!(both < most, "{len} bytes: {both:?} against {alone:?}");
        // The same when the main network is the slow one.
        let (both, _) = transfer_over((slow.0, slow.1, Some(WIFI), None), len).await;
        let most = alone.mul_f64(1.1) + Duration::from_millis(60);
        assert!(both < most, "{len} bytes: {both:?} against {alone:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_download_is_not_paid_for_while_the_main_network_has_room() {
    let outbox = Outbox::new(1 << 24, true);
    outbox.open_lane(0, Network::Main);
    outbox.open_lane(1, Network::Extra);
    let download = outbox.stream(1, 1 << 24, None);
    outbox.lock().streams.get_mut(download.key).unwrap().recent = 1 << 21;
    download.write(body(200_000).into()).unwrap();
    assert!(all_from(&outbox, 1).await.is_empty());
    assert!(!all_from(&outbox, 0).await.is_empty());
    // Now it is full, so the rest is worth paying for.
    assert!(!all_from(&outbox, 1).await.is_empty());
}

#[tokio::test(start_paused = true)]
async fn losing_the_main_network_does_not_stop_a_transfer() {
    let dies = Some(Duration::from_secs(2));
    let (took, _) = transfer_over((WIFI.0, WIFI.1, Some(MOBILE), dies), 10_000_000).await;
    // 5 MB arrived by then, and the rest takes 3.4 s.
    assert!(took < Duration::from_millis(6_500), "{took:?}");
}

#[tokio::test(start_paused = true)]
async fn a_call_keeps_the_main_network_free_while_both_carry_a_download() {
    let pair = Pair::new();
    let millis = Duration::from_millis;
    let router = add_network(&pair, Network::Main, WIFI.0, millis(WIFI.1), None);
    add_network(&pair, Network::Extra, MOBILE.0, millis(MOBILE.1), None);
    pair.far.set_call(true);
    tokio::time::sleep(millis(500)).await;
    assert!(pair.near.in_call());
    let send = pair.near.stream(1, 1 << 24, None);
    let sent = body(10_000_000);
    let started = Instant::now();
    let mut waits = Vec::new();
    let watch = async {
        loop {
            tokio::time::sleep(millis(10)).await;
            waits.push(router.wait());
        }
    };
    let got = tokio::select! {
        (got, ()) = async { tokio::join!(pair.receive(), write(&send, &sent)) } => got,
        () = watch => unreachable!(),
    };
    assert!(got == sent);
    let (took, wait) = (
        started.elapsed(),
        waits.iter().sum::<Duration>() / waits.len() as u32,
    );
    // The second network alone takes 6.7 s.
    assert!(took < millis(6_500), "{took:?}");
    assert!(wait < millis(20), "{wait:?}");
}
