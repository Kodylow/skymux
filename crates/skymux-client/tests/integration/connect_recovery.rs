//! What the pool does when connecting fails, and how it reports it.

use crate::common::{
    free_addr, http_get_raw, loopback_egress_policy, serve, start_engine, start_test_pool,
    status_line,
};
use rustls::HandshakeKind;
use skymux_client::ClientListenConfig;
use skymux_core::{CarrierPool, ConnectFailureReason, PoolConfig, StreamEvent};
use skymux_net::{
    build_client_tls_config, build_server_tls_config, generate_mtls_pki, parse_server_name,
};
use skymux_relay::{run_relay, run_ws_relay, NoApp, RelayConfig};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const TOKEN: &str = "9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e7b0d5a3f";

fn pki(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("skymux-recovery-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    generate_mtls_pki(&dir, &["127.0.0.1".to_string(), "localhost".to_string()]).unwrap();
    dir
}

fn client_tls(ca: &Path, identity: &Path) -> Arc<rustls::ClientConfig> {
    build_client_tls_config(
        &ca.join("ca.crt"),
        &identity.join("client.crt"),
        &identity.join("client.key"),
    )
    .unwrap()
}

async fn start_mtls_relay(dir: &Path) -> SocketAddr {
    let addr = free_addr().await;
    let tls = build_server_tls_config(
        &dir.join("ca.crt"),
        &dir.join("relay.crt"),
        &dir.join("relay.key"),
    )
    .unwrap();
    serve(run_relay(
        RelayConfig {
            listen_addr: addr.to_string(),
            egress_policy: loopback_egress_policy(),
            ..RelayConfig::default()
        },
        tls,
    ))
    .await;
    addr
}

fn pool_config(relay_addr: String) -> PoolConfig {
    let mut cfg = PoolConfig::default();
    cfg.relay_addr = relay_addr;
    cfg.num_carriers = 8;
    cfg.optimistic_open = true;
    cfg.priority_scheduling = true;
    cfg.blackhole_watchdog = true;
    cfg
}

async fn wait_for_failure(pool: &CarrierPool, want: ConnectFailureReason) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let got = pool.metrics().await.last_failure.map(|f| f.reason);
        if got == Some(want) {
            return;
        }
        assert!(Instant::now() < deadline, "wanted {want:?}, got {got:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for_answer(pool: &CarrierPool, carriers: usize) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let m = pool.metrics().await;
        if m.healthy_carriers >= carriers && m.last_failure.is_none() {
            return;
        }
        assert!(Instant::now() < deadline, "pool did not connect: {m:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn rejected_token_is_reported_without_getting_the_address_blocked() {
    let relay = free_addr().await;
    serve(run_ws_relay(
        RelayConfig {
            listen_addr: relay.to_string(),
            ..RelayConfig::default()
        },
        TOKEN.to_string(),
        Arc::new(NoApp),
    ))
    .await;
    let get = format!("GET /healthz HTTP/1.1\r\nHost: {relay}\r\nConnection: close\r\n\r\n");
    http_get_raw(relay, &get).await;

    let mut cfg = pool_config(format!("ws://{relay}/mux"));
    cfg.auth_token = Some("an-expired-pass".to_string());
    cfg.allow_insecure_ws = true;
    let pool = CarrierPool::start_ws(cfg).unwrap();
    // This page goes out with the first try, before the relay has looked at the pass.
    let early = pool.open_stream("example.com", 443).await;
    wait_for_failure(&pool, ConnectFailureReason::PassRejected).await;
    if let Ok(mut early) = early {
        let end = tokio::time::timeout(Duration::from_secs(1), early.recv()).await;
        assert!(
            matches!(end, Ok(None | Some(StreamEvent::Rst))),
            "got {end:?}"
        );
    }
    let json = serde_json::to_value(pool.metrics().await).unwrap();
    assert_eq!(json["last_failure"]["reason"], "pass_rejected");

    let t0 = Instant::now();
    assert!(pool.open_stream("example.com", 443).await.is_err());
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "must not wait it out"
    );

    // Past the other slots' head start: the relay must still serve its web pages here.
    // Small steps of a skipped clock leave the connections real time to be refused.
    for _ in 0..60 {
        tokio::time::pause();
        tokio::time::advance(Duration::from_millis(100)).await;
        tokio::time::resume();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let resp = http_get_raw(relay, &get).await;
    assert!(
        status_line(&resp).starts_with("HTTP/1.1"),
        "address blocked"
    );
}

#[tokio::test]
async fn failure_reasons_tell_network_tls_and_certificate_apart() {
    let (relay_pki, other_pki) = (pki("relay"), pki("other"));
    let relay = start_mtls_relay(&relay_pki).await.to_string();

    let nobody = free_addr().await.to_string();
    let good = client_tls(&relay_pki, &relay_pki);
    let unreachable = CarrierPool::start(pool_config(nobody), good.clone()).unwrap();
    let wrong_ca = client_tls(&other_pki, &relay_pki);
    let distrusted = CarrierPool::start(pool_config(relay.clone()), wrong_ca).unwrap();
    wait_for_failure(&unreachable, ConnectFailureReason::RelayUnreachable).await;
    wait_for_failure(&distrusted, ConnectFailureReason::TlsFailed).await;

    let relay = start_mtls_relay(&relay_pki).await.to_string();
    let wrong_identity = client_tls(&relay_pki, &other_pki);
    let rejected = CarrierPool::start(pool_config(relay), wrong_identity).unwrap();
    wait_for_failure(&rejected, ConnectFailureReason::PassRejected).await;

    for dir in [relay_pki, other_pki] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[tokio::test]
async fn network_change_replaces_every_carrier() {
    let dir = pki("network");
    let relay = start_mtls_relay(&dir).await.to_string();
    let pool = CarrierPool::start(pool_config(relay), client_tls(&dir, &dir)).unwrap();
    wait_for_answer(&pool, 2).await;
    pool.network_changed(true).await;
    assert_eq!(pool.metrics().await.healthy_carriers, 0);
    wait_for_answer(&pool, 2).await;
    let _ = std::fs::remove_dir_all(dir);
}

/// A TCP forwarder whose existing connections can be frozen without closing them.
async fn start_freezable_link(upstream: SocketAddr) -> (SocketAddr, impl Fn()) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (freeze, _) = tokio::sync::broadcast::channel::<()>(1);
    let on_accept = freeze.clone();
    tokio::spawn(async move {
        while let Ok((mut near, _)) = listener.accept().await {
            let mut frozen = on_accept.subscribe();
            tokio::spawn(async move {
                let mut far = TcpStream::connect(upstream).await.unwrap();
                tokio::select! {
                    _ = tokio::io::copy_bidirectional(&mut near, &mut far) => {}
                    _ = frozen.recv() => std::future::pending::<()>().await,
                }
            });
        }
    });
    (addr, move || {
        let _ = freeze.send(());
    })
}

#[tokio::test]
async fn page_opened_during_a_handoff_survives_losing_every_carrier() {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_port = origin.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = origin.accept().await {
            tokio::spawn(async move {
                let mut hello = [0u8; 64];
                if s.read(&mut hello).await.is_ok() {
                    let _ = s.write_all(b"reply").await;
                }
            });
        }
    });
    let dir = pki("handoff");
    let relay = start_mtls_relay(&dir).await;
    let (link, freeze) = start_freezable_link(relay).await;
    let pool = CarrierPool::start(pool_config(link.to_string()), client_tls(&dir, &dir)).unwrap();
    let socks = free_addr().await;
    let listen = ClientListenConfig {
        socks_listen: socks.to_string(),
        http_listen: "127.0.0.1:0".to_string(),
        accel_listen: None,
        control_listen: None,
        ..ClientListenConfig::default()
    };
    start_engine(pool.clone(), listen).await;
    wait_for_answer(&pool, 2).await;

    freeze();
    let mut browser = TcpStream::connect(socks).await.unwrap();
    browser.write_all(&[5, 1, 0]).await.unwrap();
    browser.read_exact(&mut [0u8; 2]).await.unwrap();
    let mut connect = vec![5, 1, 0, 1, 127, 0, 0, 1];
    connect.extend(origin_port.to_be_bytes());
    browser.write_all(&connect).await.unwrap();
    browser.read_exact(&mut [0u8; 10]).await.unwrap();
    browser.write_all(&[0x16, 3, 1, 0, 2, 1, 0]).await.unwrap();
    let mut reply = [0u8; 5];
    tokio::time::timeout(Duration::from_secs(6), browser.read_exact(&mut reply))
        .await
        .expect("no reply after the handoff")
        .expect("connection closed instead of recovering");
    assert_eq!(&reply, b"reply");
    let _ = std::fs::remove_dir_all(dir);
}

