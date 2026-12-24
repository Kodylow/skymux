//! Which carrier tells the other end what arrived.

use super::super::report::Reports;
use super::super::*;

const DELAY: Duration = Duration::from_millis(50);

fn arrive(reports: &mut Reports, lanes: &mut Lanes, lane: u32) {
    let now = Instant::now();
    let l = lanes.get_mut(lane).unwrap();
    l.received += 1;
    l.received_at = now;
    reports.arrived(1000, DELAY, lanes, now);
}

/// A carrier may only report for a while after something arrived on it. If that ends while it waits
/// to send a report, another one has to. Otherwise its writer asks for work again and again, and
/// the other end hears nothing.
#[tokio::test(start_paused = true)]
async fn a_carrier_that_went_quiet_leaves_the_report_to_another() {
    let mut reports = Reports::new(Network::Main, Instant::now());
    let mut lanes = Lanes::default();
    for lane in [0, 1] {
        lanes.insert(Lane::new(lane, Network::Main, Instant::now()));
    }
    arrive(&mut reports, &mut lanes, 0);
    lanes.get_mut(0).unwrap().idle = true;
    assert!(reports.due(0, &mut lanes, Instant::now() + DELAY).is_some());

    // Carrier 1 is busy when something arrives on it, so carrier 0 is to report that.
    tokio::time::advance(Duration::from_millis(980)).await;
    arrive(&mut reports, &mut lanes, 1);
    let due = Instant::now() + DELAY;
    assert_eq!(reports.deadline(0, &lanes, Instant::now()), Some(due));

    tokio::time::advance(DELAY).await;
    lanes.get_mut(1).unwrap().idle = true;
    let now = Instant::now();
    assert!(reports.due(0, &mut lanes, now).is_none());
    assert_eq!(reports.deadline(0, &lanes, now), None);
    assert_eq!(reports.deadline(1, &lanes, now), Some(due));
    assert!(reports.due(1, &mut lanes, now).is_some());
}
