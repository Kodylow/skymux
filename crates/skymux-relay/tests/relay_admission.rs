use skymux_proto::{parse_server_name, read_frame, write_frame, Frame, FrameType, PROTO_MAGIC};
use skymux_relay::{run_relay, run_ws_relay, RelayConfig};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsConnector;

const STRONG_TEST_TOKEN: &str = "9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e7b0d5a3f";

#[tokio::test]
async fn ws_relay_enforces_max_connections_cap() {
    let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = probe.local_addr().unwrap();
    drop(probe);

    let cfg = RelayConfig {
        listen_addr: addr.to_string(),
        max_connections: 1,
        ..RelayConfig::default()
    };
    let srv = tokio::spawn(async move {
        let _ = run_ws_relay(cfg, "9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e".to_string()).await;
    });
    tokio::time::sleep(Duration::from_millis(80)).await;

    // First connection holds the single permit (doesn't send anything yet, stays in peek timeout)
    let _conn1 = TcpStream::connect(addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;

    // Second connection should be dropped immediately because max_connections == 1
    let mut conn2 = TcpStream::connect(addr).await.unwrap();
    let mut buf = [0u8; 64];
    let n = tokio::time::timeout(Duration::from_millis(500), conn2.read(&mut buf))
        .await
        .expect("excess connection should close promptly")
        .unwrap();
    assert_eq!(n, 0, "excess connection must be closed immediately");

    srv.abort();
}

#[tokio::test]
async fn mtls_relay_enforces_max_connections_cap_and_recovers() {
    struct TempDirGuard(PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let tmp = std::env::temp_dir().join(format!(
        "skymux-relay-mtls-cap-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let _guard = TempDirGuard(tmp.clone());

    let sans = vec!["127.0.0.1".to_string(), "localhost".to_string()];
    skymux_proto::generate_mtls_pki(&tmp, &sans).unwrap();
    let srv_tls = skymux_proto::build_server_tls_config(
        &tmp.join("ca.crt"),
        &tmp.join("relay.crt"),
        &tmp.join("relay.key"),
    )
    .unwrap();
    let cli_tls = skymux_proto::build_client_tls_config(
        &tmp.join("ca.crt"),
        &tmp.join("client.crt"),
        &tmp.join("client.key"),
    )
    .unwrap();
    let connector = TlsConnector::from(cli_tls);

    let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = probe.local_addr().unwrap();
    drop(probe);

    let cfg = RelayConfig {
        listen_addr: addr.to_string(),
        max_connections: 1,
        ..RelayConfig::default()
    };
    let srv = tokio::spawn(async move {
        let _ = run_relay(cfg, srv_tls).await;
    });

    // Wait for the relay listener to bind, then establish a full mTLS carrier.
    let deadline = Instant::now() + Duration::from_secs(3);
    let tcp1 = loop {
        match TcpStream::connect(addr).await {
            Ok(s) => break s,
            Err(e) if Instant::now() < deadline => {
                let _ = e;
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            Err(e) => panic!("mTLS relay failed to start listening: {e}"),
        }
    };
    let mut conn1 = tokio::time::timeout(
        Duration::from_secs(2),
        connector.connect(parse_server_name("127.0.0.1").unwrap(), tcp1),
    )
    .await
    .expect("first mTLS handshake should complete promptly")
    .unwrap();
    conn1.write_all(PROTO_MAGIC).await.unwrap();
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
        let tcp3 = TcpStream::connect(addr).await.unwrap();
        match tokio::time::timeout(
            Duration::from_secs(2),
            connector.connect(parse_server_name("127.0.0.1").unwrap(), tcp3),
        )
        .await
        {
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
    srv.abort();
}

#[tokio::test]
async fn ws_relay_fails_closed_on_weak_auth_token() {
    let cfg = RelayConfig {
        listen_addr: "127.0.0.1:0".to_string(),
        ..RelayConfig::default()
    };
    let err = run_ws_relay(cfg.clone(), "too-short".to_string())
        .await
        .expect_err("short token must fail closed");
    assert!(err.to_string().contains("too short"));

    let err2 = run_ws_relay(cfg, "a".repeat(48))
        .await
        .expect_err("trivial repeated token must fail closed");
    assert!(err2.to_string().contains("entropy"));
}

#[tokio::test]
async fn ws_relay_rate_limits_repeated_failed_auth_with_backoff() {
    let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = probe.local_addr().unwrap();
    drop(probe);

    let cfg = RelayConfig {
        listen_addr: addr.to_string(),
        auth_failure_threshold: 2,
        auth_backoff_base_ms: 400,
        auth_backoff_max_ms: 2_000,
        ..RelayConfig::default()
    };
    let srv = tokio::spawn(async move {
        let _ = run_ws_relay(cfg, STRONG_TEST_TOKEN.to_string()).await;
    });
    tokio::time::sleep(Duration::from_millis(80)).await;

    let bad_upgrade = format!(
        "GET /mux HTTP/1.1\r\n\
         Host: {addr}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\
         Authorization: Bearer wrong-token\r\n\r\n"
    );

    // First two failed handshakes receive HTTP 401 and trip the backoff threshold.
    for attempt in 0..2 {
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(bad_upgrade.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(2), s.read_to_end(&mut resp))
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&resp);
        assert!(
            text.starts_with("HTTP/1.1 401"),
            "attempt {attempt} expected 401, got: {text}"
        );
    }

    // Third connection from the same IP during backoff must be dropped immediately (0 bytes / EOF).
    tokio::time::sleep(Duration::from_millis(30)).await;
    let mut blocked = TcpStream::connect(addr).await.unwrap();
    let _ = blocked.write_all(bad_upgrade.as_bytes()).await;
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(Duration::from_millis(300), blocked.read_to_end(&mut buf))
        .await
        .expect("rate-limited IP must be dropped promptly");
    assert!(
        buf.is_empty(),
        "rate-limited IP should be dropped before HTTP response, got: {:?}",
        String::from_utf8_lossy(&buf)
    );

    // After the backoff window expires, the IP is allowed to attempt handshake again.
    tokio::time::sleep(Duration::from_millis(450)).await;
    let mut after_backoff = TcpStream::connect(addr).await.unwrap();
    after_backoff
        .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut health = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(2),
        after_backoff.read_to_end(&mut health),
    )
    .await
    .unwrap()
    .unwrap();
    let health_text = String::from_utf8_lossy(&health);
    assert!(
        health_text.starts_with("HTTP/1.1 200 OK"),
        "expected health response after backoff expiry, got: {health_text}"
    );
    assert!(health_text.contains("\"zero_knowledge\":true"));

    srv.abort();
}

#[tokio::test]
async fn mtls_relay_rate_limits_repeated_failed_handshakes_with_backoff() {
    let tmp = std::env::temp_dir().join(format!(
        "skymux-relay-mtls-rl-{}",
        std::process::id() ^ 0x5a5a
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let sans = vec!["127.0.0.1".to_string(), "localhost".to_string()];
    skymux_proto::generate_mtls_pki(&tmp, &sans).unwrap();
    let srv_tls = skymux_proto::build_server_tls_config(
        &tmp.join("ca.crt"),
        &tmp.join("relay.crt"),
        &tmp.join("relay.key"),
    )
    .unwrap();

    let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = probe.local_addr().unwrap();
    drop(probe);

    let cfg = RelayConfig {
        listen_addr: addr.to_string(),
        auth_failure_threshold: 2,
        auth_backoff_base_ms: 500,
        auth_backoff_max_ms: 2_000,
        ..RelayConfig::default()
    };
    let srv = tokio::spawn(async move {
        let _ = run_relay(cfg, srv_tls).await;
    });
    tokio::time::sleep(Duration::from_millis(80)).await;

    // Send two bogus non-TLS payloads to trigger mTLS handshake failures.
    for _ in 0..2 {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let _ = s.write_all(b"NOT_A_TLS_CLIENT_HELLO\r\n").await;
        let mut sink = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(2), s.read_to_end(&mut sink)).await;
    }

    // Next connection during backoff is dropped immediately at accept (no TLS alert bytes).
    tokio::time::sleep(Duration::from_millis(30)).await;
    let mut blocked = TcpStream::connect(addr).await.unwrap();
    let mut buf = [0u8; 64];
    let n = tokio::time::timeout(Duration::from_millis(300), blocked.read(&mut buf))
        .await
        .expect("backoff-blocked mTLS peer must be closed promptly")
        .unwrap();
    assert_eq!(
        n, 0,
        "blocked peer must see immediate EOF without TLS alert"
    );

    srv.abort();
    let _ = std::fs::remove_dir_all(&tmp);
}