/// Starts the local HTTP proxy for `pool`.
async fn start_http_proxy(pool: &Arc<CarrierPool>) -> SocketAddr {
    let http = free_addr().await;
    let listen = ClientListenConfig {
        socks_listen: "127.0.0.1:0".to_string(),
        http_listen: http.to_string(),
        accel_listen: None,
        control_listen: None,
        ..ClientListenConfig::default()
    };
    start_engine(pool.clone(), listen).await;
    http
}

#[tokio::test]
async fn transfers_in_both_directions_survive_losing_every_carrier() {
    const PART: usize = 1 << 20;
    const LOSSES: usize = 5;
    let echo = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let echo_addr = echo.local_addr().unwrap();
    let (again, mut dialled_again) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (sock, _) = echo.accept().await.unwrap();
        let (mut rd, mut wr) = sock.into_split();
        tokio::io::copy(&mut rd, &mut wr).await.unwrap();
        wr.shutdown().await.unwrap();
        let _ = again.send(echo.accept().await.is_ok());
    });
    let (dir, pool) = start_test_pool("survive", loopback_egress_policy()).await;
    let http = start_http_proxy(&pool).await;
    wait_for_answer(&pool, 1).await;
    let mut s = TcpStream::connect(http).await.unwrap();
    s.write_all(format!("CONNECT {echo_addr} HTTP/1.1\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(s.read_u8().await.unwrap());
    }

    let sent: Vec<u8> = (0..LOSSES * PART).map(|i| (i % 251) as u8).collect();
    let (mut rd, mut wr) = s.into_split();
    let to_send = sent.clone();
    let losing = pool.clone();
    let sender = tokio::spawn(async move {
        for part in to_send.chunks(PART) {
            wr.write_all(part).await.unwrap();
            // Bytes are in flight in both directions now.
            losing.network_changed(true).await;
        }
        wr.shutdown().await.unwrap();
    });
    let mut echoed = Vec::new();
    tokio::time::timeout(Duration::from_secs(20), rd.read_to_end(&mut echoed))
        .await
        .expect("transfer stalled")
        .expect("transfer failed");
    assert!(echoed == sent, "{} of {} bytes", echoed.len(), sent.len());
    sender.await.unwrap();
    // However often its carriers change, the relay connects to the server once.
    assert!(
        dialled_again.try_recv().is_err(),
        "dialled the server twice"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn download_cut_off_by_the_server_fails_instead_of_ending() {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = origin.local_addr().unwrap();
    let (cut, wait_cut) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let (mut s, _) = origin.accept().await.unwrap();
        s.write_all(b"half a file").await.unwrap();
        wait_cut.await.unwrap();
        s.set_zero_linger().unwrap();
    });
    let (dir, pool) = start_test_pool("cut-off", loopback_egress_policy()).await;
    let http = start_http_proxy(&pool).await;
    wait_for_answer(&pool, 1).await;
    let mut s = TcpStream::connect(http).await.unwrap();
    s.write_all(format!("GET http://{origin_addr}/ HTTP/1.0\r\n\r\n").as_bytes())
        .await
        .unwrap();
    s.read_exact(&mut [0u8; 11]).await.unwrap();
    cut.send(()).unwrap();
    let err = s.read(&mut [0u8; 1]).await.expect_err("looked complete");
    assert_eq!(err.kind(), std::io::ErrorKind::ConnectionReset);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn server_that_speaks_first_is_heard() {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = origin.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut s, _) = origin.accept().await.unwrap();
        s.write_all(b"SSH-2.0-test\r\n").await.unwrap();
        std::future::pending::<()>().await;
    });
    let (dir, pool) = start_test_pool("server-first", loopback_egress_policy()).await;
    let http = free_addr().await;
    let listen = ClientListenConfig {
        socks_listen: "127.0.0.1:0".to_string(),
        http_listen: http.to_string(),
        accel_listen: None,
        control_listen: None,
        ..ClientListenConfig::default()
    };
    start_engine(pool.clone(), listen).await;
    wait_for_answer(&pool, 1).await;
    let mut s = TcpStream::connect(http).await.unwrap();
    s.write_all(format!("CONNECT {origin_addr} HTTP/1.1\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut got = Vec::new();
    while !got.ends_with(b"SSH-2.0-test\r\n") {
        let n = tokio::time::timeout(Duration::from_secs(3), s.read_buf(&mut got))
            .await
            .expect("banner never arrived")
            .unwrap();
        assert_ne!(n, 0, "closed before the banner");
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn relay_resumes_sessions_after_many_other_clients() {
    let dir = pki("resume");
    let acceptor = tokio_rustls::TlsAcceptor::from(
        build_server_tls_config(
            &dir.join("ca.crt"),
            &dir.join("relay.crt"),
            &dir.join("relay.key"),
        )
        .unwrap(),
    );
    let handshake = |tls: Arc<rustls::ClientConfig>| {
        let acceptor = acceptor.clone();
        async move {
            let (near, far) = tokio::io::duplex(64 * 1024);
            let relay = tokio::spawn(async move {
                let mut s = acceptor.accept(far).await.unwrap();
                s.write_all(b"x").await.unwrap();
                s.flush().await.unwrap();
                s
            });
            let mut s = tokio_rustls::TlsConnector::from(tls)
                .connect(parse_server_name("localhost").unwrap(), near)
                .await
                .unwrap();
            // Tickets arrive ahead of the first byte of data.
            s.read_exact(&mut [0u8; 1]).await.unwrap();
            let _relay = relay.await.unwrap();
            s.get_ref().1.handshake_kind().unwrap()
        }
    };
    let ours = client_tls(&dir, &dir);
    assert_eq!(handshake(ours.clone()).await, HandshakeKind::Full);
    for _ in 0..200 {
        handshake(client_tls(&dir, &dir)).await;
    }
    assert_eq!(handshake(ours).await, HandshakeKind::Resumed);
    let _ = std::fs::remove_dir_all(dir);
}
