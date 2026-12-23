use crate::carrier::handle_carrier;
use crate::config::RelayConfig;
use crate::dns::{build_edge_tls_config, DnsCache};
use crate::edge::{run_edge_request, OriginFetcher};
use bytes::Bytes;
use skymux_net::EgressPolicy;
use skymux_proto::{
    read_frame, write_frame, EdgeRequest, Frame, FrameType, DEFAULT_STREAM_WINDOW, MAX_CHUNK_LEN,
    PROTO_MAGIC,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Mutex};

#[tokio::test]
async fn carrier_enforces_per_carrier_edge_concurrency_limit() {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = origin.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = origin.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                tokio::time::sleep(Duration::from_millis(250)).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
                let _ = sock.shutdown().await;
            });
        }
    });

    let (mut client_io, server_io) = tokio::io::duplex(64 * 1024);
    let cfg = Arc::new(RelayConfig {
        egress_policy: EgressPolicy {
            allow_loopback: true,
            allow_private: false,
            allowed_ports: None,
        },
        max_edge_requests_per_carrier: 1,
        zero_knowledge: false,
        ..RelayConfig::default()
    });
    let dns = Arc::new(DnsCache::new(60, 16));
    let edge_tls = build_edge_tls_config(None).unwrap();
    let active_interactive = Arc::new(AtomicUsize::new(0));

    let carrier_task = tokio::spawn(async move {
        let _ = handle_carrier(server_io, edge_tls, cfg, dns, active_interactive).await;
    });

    client_io.write_all(PROTO_MAGIC).await.unwrap();
    let req = EdgeRequest {
        method: "GET".to_string(),
        url: format!("http://{origin_addr}/slow"),
        headers: vec![],
        body: vec![],
    };
    let payload = Bytes::from(serde_json::to_vec(&req).unwrap());
    write_frame(
        &mut client_io,
        &Frame::new(FrameType::EdgeReq, 10, payload.clone()),
    )
    .await
    .unwrap();
    write_frame(&mut client_io, &Frame::new(FrameType::EdgeReq, 11, payload))
        .await
        .unwrap();
    client_io.flush().await.unwrap();

    let first = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut client_io))
        .await
        .unwrap()
        .unwrap();
    let second = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut client_io))
        .await
        .unwrap()
        .unwrap();

    let resps = [
        (
            first.stream_id,
            String::from_utf8_lossy(&first.payload).to_string(),
        ),
        (
            second.stream_id,
            String::from_utf8_lossy(&second.payload).to_string(),
        ),
    ];
    assert!(
        resps
            .iter()
            .any(|(_, body)| body.starts_with("HTTP/1.1 503 ")),
        "expected one 503 concurrency rejection, got: {resps:?}"
    );
    assert!(
        resps
            .iter()
            .any(|(_, body)| body.starts_with("HTTP/1.1 200 ")),
        "expected one 200 response, got: {resps:?}"
    );

    drop(client_io);
    carrier_task.abort();
}

