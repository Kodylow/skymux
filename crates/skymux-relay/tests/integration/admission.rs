use crate::common::{free_addr, serve, MtlsRelay};
use skymux_proto::{read_frame, write_frame, Frame, FrameType, PROTO_MAGIC};
use skymux_relay::{run_ws_relay, NoApp, RelayConfig};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const STRONG_TEST_TOKEN: &str = "9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e7b0d5a3f";

#[tokio::test]
async fn ws_relay_enforces_max_connections_cap() {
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

    // First connection holds the single permit (doesn't send anything yet, stays in peek timeout).
    // Connections are accepted in the order they were made, so no wait is needed.
    let _conn1 = TcpStream::connect(addr).await.unwrap();

    // Second connection should be dropped immediately because max_connections == 1
    let mut conn2 = TcpStream::connect(addr).await.unwrap();
    let mut buf = [0u8; 64];
    let n = tokio::time::timeout(Duration::from_millis(500), conn2.read(&mut buf))
        .await
        .expect("excess connection should close promptly")
        .unwrap();
    assert_eq!(n, 0, "excess connection must be closed immediately");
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
async fn mtls_relay_rate_limits_repeated_failed_handshakes_with_backoff() {
    let relay = MtlsRelay::start(RelayConfig {
        auth_failure_threshold: 2,
        auth_backoff_base_ms: 5_000,
        auth_backoff_max_ms: 5_000,
        ..RelayConfig::default()
    })
    .await;

    // Each malformed handshake below the threshold is answered with a TLS alert.
    for attempt in 0..2 {
        let alert = send_bogus_handshake(relay.addr).await;
        assert!(!alert.is_empty(), "attempt {attempt} should see an alert");
    }

    // Once the threshold is reached the peer is closed at accept, with no alert bytes. The relay
    // records a failure just after sending its alert, so allow it a moment to engage.
    let deadline = Instant::now() + Duration::from_secs(2);
    while !send_bogus_handshake(relay.addr).await.is_empty() {
        assert!(Instant::now() < deadline, "backoff never engaged");
    }
}

/// Send bytes that are not TLS and return whatever the relay answers before closing.
async fn send_bogus_handshake(addr: SocketAddr) -> Vec<u8> {
    let mut conn = TcpStream::connect(addr).await.unwrap();
    let _ = conn.write_all(b"NOT_A_TLS_CLIENT_HELLO\r\n").await;
    let mut resp = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(2), conn.read_to_end(&mut resp))
        .await
        .expect("relay must close a malformed handshake promptly");
    resp
}
