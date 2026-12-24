//! Updates and backups beside a page.

use super::super::*;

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
