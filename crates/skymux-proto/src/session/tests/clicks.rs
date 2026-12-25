//! Requests on connections that already carry something.

use super::*;

/// A page's own connection has sent a lot by the time someone clicks a link on it.
#[tokio::test]
async fn an_answer_to_a_new_request_overtakes_the_rest_of_the_old_page() {
    let outbox = Outbox::new(1 << 24, true);
    outbox.open_lane(0, Network::Main);
    outbox.probe(Network::Main);
    let site = outbox.stream(1, 1 << 24, None);
    let sent_before = LEVELS[PAGE_LEVELS - 1];
    site.outbox.lock().streams.get_mut(site.key).unwrap().recent = sent_before;
    site.write(body(100_000).into()).unwrap();
    let mut out = Vec::new();
    let ads = outbox.stream(2, 1 << 24, None);
    ads.write(body(100_000).into()).unwrap();
    let next = async |out: &mut Vec<Frame>| {
        out.clear();
        outbox.next(0, out).await;
        out[0].stream_id
    };
    for _ in 0..2 {
        assert_eq!(next(&mut out).await, 2);
    }
    site.renew();
    // The answer comes after the old page, which therefore goes first as well.
    for _ in 0..4 {
        assert_eq!(next(&mut out).await, 1);
    }
}

#[tokio::test(start_paused = true)]
async fn only_a_request_after_a_pause_goes_ahead_of_the_others_in_line() {
    let outbox = Outbox::new(1 << 24, true);
    outbox.open_lane(0, Network::Main);
    outbox.probe(Network::Main);
    let pictures = outbox.stream(1, 1 << 24, None);
    let site = outbox.stream(2, 1 << 24, None);
    pictures.write(body(4000).into()).unwrap();
    site.write(body(4000).into()).unwrap();
    let in_line = || outbox.lock().ready[0].front().copied();
    pictures.renew();
    site.renew();
    assert_eq!(in_line(), Some(pictures.key));
    tokio::time::advance(Duration::from_secs(1)).await;
    site.renew();
    assert_eq!(in_line(), Some(site.key));
}
