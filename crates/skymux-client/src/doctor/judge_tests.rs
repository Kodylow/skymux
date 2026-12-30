use super::*;
use crate::doctor::evidence::{Counters, Ipv6, Relay, Site};

/// Delay in milliseconds while quiet, downloading and uploading.
struct Delays(f64, f64, f64);

const DOWN: Span = Span {
    from: 5000.0,
    to: 8000.0,
};
const UP: Span = Span {
    from: 8000.0,
    to: 11000.0,
};

/// A check of a good home connection, with these delays. Every `lose`-th packet to the internet
/// gets no answer.
fn check(router: Delays, internet: Delays, lose: usize) -> Evidence {
    let track = |point, delays: Delays, lose: usize| {
        let sent_ms: Vec<f64> = (0..550).map(|i| f64::from(i) * 20.0).collect();
        let rtt_ms = sent_ms.iter().enumerate().map(|(i, at)| {
            let delay = match at {
                at if *at >= UP.from => delays.2,
                at if *at >= DOWN.from => delays.1,
                _ => delays.0,
            };
            let is_lost = lose > 0 && i % lose == 0;
            (!is_lost).then_some(delay + (i % 5) as f64 * 0.2)
        });
        Track {
            point,
            rtt_ms: rtt_ms.collect(),
            sent_ms,
        }
    };
    Evidence {
        seconds: 11.0,
        signed_in: Some(true),
        has_router: true,
        tracks: vec![
            track(Point::Router, router, 0),
            track(Point::Internet, internet, lose),
        ],
        quiet: Span {
            from: 0.0,
            to: 3000.0,
        },
        quiet_traffic: Some(Counters::default()),
        one_download: load(3200.0, 5000.0, 60.0),
        download: load(DOWN.from, DOWN.to, 90.0),
        upload: load(UP.from, UP.to, 20.0),
        own_names: Some(names_after(15.0)),
        public_names: names_after(18.0),
        big_packets: (6, 6),
        ..Evidence::default()
    }
}

fn good() -> Evidence {
    check(Delays(2.0, 6.0, 5.0), Delays(18.0, 40.0, 45.0), 0)
}

fn load(from: f64, to: f64, mbps: f64) -> Load {
    let steps = (0..=30).map(|i| (to - from) * f64::from(i) / 30.0);
    Load {
        span: Span { from, to },
        progress: steps
            .map(|ms| (from + ms, (mbps * 125.0 * ms) as u64))
            .collect(),
        failed_connections: 0,
    }
}

fn names_after(ms: f64) -> NameServer {
    NameServer {
        answer_ms: vec![Some(ms); 16],
    }
}

fn causes(e: &Evidence) -> Vec<Cause> {
    judge(e).findings.iter().map(|f| f.cause).collect()
}

#[test]
fn nothing_is_blamed_on_a_good_connection() {
    assert_eq!(causes(&good()), []);
}

#[test]
fn a_wait_belongs_to_the_part_where_it_begins() {
    let crowded = check(Delays(60.0, 160.0, 150.0), Delays(76.0, 195.0, 190.0), 0);
    assert_eq!(causes(&crowded), [Cause::Wifi]);
    let on = |signal_dbm, frequency_mhz| {
        let mut e = crowded.clone();
        e.radio = RadioInfo {
            signal_dbm,
            frequency_mhz,
            ..RadioInfo::default()
        };
        causes(&e)
    };
    assert_eq!(on(Some(-80), Some(2437)), [Cause::WeakSignal]);
    assert_eq!(on(Some(-50), Some(2437)), [Cause::SlowBand]);
    assert_eq!(on(Some(-50), Some(5180)), [Cause::CrowdedWifi]);
    assert_eq!(on(Some(-50), None), [Cause::Wifi]);
    let long_queue = check(Delays(2.0, 5.0, 6.0), Delays(18.0, 60.0, 900.0), 0);
    assert_eq!(causes(&long_queue), [Cause::RouterQueue]);
    let satellite = check(Delays(2.0, 5.0, 5.0), Delays(600.0, 620.0, 630.0), 0);
    assert_eq!(causes(&satellite), [Cause::FarLink]);
    let lossy = check(Delays(2.0, 5.0, 5.0), Delays(18.0, 30.0, 30.0), 20);
    assert_eq!(causes(&lossy), [Cause::LineLoss]);
}

#[test]
fn little_speed_is_told_from_a_limit_on_each_connection() {
    let mut slow = check(Delays(2.0, 3.0, 3.0), Delays(18.0, 90.0, 80.0), 0);
    slow.one_download = load(3200.0, 5000.0, 2.0);
    slow.download = load(DOWN.from, DOWN.to, 2.0);
    assert_eq!(causes(&slow), [Cause::SlowLine]);
    let mut limited = check(Delays(2.0, 3.0, 3.0), Delays(18.0, 19.0, 19.0), 0);
    limited.one_download = load(3200.0, 5000.0, 1.0);
    limited.download = load(DOWN.from, DOWN.to, 8.0);
    assert_eq!(causes(&limited), [Cause::ConnectionLimit]);
}