#[tokio::test]
async fn edge_workers_respect_end_to_end_deadline_and_reclaim_on_carrier_disconnect() {
    // Non-reading origin: accepts connections and holds sockets without reading,
    // causing large Edge writes to stall unless deadlines and carrier cancellation work.
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = origin.local_addr().unwrap();
    let held_sockets: Arc<Mutex<Vec<TcpStream>>> = Arc::new(Mutex::new(Vec::new()));
    let held_bg = held_sockets.clone();
    let origin_task = tokio::spawn(async move {
        while let Ok((sock, _)) = origin.accept().await {
            held_bg.lock().await.push(sock);
        }
    });

    let dns = Arc::new(DnsCache::new(60, 16));
    let edge_tls = build_edge_tls_config(None).unwrap();
    let active_interactive = Arc::new(AtomicUsize::new(0));

    // 1) End-to-end deadline must abort a write/read stalled on a non-reading origin.
    let deadline_cfg = Arc::new(RelayConfig {
        egress_policy: EgressPolicy {
            allow_loopback: true,
            allow_private: false,
            allowed_ports: None,
        },
        edge_request_timeout_secs: 1,
        ..RelayConfig::default()
    });
    let (hi_tx, mut hi_rx) = mpsc::channel(4);
    let big_req = EdgeRequest {
        method: "POST".to_string(),
        url: format!("http://{origin_addr}/stall"),
        headers: vec![],
        body: vec![b'Z'; 512 * 1024],
    };
    let payload = Bytes::from(serde_json::to_vec(&big_req).unwrap());
    tokio::time::timeout(
        Duration::from_secs(3),
        run_edge_request(
            1,
            payload.clone(),
            OriginFetcher {
                config: deadline_cfg,
                dns_cache: dns.clone(),
                upstream: edge_tls.clone(),
            },
            hi_tx,
        ),
    )
    .await
    .expect("edge request must finish within end-to-end deadline");
    let timeout_frame = hi_rx.recv().await.unwrap();
    let timeout_body = String::from_utf8_lossy(&timeout_frame.payload);
    assert!(
        timeout_body.starts_with("HTTP/1.1 504 "),
        "expected 504 timeout from stalled origin, got: {timeout_body}"
    );
    held_sockets.lock().await.clear();

    // 2) Repeated disconnect/reconnect cycles must cancel & join Edge workers and close origin sockets.
    let cfg = Arc::new(RelayConfig {
        egress_policy: EgressPolicy {
            allow_loopback: true,
            allow_private: false,
            allowed_ports: None,
        },
        max_edge_requests_per_carrier: 2,
        edge_request_timeout_secs: 15,
        zero_knowledge: false,
        ..RelayConfig::default()
    });

    for round in 0..4u32 {
        let (mut client_io, server_io) = tokio::io::duplex(2 * 1024 * 1024);
        let carrier_task = tokio::spawn(handle_carrier(
            server_io,
            edge_tls.clone(),
            cfg.clone(),
            dns.clone(),
            active_interactive.clone(),
        ));

        client_io.write_all(PROTO_MAGIC).await.unwrap();
        write_frame(
            &mut client_io,
            &Frame::new(FrameType::EdgeReq, round * 10 + 1, payload.clone()),
        )
        .await
        .unwrap();
        write_frame(
            &mut client_io,
            &Frame::new(FrameType::EdgeReq, round * 10 + 2, payload.clone()),
        )
        .await
        .unwrap();
        client_io.flush().await.unwrap();

        let wait_start = Instant::now();
        while held_sockets.lock().await.len() < 2 {
            assert!(
                wait_start.elapsed() < Duration::from_secs(3),
                "origin did not receive both Edge connections in round {round}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        drop(client_io);
        tokio::time::timeout(Duration::from_secs(2), carrier_task)
            .await
            .expect("carrier must cancel and join Edge workers promptly on disconnect")
            .unwrap()
            .ok();

        let sockets: Vec<TcpStream> = held_sockets.lock().await.drain(..).collect();
        assert_eq!(sockets.len(), 2);
        for mut sock in sockets {
            let mut sink = Vec::new();
            tokio::time::timeout(Duration::from_secs(2), sock.read_to_end(&mut sink))
                .await
                .expect("relay must close origin socket when Edge worker is cancelled")
                .unwrap();
        }
    }

    origin_task.abort();
}

#[tokio::test]
async fn zero_knowledge_default_blocks_edge_requests() {
    let cfg = Arc::new(RelayConfig::default());
    assert!(
        cfg.zero_knowledge,
        "RelayConfig::default must enable zero_knowledge"
    );
    assert_eq!(cfg.dns_cache_ttl_secs, 0);

    let (mut client_io, server_io) = tokio::io::duplex(64 * 1024);
    let dns = Arc::new(DnsCache::new(0, 16));
    let edge_tls = build_edge_tls_config(None).unwrap();
    let active_interactive = Arc::new(AtomicUsize::new(0));

    let carrier_task = tokio::spawn(async move {
        let _ = handle_carrier(server_io, edge_tls, cfg, dns, active_interactive).await;
    });

    client_io.write_all(PROTO_MAGIC).await.unwrap();
    let req = EdgeRequest {
        method: "GET".to_string(),
        url: "https://example.com/".to_string(),
        headers: vec![],
        body: vec![],
    };
    write_frame(
        &mut client_io,
        &Frame::new(
            FrameType::EdgeReq,
            42,
            Bytes::from(serde_json::to_vec(&req).unwrap()),
        ),
    )
    .await
    .unwrap();
    client_io.flush().await.unwrap();

    let resp = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut client_io))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resp.frame_type, FrameType::Rst);
    assert_eq!(resp.stream_id, 42);

    drop(client_io);
    carrier_task.abort();
}

