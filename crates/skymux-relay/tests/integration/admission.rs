use crate::common::{free_addr, serve, MtlsRelay};
use skymux_proto::{read_frame, write_frame, Frame, FrameType, PROTO_MAGIC};
use skymux_relay::{run_ws_relay, NoApp, RelayConfig};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const STRONG_TEST_TOKEN: &str = "9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e7b0d5a3f";

#[tokio::test]
async fn a_full_relay_ends_strangers_connections_and_never_devices() {
    let addr = free_addr();

    let cfg = RelayConfig {
        listen_addr: addr.to_string(),
        max_connections: 1,
        ..RelayConfig::default()
    };
    serve(run_ws_relay(
        cfg,
        STRONG_TEST_TOKEN.to_string(),
        Arc::new(NoApp),
    ))
    .await;

    // A stranger who stays silent has the only slot, until a device comes.
    let mut stranger = TcpStream::connect(addr).await.unwrap();
    let mut device = TcpStream::connect(addr).await.unwrap();
    let request = format!(
        "GET / HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Authorization: Bearer {STRONG_TEST_TOKEN}\r\n\r\n"
    );
    device.write_all(request.as_bytes()).await.unwrap();
    let mut answer = [0; 12];
    device.read_exact(&mut answer).await.unwrap();
    assert_eq!(&answer, b"HTTP/1.1 101");
    assert!(read_all(&mut stranger).await.is_empty());

    // A device that is in keeps its slot, so whoever comes next is turned away.
    let mut next = TcpStream::connect(addr).await.unwrap();
    assert!(read_all(&mut next).await.is_empty());
    let mut rest = vec![0; 4096];
    loop {
        let more = tokio::time::timeout(Duration::from_millis(200), device.read(&mut rest));
        match more.await {
            Ok(read) => assert_ne!(read.unwrap(), 0, "the device was thrown out"),
            Err(_) => break,
        }
    }
}

#[tokio::test]
async fn mtls_relay_enforces_max_connections_cap_and_recovers() {
    let relay = MtlsRelay::start(RelayConfig {
        max_connections: 1,
        ..RelayConfig::default()
    })
    .await;
    let addr = relay.addr;

    let mut conn1 = tokio::time::timeout(Duration::from_secs(2), relay.carrier())
        .await
        .expect("first mTLS handshake should complete promptly");
    write_frame(&mut conn1, &Frame::ping(1, 100)).await.unwrap();
    conn1.flush().await.unwrap();
    let pong1 = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut conn1))
        .await
        .expect("first mTLS carrier should answer ping")
        .unwrap();
    assert_eq!(pong1.frame_type, FrameType::Pong);

    // Second concurrent connection must be dropped immediately because max_connections == 1.
    let mut conn2 = TcpStream::connect(addr).await.unwrap();
    let mut buf = [0u8; 64];
    let n = tokio::time::timeout(Duration::from_millis(500), conn2.read(&mut buf))
        .await
        .expect("excess mTLS connection should close promptly")
        .unwrap();
    assert_eq!(n, 0, "excess mTLS connection must be closed immediately");

    // Disconnect the first carrier so its semaphore permit is released.
    drop(conn1);

    // Confirm a failed handshake also releases its permit rather than leaking it.
    let failed_deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_tls_alert = false;
    while Instant::now() < failed_deadline {
        let mut bad = TcpStream::connect(addr).await.unwrap();
        let _ = bad.write_all(b"NOT_A_TLS_CLIENT_HELLO\r\n").await;
        let mut sink = Vec::new();
        let _ = tokio::time::timeout(Duration::from_millis(500), bad.read_to_end(&mut sink)).await;
        if !sink.is_empty() {
            saw_tls_alert = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        saw_tls_alert,
        "malformed handshake must acquire the released permit and receive a TLS alert"
    );

    // A fresh mTLS carrier must now succeed and answer Ping/Pong.
    let recover_deadline = Instant::now() + Duration::from_secs(3);
    let mut conn3 = loop {
        match tokio::time::timeout(Duration::from_secs(2), relay.handshake()).await {
            Ok(Ok(tls)) => break tls,
            _ if Instant::now() < recover_deadline => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Ok(Err(e)) => panic!("replacement mTLS handshake failed after permit release: {e}"),
            Err(_) => panic!("replacement mTLS handshake timed out after permit release"),
        }
    };
    conn3.write_all(PROTO_MAGIC).await.unwrap();
    write_frame(&mut conn3, &Frame::ping(2, 200)).await.unwrap();
    conn3.flush().await.unwrap();
    let pong3 = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut conn3))
        .await
        .expect("replacement mTLS carrier should answer ping")
        .unwrap();
    assert_eq!(pong3.frame_type, FrameType::Pong);

    drop(conn3);
}

#[tokio::test]
async fn ws_relay_fails_closed_on_weak_auth_token() {
    let cfg = RelayConfig {
        listen_addr: "127.0.0.1:0".to_string(),
        ..RelayConfig::default()
    };
    let err = run_ws_relay(cfg.clone(), "too-short".to_string(), Arc::new(NoApp))
        .await
        .expect_err("short token must fail closed");
    assert!(err.to_string().contains("too short"));

    let err2 = run_ws_relay(cfg, "a".repeat(48), Arc::new(NoApp))
        .await
        .expect_err("trivial repeated token must fail closed");
    assert!(err2.to_string().contains("entropy"));
}

#[tokio::test]
async fn junk_handshakes_do_not_lock_out_a_device_at_the_same_address() {
    let relay = MtlsRelay::start(RelayConfig {
        max_connections: 20,
        auth_failure_threshold: 1,
        auth_backoff_base_ms: 60_000,
        ..RelayConfig::default()
    })
    .await;
    for _ in 0..3 {
        let mut junk = TcpStream::connect(relay.addr).await.unwrap();
        junk.write_all(b"NOT_A_TLS_CLIENT_HELLO\r\n").await.unwrap();
        let alert = read_all(&mut junk).await;
        assert!(!alert.is_empty(), "turned away before its handshake");
    }
    // Unfinished handshakes hold every slot, and the oldest one gives way.
    let mut idle = Vec::new();
    for _ in 0..20 {
        idle.push(TcpStream::connect(relay.addr).await.unwrap());
    }
    let handshake = tokio::time::timeout(Duration::from_secs(2), relay.handshake());
    handshake.await.expect("held up").expect("refused");
    assert!(read_all(&mut idle[0]).await.is_empty());
    let mut byte = [0; 1];
    let last = tokio::time::timeout(Duration::from_millis(200), idle[19].read(&mut byte));
    assert!(last.await.is_err(), "a recent handshake was ended");
}

/// Everyone on a plane shares one address, and all of them reconnect after an outage.
#[tokio::test]
async fn devices_at_one_address_connect_at_the_same_moment() {
    let relay = MtlsRelay::start(RelayConfig::default()).await;
    let mut dialed = Vec::new();
    for _ in 0..25 * 8 {
        dialed.push(TcpStream::connect(relay.addr).await.unwrap());
    }
    let handshakes = dialed.into_iter().map(|tcp| relay.handshake_on(tcp));
    let done = futures_util::future::join_all(handshakes);
    let done = tokio::time::timeout(Duration::from_secs(30), done).await;
    let failed = done.expect("held up").iter().filter(|r| r.is_err()).count();
    assert_eq!(failed, 0, "of 200 handshakes");
}

/// Everything the relay sends until it closes the connection.
async fn read_all(conn: &mut TcpStream) -> Vec<u8> {
    let mut all = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(2), conn.read_to_end(&mut all))
        .await
        .expect("the relay kept the connection open");
    all
}