#[test]
fn traffic_from_this_device_is_an_app_and_not_someone_else() {
    let mut busy = check(Delays(2.0, 5.0, 5.0), Delays(200.0, 260.0, 220.0), 0);
    busy.quiet_traffic = Some(Counters {
        received: 0,
        sent: 6_000_000,
    });
    assert_eq!(causes(&busy).first(), Some(&Cause::BackgroundApp));
}

#[test]
fn faults_of_single_services_are_named() {
    let with = |change: &dyn Fn(&mut Evidence)| {
        let mut e = good();
        change(&mut e);
        causes(&e)
    };
    let site = |connect: f64, first_byte: f64| {
        Some(Site {
            host: "example.com".to_string(),
            connect_ms: vec![Some(connect); 3],
            first_byte_ms: Some(first_byte),
        })
    };
    let ipv6 = |connect_ms| Ipv6 {
        offered: true,
        connect_ms,
    };
    let relay = |ms| {
        Some(Relay {
            connect_ms: vec![ms; 3],
        })
    };
    assert_eq!(
        with(&|e| e.own_names = Some(names_after(900.0))),
        [Cause::SlowNames]
    );
    assert_eq!(with(&|e| e.ipv6 = ipv6(None)), [Cause::BrokenIpv6]);
    assert_eq!(with(&|e| e.ipv6 = ipv6(Some(20.0))), []);
    assert_eq!(with(&|e| e.big_packets = (0, 6)), [Cause::BigPacketsLost]);
    assert_eq!(with(&|e| e.site = site(250.0, 400.0)), [Cause::Route]);
    assert_eq!(with(&|e| e.site = site(25.0, 3000.0)), [Cause::SlowSite]);
    assert_eq!(with(&|e| e.relay = relay(None)), [Cause::BoostServer]);
    assert_eq!(with(&|e| e.relay = relay(Some(30.0))), []);
}

#[test]
fn without_internet_nothing_else_is_said() {
    assert_eq!(causes(&Evidence::default()), [Cause::Offline]);
    let mut portal = good();
    portal.signed_in = Some(false);
    portal.ipv6.offered = true;
    assert_eq!(causes(&portal), [Cause::SignInNeeded]);
    assert!(judge(&portal).is_blocked());
}

#[test]
fn a_network_that_blocks_the_check_is_not_called_fine() {
    let mut quiet = good();
    for track in &mut quiet.tracks {
        track.rtt_ms.fill(None);
    }
    assert!(judge(&good()).is_complete());
    assert!(!judge(&quiet).is_complete());
}

#[test]
fn damaged_evidence_is_judged_without_a_crash() {
    let mut e = good();
    e.tracks[1].rtt_ms.truncate(3);
    e.tracks[0].sent_ms.clear();
    e.download.progress.clear();
    e.upload.span = Span {
        from: 9.0,
        to: -1.0,
    };
    e.own_names = Some(NameServer::default());
    e.one_download.progress = vec![(f64::NAN, u64::MAX), (0.0, 0)];
    judge(&e);
}

#[test]
fn rich_radio_info_identifies_sticky_ap_asymmetric_tx_better_band_and_crowded_channel() {
    let mut e = good();
    e.radio.signal_dbm = Some(-74);
    e.radio.stronger_same_ssid_dbm = Some(-58);
    e.radio.frequency_mhz = Some(2437);
    e.radio.better_band_mhz = Some(5180);
    e.radio.tx_mbps = Some(14);
    e.radio.rx_mbps = Some(260);
    e.radio.channel = Some(6);
    e.radio.same_channel_aps = Some(6);
    e.radio.recommended_channel = Some(11);
    e.radio.bssid_oui = Some("18:90:88".to_string());

    let verdict = judge(&e);
    let found: Vec<Cause> = verdict.findings.iter().map(|f| f.cause).collect();
    assert!(found.contains(&Cause::StickyAccessPoint), "{found:?}");
    assert!(found.contains(&Cause::WeakUploadLink), "{found:?}");
    assert!(found.contains(&Cause::BetterBandAvailable), "{found:?}");
    assert!(found.contains(&Cause::CrowdedChannel), "{found:?}");
    assert!(
        verdict
            .network_summary
            .as_deref()
            .is_some_and(|s| s.contains("2.4 GHz") && s.contains("eero")),
        "{:?}",
        verdict.network_summary
    );

    let report = super::super::Report::new(&verdict, None);
    let sticky = report
        .findings
        .iter()
        .find(|p| p.cause == Cause::StickyAccessPoint)
        .unwrap();
    assert!(sticky.you.contains("+16 dBm"), "{}", sticky.you);
    let crowded = report
        .findings
        .iter()
        .find(|p| p.cause == Cause::CrowdedChannel)
        .unwrap();
    assert!(crowded.you.contains("channel 11"), "{}", crowded.you);
}