#[tokio::test]
async fn carrier_evicts_idle_connection_and_reclaims_stream_tasks() {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = origin.local_addr().unwrap();
    let accepted = Arc::new(Mutex::new(Vec::<TcpStream>::new()));
    let accepted_bg = accepted.clone();
    let origin_task = tokio::spawn(async move {
        while let Ok((sock, _)) = origin.accept().await {
            accepted_bg.lock().await.push(sock);
        }
    });

    let (mut client_io, server_io) = tokio::io::duplex(64 * 1024);
    let cfg = Arc::new(RelayConfig {
        egress_policy: EgressPolicy {
            allow_loopback: true,
            allow_private: false,
            allowed_ports: None,
        },
        carrier_idle_timeout: Duration::from_millis(180),
        ..RelayConfig::default()
    });
    let dns = Arc::new(DnsCache::new(0, 16));
    let edge_tls = build_edge_tls_config(None).unwrap();
    let active_interactive = Arc::new(AtomicUsize::new(0));

    let carrier_task = tokio::spawn(handle_carrier(
        server_io,
        edge_tls,
        cfg,
        dns,
        active_interactive,
    ));

    client_io.write_all(PROTO_MAGIC).await.unwrap();
    write_frame(
        &mut client_io,
        &Frame::open(7, &origin_addr.ip().to_string(), origin_addr.port()),
    )
    .await
    .unwrap();
    client_io.flush().await.unwrap();

    let open_ok = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut client_io))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(open_ok.frame_type, FrameType::OpenOk);

    let res = tokio::time::timeout(Duration::from_secs(2), carrier_task)
        .await
        .expect("idle carrier must be evicted promptly")
        .unwrap();
    let err = res.expect_err("idle carrier should return eviction error");
    assert!(
        err.to_string().contains("idle read timeout"),
        "unexpected error: {err}"
    );

    let mut socks: Vec<TcpStream> = accepted.lock().await.drain(..).collect();
    assert_eq!(socks.len(), 1);
    let mut sink = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), socks[0].read_to_end(&mut sink))
        .await
        .expect("stream task must close origin socket on carrier eviction")
        .unwrap();

    origin_task.abort();
}

