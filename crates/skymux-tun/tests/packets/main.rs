//! Apps' packets in at one end, real servers and a real relay at the other. The VPN interface is
//! a pair of datagram sockets, so no privileges are needed, and a second TCP stack stands in for
//! the phone's kernel.
#![cfg(target_os = "linux")]

mod phone;

use phone::{query, relay_pool, serve, unreachable_relay, Answer, Phone, RawPhone, Site};
use std::net::{Ipv4Addr, SocketAddrV4};
use tokio::net::UdpSocket;

fn bytes(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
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
    let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let std::net::SocketAddr::V4(peer_addr) = peer.local_addr().unwrap() else {
        unreachable!()
    };
    tokio::spawn(async move {
        let mut buf = [0; 2048];
        while let Ok((len, from)) = peer.recv_from(&mut buf).await {
            let _ = peer.send_to(&buf[..len], from).await;
        }
    });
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
    let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let std::net::SocketAddr::V4(peer_addr) = peer.local_addr().unwrap() else {
        unreachable!()
    };
    tokio::spawn(async move {
        let mut buf = [0; 2048];
        while let Ok((len, from)) = peer.recv_from(&mut buf).await {
            let _ = peer.send_to(&buf[..len], from).await;
        }
    });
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
