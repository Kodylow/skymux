//! What was on its way when the link was lost.

use super::super::*;
use super::all_from;

/// Offsets of the download that a link which came back carries, in the order they go out.
async fn offsets(outbox: &Outbox, lane: u32) -> Vec<u64> {
    let sent = all_from(outbox, lane).await;
    let data = sent.iter().filter(|f| f.frame_type == FrameType::Data);
    data.map(|f| f.offset).collect()
}

#[tokio::test(start_paused = true)]
async fn what_was_lost_goes_before_new_data_once_the_link_is_back() {
    let outbox = Outbox::new(1 << 24, true);
    outbox.open_lane(0, Network::Main);
    let download = outbox.stream(1, 1 << 24, None);
    download.write(vec![7; 1 << 20].into()).unwrap();
    let before = offsets(&outbox, 0).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    outbox.lane_stalled(0, 0);
    outbox.open_lane(1, Network::Main);
    let after = offsets(&outbox, 1).await;
    assert!(
        after.len() > 1 && before.starts_with(&after),
        "{before:?} {after:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn data_of_several_lost_carriers_goes_out_oldest_first() {
    let outbox = Outbox::new(1 << 24, true);
    for lane in 0..4 {
        outbox.open_lane(lane, Network::Main);
    }
    let download = outbox.stream(1, 1 << 24, None);
    download.write(vec![7; 1 << 20].into()).unwrap();
    let mut out = Vec::new();
    for lane in [0, 1, 2, 3, 0, 1, 2, 3] {
        let wait = Duration::from_millis(10);
        let _ = tokio::time::timeout(wait, outbox.next(lane, &mut out)).await;
    }
    outbox.open_lane(4, Network::Main);
    for lane in [2, 0, 3, 1] {
        outbox.close_lane(lane);
    }
    let after = offsets(&outbox, 4).await;
    assert!(after.len() > 1 && after.is_sorted(), "{after:?}");
}

#[tokio::test(start_paused = true)]
async fn cancelled_download_is_not_repeated() {
    let outbox = Outbox::new(1 << 24, true);
    outbox.open_lane(0, Network::Main);
    let download = outbox.stream(1, 1 << 24, None);
    download.write(vec![7; 1 << 20].into()).unwrap();
    assert!(!offsets(&outbox, 0).await.is_empty());
    tokio::time::sleep(Duration::from_secs(5)).await;
    drop(download);
    outbox.lane_stalled(0, 0);
    outbox.open_lane(1, Network::Main);
    let next = outbox.stream(2, 1 << 24, None);
    next.write(vec![7; 1 << 20].into()).unwrap();
    let sent = all_from(&outbox, 1).await;
    let mut data = sent.iter().filter(|f| f.frame_type == FrameType::Data);
    assert!(data.all(|f| f.stream_id == 2));
}