#[tokio::test]
async fn carrier_evicts_ping_flood_and_slows_frame_flood() {
    let (mut client_io, server_io) = tokio::io::duplex(64 * 1024);
    let cfg = Arc::new(RelayConfig {
        max_pings_per_sec: 5,
        max_frames_per_sec: 100,
        carrier_idle_timeout: Duration::from_secs(5),
        ..RelayConfig::default()
    });
    let dns = Arc::new(DnsCache::new(0, 16));
    let edge_tls = build_edge_tls_config(None).unwrap();
    let active_interactive = Arc::new(AtomicUsize::new(0));

    let carrier_task = tokio::spawn(handle_carrier(
        server_io,
        edge_tls.clone(),
        cfg,
        dns.clone(),
        active_interactive.clone(),
    ));

    client_io.write_all(PROTO_MAGIC).await.unwrap();
    for seq in 0..10u64 {
        let _ = write_frame(&mut client_io, &Frame::ping(seq, seq)).await;
    }
    let _ = client_io.flush().await;

    let res = tokio::time::timeout(Duration::from_secs(2), carrier_task)
        .await
        .expect("ping-flooding carrier must be evicted promptly")
        .unwrap();
    let err = res.expect_err("ping flood should return eviction error");
    assert!(
        err.to_string().contains("ping flood"),
        "unexpected error: {err}"
    );

    let (mut client_io2, server_io2) = tokio::io::duplex(64 * 1024);
    let cfg2 = Arc::new(RelayConfig {
        max_pings_per_sec: 0,
        max_frames_per_sec: 40,
        carrier_idle_timeout: Duration::from_secs(5),
        ..RelayConfig::default()
    });
    let carrier_task2 = tokio::spawn(handle_carrier(
        server_io2,
        edge_tls,
        cfg2,
        dns,
        active_interactive,
    ));

    client_io2.write_all(PROTO_MAGIC).await.unwrap();
    let started = Instant::now();
    for seq in 0..60u64 {
        write_frame(&mut client_io2, &Frame::ping(seq, seq))
            .await
            .unwrap();
    }
    for _ in 0..60 {
        let pong = tokio::time::timeout(Duration::from_secs(5), read_frame(&mut client_io2))
            .await
            .expect("a frame flood must be slowed, not dropped")
            .unwrap();
        assert_eq!(pong.frame_type, FrameType::Pong);
    }
    // One second's worth passes at once; the other 20 frames wait for their share of the next.
    assert!(started.elapsed() >= Duration::from_millis(450));
    assert!(!carrier_task2.is_finished());
}

#[tokio::test]
async fn carrier_evicts_stalled_non_reading_client_under_backpressure() {
    let (mut client_io, server_io) = tokio::io::duplex(4 * 1024);
    let cfg = Arc::new(RelayConfig {
        carrier_idle_timeout: Duration::from_millis(200),
        max_pings_per_sec: 0,
        max_frames_per_sec: 0,
        ..RelayConfig::default()
    });
    let dns = Arc::new(DnsCache::new(0, 16));
    let edge_tls = build_edge_tls_config(None).unwrap();
    let active_interactive = Arc::new(AtomicUsize::new(0));

    let carrier_task = tokio::spawn(handle_carrier(
        server_io,
        edge_tls,
        cfg,
        dns,
        active_interactive,
    ));

    let writer = tokio::spawn(async move {
        let _ = client_io.write_all(PROTO_MAGIC).await;
        let big_payload = Bytes::from(vec![0xAB; 4096]);
        for _ in 0..400 {
            if write_frame(
                &mut client_io,
                &Frame::new(FrameType::Ping, 0, big_payload.clone()),
            )
            .await
            .is_err()
            {
                break;
            }
        }
        let _ = client_io.flush().await;
        tokio::time::sleep(Duration::from_secs(5)).await;
    });

    let res = tokio::time::timeout(Duration::from_secs(3), carrier_task)
        .await
        .expect("stalled non-reading client must be evicted under write backpressure")
        .unwrap();
    assert!(
        res.is_err(),
        "carrier should return an eviction error under write backpressure"
    );
    writer.abort();
}

