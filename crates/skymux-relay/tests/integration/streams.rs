//! What a carrier promises the client: isolated, ordered streams that open and close cleanly.

use crate::common::MtlsRelay;
use bytes::Bytes;
use skymux_net::EgressPolicy;
use skymux_proto::{read_frame, write_frame, Frame, FrameType, MAX_CHUNK_LEN};
use skymux_relay::RelayConfig;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn loopback_config() -> RelayConfig {
    RelayConfig {
        egress_policy: EgressPolicy {
            allow_loopback: true,
            allow_private: false,
            allowed_ports: None,
        },
        ..RelayConfig::default()
    }
}

/// An origin that reads each request to its end and only then sends it back.
async fn start_echo_after_eof_origin() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut body = Vec::new();
                if sock.read_to_end(&mut body).await.is_ok() {
                    let _ = sock.write_all(&body).await;
                }
            });
        }
    });
    addr
}

async fn next_frame(rd: &mut (impl AsyncRead + Unpin)) -> Frame {
    tokio::time::timeout(Duration::from_secs(10), read_frame(rd))
        .await
        .expect("relay should send another frame")
        .expect("carrier should stay open")
}

fn open_frame(sid: u32, target: SocketAddr) -> Frame {
    Frame::open(sid, &target.ip().to_string(), target.port())
}

fn payload_for(sid: u32) -> Vec<u8> {
    (0..200_000u32)
        .map(|i| (i.wrapping_mul(31).wrapping_add(sid * 7) % 251) as u8)
        .collect()
}

/// Covers data pipelined before OPEN_OK, half-close, ordering across the relay's high-to-low
/// priority switch, and isolation between streams.
#[tokio::test]
async fn concurrent_streams_keep_their_own_bytes_in_order_through_half_close() {
    const STREAMS: u32 = 16;
    let origin = start_echo_after_eof_origin().await;
    let relay = MtlsRelay::start(loopback_config()).await;
    let (mut rd, mut wr) = tokio::io::split(relay.carrier().await);

    let writer = tokio::spawn(async move {
        let payloads: Vec<Vec<u8>> = (1..=STREAMS).map(payload_for).collect();
        for sid in 1..=STREAMS {
            write_frame(&mut wr, &open_frame(sid, origin))
                .await
                .unwrap();
        }
        // Interleave the streams chunk by chunk.
        let chunks = payloads[0].len().div_ceil(MAX_CHUNK_LEN);
        for chunk in 0..chunks {
            for (sid, payload) in (1..).zip(&payloads) {
                let data = payload.chunks(MAX_CHUNK_LEN).nth(chunk).unwrap();
                let frame = Frame::new(FrameType::Data, sid, Bytes::copy_from_slice(data));
                write_frame(&mut wr, &frame).await.unwrap();
            }
        }
        for sid in 1..=STREAMS {
            write_frame(&mut wr, &Frame::new(FrameType::Fin, sid, Bytes::new()))
                .await
                .unwrap();
        }
        wr.flush().await.unwrap();
        wr
    });

    let mut received: HashMap<u32, Vec<u8>> = HashMap::new();
    let mut finished = 0;
    while finished < STREAMS {
        let frame = next_frame(&mut rd).await;
        match frame.frame_type {
            FrameType::OpenOk => {
                let earlier = received.insert(frame.stream_id, Vec::new());
                assert!(earlier.is_none(), "stream {} opened twice", frame.stream_id);
            }
            FrameType::Data => received
                .get_mut(&frame.stream_id)
                .expect("OPEN_OK must come before data")
                .extend_from_slice(&frame.payload),
            FrameType::Fin => {
                assert!(
                    received[&frame.stream_id] == payload_for(frame.stream_id),
                    "stream {} came back changed or truncated",
                    frame.stream_id
                );
                finished += 1;
            }
            other => panic!("unexpected {other:?} on stream {}", frame.stream_id),
        }
    }
    writer.await.unwrap();
}

#[tokio::test]
async fn refused_streams_are_reset_without_disturbing_the_carrier() {
    let origin = start_echo_after_eof_origin().await;
    let relay = MtlsRelay::start(RelayConfig {
        max_streams_per_carrier: 1,
        ..loopback_config()
    })
    .await;
    let mut carrier = relay.carrier().await;

    // Refused by the egress policy, by the target, and for being malformed.
    let closed_port = {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap()
    };
    for refused in [
        Frame::open(1, "10.0.0.1", 80),
        open_frame(2, closed_port),
        Frame::new(FrameType::Open, 3, Bytes::from_static(b"no-port")),
    ] {
        write_frame(&mut carrier, &refused).await.unwrap();
        carrier.flush().await.unwrap();
        let reply = next_frame(&mut carrier).await;
        assert_eq!(
            (reply.frame_type, reply.stream_id),
            (FrameType::Rst, refused.stream_id)
        );
    }

    // A stream over the cap is refused while the one holding the slot keeps working.
    write_frame(&mut carrier, &open_frame(4, origin))
        .await
        .unwrap();
    carrier.flush().await.unwrap();
    assert_eq!(next_frame(&mut carrier).await.frame_type, FrameType::OpenOk);
    write_frame(&mut carrier, &open_frame(5, origin))
        .await
        .unwrap();
    carrier.flush().await.unwrap();
    let over_cap = next_frame(&mut carrier).await;
    assert_eq!(
        (over_cap.frame_type, over_cap.stream_id),
        (FrameType::Rst, 5)
    );

    // Resetting that stream frees its slot at once.
    write_frame(&mut carrier, &Frame::new(FrameType::Rst, 4, Bytes::new()))
        .await
        .unwrap();
    write_frame(&mut carrier, &open_frame(6, origin))
        .await
        .unwrap();
    carrier.flush().await.unwrap();
    let reopened = next_frame(&mut carrier).await;
    assert_eq!(
        (reopened.frame_type, reopened.stream_id),
        (FrameType::OpenOk, 6)
    );
}

#[tokio::test]
async fn resetting_a_stream_closes_its_origin_connection() {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = MtlsRelay::start(loopback_config()).await;
    let mut carrier = relay.carrier().await;

    write_frame(&mut carrier, &open_frame(1, origin.local_addr().unwrap()))
        .await
        .unwrap();
    carrier.flush().await.unwrap();
    let (mut accepted, _) = origin.accept().await.unwrap();
    assert_eq!(next_frame(&mut carrier).await.frame_type, FrameType::OpenOk);

    write_frame(&mut carrier, &Frame::new(FrameType::Rst, 1, Bytes::new()))
        .await
        .unwrap();
    carrier.flush().await.unwrap();
    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), accepted.read_to_end(&mut rest))
        .await
        .expect("relay must close the origin connection on reset")
        .unwrap();
    assert!(rest.is_empty());
}
