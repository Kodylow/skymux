//! Apps' packets in at one end, real servers and a real relay at the other. The VPN interface is
//! a pair of datagram sockets, so no privileges are needed, and a second TCP stack stands in for
//! the phone's kernel.
#![cfg(target_os = "linux")]

mod phone;

use phone::{
    calling_relay_pool, query, relay_pool, serve, unreachable_relay, Answer, Phone, RawPhone, Site,
};
use skymux_client::DirectSites;
use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::UdpSocket;

fn bytes(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

/// Someone who repeats every datagram, and how often each address has written to them.
async fn echo() -> (SocketAddrV4, Arc<Mutex<HashMap<SocketAddr, usize>>>) {
    let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let SocketAddr::V4(addr) = peer.local_addr().unwrap() else {
        unreachable!()
    };
    let heard = Arc::<Mutex<HashMap<_, _>>>::default();
    let from_whom = heard.clone();
    tokio::spawn(async move {
        let mut buf = [0; 2048];
        while let Ok((len, from)) = peer.recv_from(&mut buf).await {
            *from_whom.lock().unwrap().entry(from).or_default() += 1;
            let _ = peer.send_to(&buf[..len], from).await;
        }
    });
    (addr, heard)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_download_arrives_whole_and_ends_cleanly() {
    let site = serve(Site::Reply(bytes(2_000_000))).await;
    for mut phone in [Phone::direct(), Phone::with_relay(relay_pool().await)] {
        let app = phone.connect(site);
        app.send(b"GET").await;
        assert!(app.read_to_end().await.unwrap() == bytes(2_000_000));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upload_arrives_whole_after_the_app_closes_its_side() {
    let site = serve(Site::EchoAfterEnd).await;
    for mut phone in [Phone::direct(), Phone::with_relay(relay_pool().await)] {
        let app = phone.connect(site);
        app.send(&bytes(700_000)).await;
        app.finish().await;
        assert!(app.read_to_end().await.unwrap() == bytes(700_000));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cut_off_download_is_reset_not_ended() {
    let site = serve(Site::ResetAfter(b"half".to_vec())).await;
    for mut phone in [Phone::direct(), Phone::with_relay(relay_pool().await)] {
        let app = phone.connect(site);
        app.send(b"GET").await;
        assert!(app.read_to_end().await.is_err(), "looked complete");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connections_at_the_same_time_keep_their_own_bytes() {
    let site = serve(Site::EchoAfterEnd).await;
    let mut phone = Phone::direct();
    let mut apps = Vec::new();
    for i in 0..60u8 {
        let app = phone.connect(site);
        app.send(&vec![i; 20_000]).await;
        app.finish().await;
        apps.push(app);
    }
    for (i, app) in apps.iter().enumerate() {
        assert_eq!(app.read_to_end().await.unwrap(), vec![i as u8; 20_000]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_site_changes_sides_as_soon_as_someone_chooses() {
    let site = serve(Site::EchoAfterEnd).await;
    let sites = Arc::new(DirectSites::none());
    let relay = relay_pool().await;
    let mut phone = Phone::with_direct_sites(relay.clone(), sites.clone());

    let relayed = phone.connect(site);
    relayed.send(b"hello").await;
    while relay.metrics().await.total_streams_opened == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    sites.set(&["127.0.0.1"]).unwrap();
    assert!(relayed.read_to_end().await.is_err(), "stayed on the relay");

    let direct = phone.connect(site);
    direct.send(b"hello").await;
    direct.finish().await;
    assert_eq!(direct.read_to_end().await.unwrap(), b"hello");
    assert_eq!(relay.metrics().await.total_streams_opened, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_port_works_again_after_its_connection_was_reset() {
    let site = serve(Site::ResetAfter(b"half".to_vec())).await;
    let mut phone = Phone::direct();
    for _ in 0..3 {
        let app = phone.connect_from(30_000, site);
        app.send(b"GET").await;
        let read = tokio::time::timeout(Duration::from_secs(5), app.read_to_end()).await;
        assert!(read.expect("no answer on a reused port").is_err());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_name_goes_to_the_relay_without_being_looked_up_here() {
    let site = serve(Site::Reply(b"hello".to_vec())).await;
    let pool = relay_pool().await;
    let mut phone = Phone::with_relay(pool.clone());
    // An old spelling of 127.0.0.1 that needs no DNS server.
    let placeholder = phone.look_up_first("127.1");
    let opened = pool.metrics().await.total_streams_opened;
    let app = phone.connect(SocketAddrV4::new(placeholder, site.port()));
    app.send(b"GET").await;
    assert_eq!(app.read_to_end().await.unwrap(), b"hello");
    assert!(pool.metrics().await.total_streams_opened > opened);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_name_looked_up_before_the_engine_restarts_still_works() {
    let site = serve(Site::Reply(b"hello".to_vec())).await;
    let mut phone = Phone::direct();
    let placeholder = phone.look_up_first("127.1");
    let site = SocketAddrV4::new(placeholder, site.port());
    let app = phone.connect(site);
    app.send(b"GET").await;
    assert_eq!(app.read_to_end().await.unwrap(), b"hello");
    phone.restart_engine(Some(relay_pool().await));
    // The app does not ask again.
    let app = phone.connect(site);
    app.send(b"GET").await;
    assert_eq!(app.read_to_end().await.unwrap(), b"hello");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apps_keep_working_when_the_relay_cannot_be_reached() {
    let site = serve(Site::Reply(b"hello".to_vec())).await;
    let mut phone = Phone::with_relay(unreachable_relay());
    let app = phone.connect(site);
    app.send(b"GET").await;
    assert_eq!(app.read_to_end().await.unwrap(), b"hello");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_placeholder_that_stands_for_nothing_is_refused_at_once() {
    let mut phone = Phone::direct();
    let nowhere = Ipv4Addr::new(198, 18, 9, 9);
    let app = phone.connect(SocketAddrV4::new(nowhere, 443));
    assert!(app.read_to_end().await.is_err());
    let raw = RawPhone::start(None, Vec::new());
    let answer = raw.ask(SocketAddrV4::new(nowhere, 5000), b"hi").await;
    assert_eq!(answer, Answer::PortUnreachable);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn calls_go_out_directly_but_quic_is_refused_while_the_relay_is_used() {
    let (peer_addr, _) = echo().await;
    let phone = RawPhone::start(Some(relay_pool().await), Vec::new());
    assert_eq!(
        phone.ask(peer_addr, b"ring").await,
        Answer::Udp(b"ring".to_vec())
    );
    let quic = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 443);
    assert_eq!(
        phone.ask(quic, &[0xc0; 1200]).await,
        Answer::PortUnreachable
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn downloads_make_room_while_an_app_is_in_a_call() {
    let (peer_addr, _) = echo().await;
    let pool = relay_pool().await;
    let phone = RawPhone::start(Some(pool.clone()), Vec::new());
    phone.ask(peer_addr, b"one packet is no call").await;
    assert!(!pool.in_call());
    let calling = async {
        while !pool.in_call() {
            phone.ask(peer_addr, &[0; 160]).await;
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), calling)
        .await
        .expect("steady packets both ways are a call");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_moves_to_the_relay_once_the_network_has_let_it_through() {
    let (peer_addr, heard) = echo().await;
    let pool = calling_relay_pool().await;
    let phone = RawPhone::start(Some(pool.clone()), Vec::new());
    let sorted = || {
        let mut heard: Vec<_> = heard.lock().unwrap().values().copied().collect();
        heard.sort();
        heard
    };
    // How call apps begin (STUN).
    let question = |n: u8| [&[0, 1, 0, 0, 0x21, 0x12, 0xa4, 0x42][..], &[n; 12]].concat();
    for n in 0..50 {
        let answer = phone.ask(peer_addr, &question(n)).await;
        assert_eq!(answer, Answer::Udp(question(n)));
    }
    let before = sorted();
    assert_eq!(
        before.len(),
        2,
        "one address of the phone, one of the relay"
    );
    assert!(before[0] < 5 && before[1] == 50, "{before:?}");

    // Another network may forbid calls, so this one goes on directly.
    pool.network_changed(true).await;
    for n in 0..20 {
        let answer = phone.ask(peer_addr, &question(n)).await;
        assert_eq!(answer, Answer::Udp(question(n)));
    }
    assert_eq!(sorted(), [before[0] + 20, 50]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unusual_dns_records_fail_cleanly_when_no_server_answers() {
    let phone = RawPhone::start(None, Vec::new());
    let dns = SocketAddrV4::new(skymux_tun::DNS_SERVER, 53);
    let Answer::Udp(reply) = phone.ask(dns, &query("example.com", 16)).await else {
        panic!("refused");
    };
    assert_eq!(reply[..4], [0x12, 0x34, 0x81, 0x82]);
    let first = phone.look_up("a.example").await.unwrap();
    assert_eq!(
        phone.look_up("b.example").await.unwrap(),
        Ipv4Addr::from(u32::from(first) + 1)
    );
    assert_eq!(phone.look_up("printer").await, None);
}

/// Answers one DNS query with itself, marked as a reply that found nothing.
async fn dns_server() -> SocketAddr {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = [0; 512];
        let (len, from) = socket.recv_from(&mut buf).await.unwrap();
        (buf[2], buf[3]) = (0x81, 0x80);
        socket.send_to(&buf[..len], from).await.unwrap();
    });
    address
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unusual_dns_records_are_asked_of_the_network_the_phone_is_on_now() {
    let phone = RawPhone::start(None, vec![dns_server().await]);
    let dns = SocketAddrV4::new(skymux_tun::DNS_SERVER, 53);
    let question = query("_sip._tcp.example.com", 33);
    let found =
        |answer| matches!(answer, Answer::Udp(reply) if reply[..4] == [0x12, 0x34, 0x81, 0x80]);
    assert!(found(phone.ask(dns, &question).await));

    // That server was on the Wi-Fi which the phone has left, so it is silent from here on.
    phone.tun.use_dns_servers(vec![dns_server().await]);
    assert!(found(phone.ask(dns, &question).await));
}