#[tokio::test]
async fn carrier_evicts_stalled_stream_when_origin_stops_reading() {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = origin.local_addr().unwrap();
    let accepted = Arc::new(Mutex::new(Vec::<TcpStream>::new()));
    let accepted_bg = accepted.clone();
    let origin_task = tokio::spawn(async move {
        while let Ok((sock, _)) = origin.accept().await {
            accepted_bg.lock().await.push(sock);
        }
    });

    let (mut client_io, server_io) = tokio::io::duplex(256 * 1024);
    let cfg = Arc::new(RelayConfig {
        egress_policy: EgressPolicy {
            allow_loopback: true,
            allow_private: false,
            allowed_ports: None,
        },
        carrier_idle_timeout: Duration::from_millis(250),
        max_frames_per_sec: 0,
        ..RelayConfig::default()
    });
    let dns = Arc::new(DnsCache::new(0, 16));
    let edge_tls = build_edge_tls_config(None).unwrap();
    let active_interactive = Arc::new(AtomicUsize::new(0));

    let carrier_task = tokio::spawn(handle_carrier(
        server_io,
        edge_tls,
        cfg,
        dns,
        active_interactive,
    ));

    client_io.write_all(PROTO_MAGIC).await.unwrap();
    write_frame(
        &mut client_io,
        &Frame::open(9, &origin_addr.ip().to_string(), origin_addr.port()),
    )
    .await
    .unwrap();
    client_io.flush().await.unwrap();

    let open_ok = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut client_io))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(open_ok.frame_type, FrameType::OpenOk);

    let (mut c_rd, mut c_wr) = tokio::io::split(client_io);
    let flood = tokio::spawn(async move {
        let chunk = Bytes::from(vec![0x5A; MAX_CHUNK_LEN]);
        for _ in 0..1024 {
            if write_frame(&mut c_wr, &Frame::new(FrameType::Data, 9, chunk.clone()))
                .await
                .is_err()
            {
                break;
            }
        }
        let _ = c_wr.flush().await;
        c_wr
    });

    let rst = tokio::time::timeout(Duration::from_secs(4), read_frame(&mut c_rd))
        .await
        .expect("stalled upstream stream must produce Rst without wedging carrier")
        .unwrap();
    assert_eq!(rst.frame_type, FrameType::Rst);
    assert_eq!(rst.stream_id, 9);

    let mut socks: Vec<TcpStream> = accepted.lock().await.drain(..).collect();
    assert_eq!(socks.len(), 1);
    let mut sink = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), socks[0].read_to_end(&mut sink))
        .await
        .expect("nested c2t pump must be aborted and close origin socket")
        .unwrap();

    flood.abort();
    drop(c_rd);
    let _ = tokio::time::timeout(Duration::from_secs(2), carrier_task).await;
    origin_task.abort();
}

/// The client drops a carrier whose pings go unanswered for 1.6 s.
#[tokio::test]
async fn saturating_small_frame_upload_still_gets_timely_pongs() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (server, _) = listener.accept().await.unwrap();
    for sock in [&client, &server] {
        skymux_net::tune_tcp_stream(sock, None);
    }
    let edge_tls = build_edge_tls_config(None).unwrap();
    let dns = Arc::new(DnsCache::new(0, 16));
    let carrier = tokio::spawn(handle_carrier(
        server,
        edge_tls,
        Arc::new(RelayConfig::default()),
        dns,
        Arc::new(AtomicUsize::new(0)),
    ));

    let (mut rd, mut wr) = client.into_split();
    let started = Instant::now();
    let upload = tokio::spawn(async move {
        wr.write_all(PROTO_MAGIC).await.unwrap();
        let data = Frame::new(FrameType::Data, 1, vec![0u8; 1200]);
        let mut next_ping = Duration::ZERO;
        loop {
            if started.elapsed() >= next_ping {
                let now = started.elapsed().as_millis() as u64;
                write_frame(&mut wr, &Frame::ping(0, now)).await.unwrap();
                next_ping += Duration::from_millis(200);
            }
            write_frame(&mut wr, &data).await.unwrap();
        }
    });
    for _ in 0..8 {
        let pong = tokio::time::timeout(Duration::from_secs(3), read_frame(&mut rd))
            .await
            .expect("the carrier must keep answering pings")
            .unwrap();
        let sent = u64::from_be_bytes(pong.payload[8..16].try_into().unwrap());
        let waited = started.elapsed() - Duration::from_millis(sent);
        assert!(
            waited < Duration::from_millis(1_600),
            "pong took {waited:?}"
        );
    }
    assert!(!carrier.is_finished());
    upload.abort();
}

