//! A call shares the link.

use super::*;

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
async fn a_download_during_a_call_speeds_up_with_the_link() {
    let (router, back) = (Router::new(125_000.0), Router::new(1_000_000.0));
    let pair = Pair::new();
    for lane in 0..8 {
        pair.near_lane(lane, &router, &back);
    }
    pair.near.probe(Network::Main);
    pair.far.set_call(true);
    let send = pair.near.stream(1, 1 << 24, None);
    let sent = body(5_000_000);
    let speeds_up = async {
        tokio::time::sleep(Duration::from_secs(5)).await;
        *router.rate.lock().unwrap() = 1_000_000.0;
    };
    let started = Instant::now();
    let (got, ..) = tokio::join!(pair.receive(), write(&send, &sent), speeds_up);
    assert!(got == sent);
    // 36 s if it stays at the speed it had.
    let took = started.elapsed();
    assert!(took < Duration::from_secs(16), "{took:?}");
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
