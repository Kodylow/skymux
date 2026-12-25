use crate::carrier::handle_carrier;
use crate::config::RelayConfig;
use crate::dns::{web_upstream, DnsCache};
use bytes::Bytes;
use skymux_net::EgressPolicy;
use skymux_proto::{write_frame, Frame, FrameType, Purpose, MAX_CHUNK_LEN, PROTO_MAGIC};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::Mutex;

/// Reads the next frame that is not an acknowledgement.
pub(crate) async fn read_frame(
    rd: &mut (impl tokio::io::AsyncRead + Unpin),
) -> anyhow::Result<Frame> {
    loop {
        let frame = skymux_proto::read_frame(rd).await?;
        if frame.frame_type != FrameType::Ack {
            return Ok(frame);
        }
    }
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
    let upstream = web_upstream().unwrap();

    let carrier_task = tokio::spawn(handle_carrier(
        server_io,
        None,
        upstream,
        cfg,
        dns,
        Arc::default(),
        None,
    ));

    client_io.write_all(PROTO_MAGIC).await.unwrap();
    write_frame(
        &mut client_io,
        &Frame::open(
            7,
            &origin_addr.ip().to_string(),
            origin_addr.port(),
            Purpose::Ordinary,
        ),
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
    let upstream = web_upstream().unwrap();

    let carrier_task = tokio::spawn(handle_carrier(
        server_io,
        None,
        upstream.clone(),
        cfg,
        dns.clone(),
        Arc::default(),
        None,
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
        None,
        upstream,
        cfg2,
        dns,
        Arc::default(),
        None,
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
    let upstream = web_upstream().unwrap();

    let carrier_task = tokio::spawn(handle_carrier(
        server_io,
        None,
        upstream,
        cfg,
        dns,
        Arc::default(),
        None,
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
    let upstream = web_upstream().unwrap();

    let carrier_task = tokio::spawn(handle_carrier(
        server_io,
        None,
        upstream,
        cfg,
        dns,
        Arc::default(),
        None,
    ));

    client_io.write_all(PROTO_MAGIC).await.unwrap();
    write_frame(
        &mut client_io,
        &Frame::open(
            9,
            &origin_addr.ip().to_string(),
            origin_addr.port(),
            Purpose::Ordinary,
        ),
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
        for i in 0..1024 {
            if write_frame(
                &mut c_wr,
                &Frame::data(9, i * MAX_CHUNK_LEN as u64, chunk.clone()),
            )
            .await
            .is_err()
            {
                break;
            }
        }
        let _ = c_wr.flush().await;
        c_wr
    });

    let rst = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let frame = read_frame(&mut c_rd).await.unwrap();
            // Acknowledges what arrived before the origin stopped reading.
            if frame.frame_type != FrameType::WindowUpdate {
                break frame;
            }
        }
    })
    .await
    .expect("stalled upstream stream must produce Rst without wedging carrier");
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
    // The kernel would let ever more of the upload wait ahead of a ping, for as long as the test
    // lasts. With a fixed size, only the relay itself can make a ping wait long.
    const SOCKET_BUFFER: u32 = 128 * 1024;
    let listener = TcpSocket::new_v4().unwrap();
    listener.set_recv_buffer_size(SOCKET_BUFFER).unwrap();
    listener.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let listener = listener.listen(1).unwrap();
    let client = TcpSocket::new_v4().unwrap();
    client.set_send_buffer_size(SOCKET_BUFFER).unwrap();
    let client = client.connect(listener.local_addr().unwrap());
    let client = client.await.unwrap();
    let (server, _) = listener.accept().await.unwrap();
    for sock in [&client, &server] {
        skymux_net::tune_tcp_stream(sock);
    }
    let upstream = web_upstream().unwrap();
    let dns = Arc::new(DnsCache::new(0, 16));
    let carrier = tokio::spawn(handle_carrier(
        server,
        None,
        upstream,
        Arc::new(RelayConfig::default()),
        dns,
        Arc::default(),
        None,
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
        let pong = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let frame = read_frame(&mut rd).await.unwrap();
                if frame.frame_type == FrameType::Pong {
                    return frame;
                }
            }
        })
        .await
        .expect("the carrier must keep answering pings");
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

#[tokio::test]
async fn client_on_another_version_is_told_the_relays_version() {
    let (mut client_io, server_io) = tokio::io::duplex(64 * 1024);
    let relay = tokio::spawn(handle_carrier(
        server_io,
        None,
        web_upstream().unwrap(),
        Arc::new(RelayConfig::default()),
        Arc::new(DnsCache::new(0, 16)),
        Arc::default(),
        None,
    ));
    client_io.write_all(b"SKM0").await.unwrap();
    let reply = read_frame(&mut client_io).await.unwrap();
    assert_eq!(reply.frame_type, FrameType::WrongVersion);
    assert_eq!(reply.payload[..], PROTO_MAGIC[..]);
    drop(client_io);
    assert!(relay.await.unwrap().is_err());
}

#[tokio::test]
async fn data_for_an_unknown_stream_is_refused_once() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let relay = tokio::spawn(handle_carrier(
        server_io,
        None,
        web_upstream().unwrap(),
        Arc::new(RelayConfig::default()),
        Arc::new(DnsCache::new(0, 16)),
        Arc::default(),
        None,
    ));
    let (mut rd, mut wr) = tokio::io::split(client_io);
    wr.write_all(PROTO_MAGIC).await.unwrap();
    for i in 0..100 {
        write_frame(&mut wr, &Frame::data(7, i, Bytes::from_static(b"x")))
            .await
            .unwrap();
    }
    write_frame(&mut wr, &Frame::ping(0, 0)).await.unwrap();
    let mut refusals = 0;
    let mut answered = false;
    while let Ok(frame) =
        tokio::time::timeout(Duration::from_millis(300), read_frame(&mut rd)).await
    {
        match frame.unwrap().frame_type {
            FrameType::Rst => refusals += 1,
            FrameType::Pong => answered = true,
            _ => {}
        }
    }
    assert!(answered);
    assert_eq!(refusals, 1);
    relay.abort();
}