/// A relay carrier with an origin that sends `origin_bytes` on accept and never reads.
async fn carrier_with_unread_origin(origin_bytes: usize) -> (tokio::io::DuplexStream, Frame) {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = origin.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = origin.accept().await {
            tokio::spawn(async move {
                let _ = sock.write_all(&vec![0x5A; origin_bytes]).await;
                std::future::pending::<()>().await;
            });
        }
    });
    let config = Arc::new(RelayConfig {
        egress_policy: EgressPolicy {
            allow_loopback: true,
            allow_private: false,
            allowed_ports: None,
        },
        ..RelayConfig::default()
    });
    let (mut client_io, server_io) = tokio::io::duplex(256 * 1024);
    tokio::spawn(handle_carrier(
        server_io,
        build_edge_tls_config(None).unwrap(),
        config,
        Arc::new(DnsCache::new(0, 16)),
        Arc::new(AtomicUsize::new(0)),
    ));
    client_io.write_all(PROTO_MAGIC).await.unwrap();
    let open = Frame::open(9, &origin_addr.ip().to_string(), origin_addr.port());
    (client_io, open)
}

async fn next_frame(io: &mut tokio::io::DuplexStream) -> Option<Frame> {
    let read = tokio::time::timeout(Duration::from_millis(500), read_frame(io)).await;
    read.ok().map(Result::unwrap)
}

#[tokio::test]
async fn relay_sends_no_more_than_the_client_granted() {
    const WINDOW: usize = DEFAULT_STREAM_WINDOW as usize;
    const TOTAL: usize = 3 * WINDOW;
    let (mut client_io, open) = carrier_with_unread_origin(TOTAL).await;
    write_frame(&mut client_io, &open).await.unwrap();

    let mut received = 0;
    while let Some(frame) = next_frame(&mut client_io).await {
        received += frame.payload.len();
    }
    assert!(
        (WINDOW..WINDOW + MAX_CHUNK_LEN).contains(&received),
        "{received}"
    );

    let grant = Frame::window_update(9, TOTAL as u32);
    write_frame(&mut client_io, &grant).await.unwrap();
    while let Some(frame) = next_frame(&mut client_io).await {
        received += frame.payload.len();
    }
    assert_eq!(received, TOTAL);
}

#[tokio::test]
async fn client_that_ignores_its_credit_loses_only_that_stream() {
    let (mut client_io, open) = carrier_with_unread_origin(0).await;
    write_frame(&mut client_io, &open).await.unwrap();
    let (mut rd, mut wr) = tokio::io::split(client_io);
    // The kernel may accept several MiB for the origin before the relay's window starts to fill.
    let flood = tokio::spawn(async move {
        let chunk = Bytes::from(vec![0x5A; MAX_CHUNK_LEN]);
        for _ in 0..512 {
            let frame = Frame::new(FrameType::Data, 9, chunk.clone());
            write_frame(&mut wr, &frame).await.unwrap();
        }
        write_frame(&mut wr, &Frame::ping(1, 2)).await.unwrap();
    });
    let mut reset = false;
    loop {
        let read = tokio::time::timeout(Duration::from_secs(5), read_frame(&mut rd));
        let frame = read.await.expect("the carrier must stay up").unwrap();
        match frame.frame_type {
            FrameType::Rst => reset |= frame.stream_id == 9,
            FrameType::Pong => break,
            _ => {}
        }
    }
    assert!(reset);
    flood.await.unwrap();
}

#[tokio::test]
async fn client_on_another_version_is_told_the_relays_version() {
    let (mut client_io, server_io) = tokio::io::duplex(64 * 1024);
    let relay = tokio::spawn(handle_carrier(
        server_io,
        build_edge_tls_config(None).unwrap(),
        Arc::new(RelayConfig::default()),
        Arc::new(DnsCache::new(0, 16)),
        Arc::new(AtomicUsize::new(0)),
    ));
    client_io.write_all(b"SKM0").await.unwrap();
    let reply = next_frame(&mut client_io).await.unwrap();
    assert_eq!(reply.frame_type, FrameType::WrongVersion);
    assert_eq!(reply.payload[..], PROTO_MAGIC[..]);
    drop(client_io);
    assert!(relay.await.unwrap().is_err());
}

