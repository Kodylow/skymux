//! The Wi-Fi recorder against local servers that misbehave in known ways.

use rustls::pki_types::CertificateDer;
use rustls::{ClientConfig, RootCertStore};
use rustls_pki_types::pem::PemObject;
use skymux_client::recorder::{
    record, store, Direction, PacketTarget, Plan, PortCheck, PortTarget, RecordError, Step,
    Targets, WifiRecord,
};
use skymux_eval::wifi_fixture::{serve_portal, serve_speed, serve_udp};
use skymux_net::{build_https_server_tls_config, generate_mtls_pki};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{TcpListener, UdpSocket};

const HOST: &str = "127.0.0.1";

fn temp_dir(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("skymux-recorder-{name}-{}", std::process::id()))
}

async fn listen() -> (TcpListener, SocketAddr) {
    let listener = TcpListener::bind((HOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    (listener, addr)
}

async fn udp_server(drops: fn(usize) -> bool) -> u16 {
    let socket = UdpSocket::bind((HOST, 0)).await.unwrap();
    let port = socket.local_addr().unwrap().port();
    tokio::spawn(serve_udp(socket, drops));
    port
}

fn stun(port: u16) -> PacketTarget {
    PacketTarget::Stun {
        host: HOST.to_string(),
        port,
    }
}

/// Every server working, with a portal that answers `portal_status`.
async fn healthy(name: &str, portal_status: u16) -> Targets {
    let dir = temp_dir(name);
    generate_mtls_pki(&dir, &[HOST.to_string()]).unwrap();
    let server = build_https_server_tls_config(&dir.join("relay.crt"), &dir.join("relay.key"));
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_file(dir.join("ca.crt")).unwrap())
        .unwrap();
    std::fs::remove_dir_all(&dir).unwrap();

    let (speed, speed_addr) = listen().await;
    tokio::spawn(serve_speed(speed, server.unwrap()));
    let (portal, portal_addr) = listen().await;
    tokio::spawn(serve_portal(portal, portal_status));
    Targets {
        portal_host: HOST.to_string(),
        portal_port: portal_addr.port(),
        speed_host: HOST.to_string(),
        speed_port: speed_addr.port(),
        held_ports: vec![speed_addr.port()],
        ports: Vec::new(),
        quic: Vec::new(),
        packets: Vec::new(),
        tls: Arc::new(
            ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        ),
    }
}

fn quick() -> Plan {
    Plan {
        quiet_packets: 100,
        packet_interval: Duration::from_millis(5),
        packet_wait: Duration::from_millis(500),
        replies: 3,
        transfer_time: Duration::from_secs(20),
        download_bytes: 300_000,
        download_many_bytes: 800_000,
        upload_bytes: 300_000,
        timeout: Duration::from_secs(5),
    }
}

async fn run(targets: &Targets, plan: &Plan) -> Result<WifiRecord, RecordError> {
    let recording = record(targets, plan, serde_json::json!({"note": "test"}), |_| {});
    tokio::time::timeout(Duration::from_secs(60), recording)
        .await
        .expect("recording finishes")
}

#[tokio::test]
async fn counts_exactly_the_packets_that_were_lost() {
    let mut targets = healthy("loss", 204).await;
    targets.packets = vec![
        // Packets 10, 11 and 12, then 50.
        stun(udp_server(|n| (10..13).contains(&n) || n == 50).await),
        // A server that only answers half of what it is asked says nothing about the link.
        stun(udp_server(|n| n % 2 == 0).await),
        // Blocked altogether.
        stun(udp_server(|_| true).await),
    ];
    targets.quic = vec![(HOST.to_string(), udp_server(|n| n == 0).await)];
    let steps = Mutex::new(Vec::new());
    let r = record(&targets, &quick(), serde_json::Value::Null, |step| {
        steps.lock().unwrap().push(step as i32);
    })
    .await
    .unwrap();

    assert_eq!(*steps.lock().unwrap(), [1, 2, 3, 4, 5, 6]);
    assert_eq!(Step::COUNT, 6);
    let lost: Vec<_> = (0..100)
        .filter(|&i| r.quiet[0].rtt_ms[i].is_none())
        .collect();
    assert_eq!(lost, [10, 11, 12, 50]);
    assert_eq!(r.summary.loss_percent, Some(4.0));
    assert_eq!(r.summary.most_lost_in_a_row, Some(3));
    assert!(r.summary.udp_works);
    assert!(r.summary.quic_works, "a lost first packet is sent again");
    assert!(r.transfers.iter().all(|t| !t.packets.is_empty()));
}

#[tokio::test]
async fn times_whole_transfers_and_saves_the_record() {
    let targets = healthy("speed", 204).await;
    let r = run(&targets, &quick()).await.unwrap();

    let shape: Vec<_> = r
        .transfers
        .iter()
        .map(|t| (t.direction, t.connections))
        .collect();
    assert_eq!(
        shape,
        [
            (Direction::Down, 1),
            (Direction::Down, 8),
            (Direction::Up, 1)
        ]
    );
    assert!(r.transfers[0].bytes >= 300_000);
    assert!(r.transfers[1].bytes >= 800_000);
    assert_eq!(r.transfers[2].bytes, 300_000);
    for t in &r.transfers {
        assert!(t.errors.is_empty(), "{:?}", t.errors);
        assert!(t.mbps.unwrap() > 0.0);
    }
    assert_eq!(r.reply_ms.len(), 3);
    assert!(r.held[0].survived && !r.summary.idle_connections_dropped);
    // Nothing was sent, so there is nothing to say.
    assert_eq!(r.summary.loss_percent, None);
    assert!(!r.summary.udp_works);

    let dir = temp_dir("store");
    assert!(store::load_all(&dir).unwrap().is_empty());
    let path = store::save(&dir, &r).unwrap();
    std::fs::write(dir.join("wifi-1.json"), "{").unwrap();
    let saved = store::load_all(&dir).unwrap();
    assert!(path.is_file());
    assert_eq!(saved.len(), 1, "a damaged file doesn't hide the others");
    assert_eq!(saved[0].context["note"], "test");
    let mut other = r.clone();
    other.context = serde_json::json!({"note":"same second"});
    let (again, second) = std::thread::scope(|threads| {
        let again = threads.spawn(|| store::save(&dir, &r).unwrap());
        let second = store::save(&dir, &other).unwrap();
        (again.join().unwrap(), second)
    });
    assert_eq!(path, again);
    assert_ne!(path, second);
    let saved = store::load_all(&dir).unwrap();
    assert_eq!(saved.len(), 2);
    assert!(saved.iter().any(|record| record.context == r.context));
    assert!(saved.iter().any(|record| record.context == other.context));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn says_how_each_port_fails() {
    let mut targets = healthy("ports", 204).await;
    let other = healthy("ports-other", 204).await;
    let (silent, silent_addr) = listen().await;
    let (cutting, cutting_addr) = listen().await;
    let held = tokio::spawn(async move {
        let mut open = Vec::new();
        while let Ok((conn, _)) = silent.accept().await {
            open.push(conn);
        }
    });
    tokio::spawn(async move { while cutting.accept().await.is_ok() {} });
    let refused = {
        let (listener, addr) = listen().await;
        drop(listener);
        addr.port()
    };
    targets.ports = [
        targets.speed_port,
        // A real TLS server whose certificate nobody trusts, like a filtering proxy.
        other.speed_port,
        silent_addr.port(),
        cutting_addr.port(),
        refused,
    ]
    .map(|port| PortTarget {
        host: HOST.to_string(),
        port,
        ssh: false,
    })
    .to_vec();
    let plan = Plan {
        timeout: Duration::from_secs(2),
        quiet_packets: 0,
        ..quick()
    };
    let r = run(&targets, &plan).await.unwrap();
    held.abort();

    let results: Vec<_> = r.ports.iter().map(|p| p.result).collect();
    assert_eq!(
        results,
        [
            PortCheck::Works,
            PortCheck::Intercepted,
            PortCheck::Silent,
            PortCheck::CutOff,
            PortCheck::Refused,
        ]
    );
    assert_eq!(r.summary.ports_open, [targets.speed_port]);
}

#[tokio::test]
async fn stops_early_without_internet() {
    let signed_out = healthy("portal", 302).await;
    assert_eq!(
        run(&signed_out, &quick()).await.unwrap_err(),
        RecordError::SignInNeeded
    );

    let mut offline = healthy("offline", 204).await;
    let (listener, addr) = listen().await;
    drop(listener);
    offline.portal_port = addr.port();
    offline.speed_port = addr.port();
    assert_eq!(
        run(&offline, &quick()).await.unwrap_err(),
        RecordError::Offline
    );
}