/// Connect a carrier whose relay may reach this machine.
async fn express_carrier(
    upstream: Arc<crate::origin::EdgeUpstream>,
    express_pages: bool,
) -> tokio::io::DuplexStream {
    let (mut client_io, server_io) = tokio::io::duplex(8 * 1024 * 1024);
    let config = RelayConfig {
        egress_policy: EgressPolicy {
            allow_loopback: true,
            allow_private: false,
            allowed_ports: None,
        },
        express_pages,
        ..RelayConfig::default()
    };
    tokio::spawn(handle_carrier(
        server_io,
        upstream,
        Arc::new(config),
        Arc::new(DnsCache::new(0, 16)),
        Arc::new(AtomicUsize::new(0)),
    ));
    client_io.write_all(PROTO_MAGIC).await.unwrap();
    client_io
}

fn express_request(sid: u32, url: &str, offset: usize) -> Frame {
    let request = skymux_proto::express::ExpressRequest {
        page_id: [7; 16],
        offset,
        url: url.to_string(),
        user_agent: String::new(),
        accept_language: String::new(),
    };
    let payload = serde_json::to_vec(&request).unwrap();
    Frame::new(FrameType::ExpressReq, sid, payload)
}

#[tokio::test]
async fn express_page_respects_credit_and_resumes_on_another_carrier() {
    // Text that barely compresses, so the page outgrows the first window of credit.
    let mut n = 1u64;
    let text: String = std::iter::repeat_with(|| {
        n = n.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        format!("{:08x}", n >> 32)
    })
    .take(350_000)
    .collect();
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", origin.local_addr().unwrap());
    let body = format!("<body>{text}</body>");
    let loads = Arc::new(AtomicUsize::new(0));
    let served = loads.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = origin.accept().await {
            served.fetch_add(1, Ordering::Relaxed);
            let _ = sock.read(&mut [0; 1024]).await;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            let _ = sock.write_all((head + &body).as_bytes()).await;
        }
    });

    let upstream = build_edge_tls_config(None).unwrap();
    let mut first = express_carrier(upstream.clone(), true).await;
    write_frame(&mut first, &express_request(1, &url, 0))
        .await
        .unwrap();
    let mut document = Vec::new();
    let window = skymux_proto::DEFAULT_STREAM_WINDOW as usize;
    while document.len() < window {
        let frame = tokio::time::timeout(Duration::from_secs(15), read_frame(&mut first));
        document.extend_from_slice(&frame.await.unwrap().unwrap().payload);
    }
    assert!(
        next_frame(&mut first).await.is_none(),
        "sent past its credit"
    );
    drop(first);

    let mut second = express_carrier(upstream.clone(), true).await;
    write_frame(&mut second, &express_request(1, &url, document.len()))
        .await
        .unwrap();
    loop {
        let frame = next_frame(&mut second).await.unwrap();
        if frame.frame_type == FrameType::Fin {
            break;
        }
        assert_eq!(frame.frame_type, FrameType::Data);
        document.extend_from_slice(&frame.payload);
    }
    let html = zstd::decode_all(&document[..]).unwrap();
    assert!(String::from_utf8(html).unwrap().contains(&text));
    assert_eq!(loads.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn express_is_refused_unless_the_relay_allows_it() {
    use skymux_proto::express::ExpressReply;
    let mut carrier = express_carrier(build_edge_tls_config(None).unwrap(), false).await;
    let request = express_request(3, "http://127.0.0.1:1/", 0);
    write_frame(&mut carrier, &request).await.unwrap();
    let frame = next_frame(&mut carrier).await.unwrap();
    assert_eq!(
        (frame.frame_type, frame.stream_id),
        (FrameType::EdgeResp, 3)
    );
    let reply: ExpressReply = serde_json::from_slice(&frame.payload).unwrap();
    assert_eq!(reply, ExpressReply::TurnedOff);
}
