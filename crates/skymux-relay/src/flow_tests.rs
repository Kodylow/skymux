//! Neither end sends more on a stream than the other allowed.

use crate::carrier::handle_carrier;
use crate::carrier_tests::read_frame;
use crate::config::RelayConfig;
use crate::dns::{build_edge_tls_config, DnsCache};
use bytes::Bytes;
use skymux_net::EgressPolicy;
use skymux_proto::session::is_counted;
use skymux_proto::{
    write_frame, Frame, FrameType, Purpose, DEFAULT_STREAM_WINDOW, MAX_CHUNK_LEN, PROTO_MAGIC,
};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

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
        None,
        build_edge_tls_config(None).unwrap(),
        config,
        Arc::new(DnsCache::new(0, 16)),
        Arc::default(),
        None,
    ));
    client_io.write_all(PROTO_MAGIC).await.unwrap();
    let open = Frame::open(
        9,
        &origin_addr.ip().to_string(),
        origin_addr.port(),
        Purpose::Ordinary,
    );
    (client_io, open)
}

async fn next_frame(io: &mut tokio::io::DuplexStream) -> Option<Frame> {
    let read = tokio::time::timeout(Duration::from_millis(500), read_frame(io)).await;
    read.ok().map(Result::unwrap)
}

/// Acknowledges everything until nothing more comes, and returns how many bytes of data that was.
/// `counted` is the number of frames acknowledged so far.
async fn receive_all(io: &mut tokio::io::DuplexStream, counted: &mut u64) -> usize {
    let mut received = 0;
    while let Some(frame) = next_frame(io).await {
        *counted += u64::from(is_counted(frame.frame_type));
        received += frame.payload.len();
        write_frame(io, &Frame::ack(0, *counted)).await.unwrap();
    }
    received
}

#[tokio::test]
async fn relay_sends_no_more_than_the_client_granted() {
    const WINDOW: usize = DEFAULT_STREAM_WINDOW as usize;
    const TOTAL: usize = 3 * WINDOW;
    let (mut client_io, open) = carrier_with_unread_origin(TOTAL).await;
    write_frame(&mut client_io, &open).await.unwrap();

    let mut counted = 0;
    let mut received = receive_all(&mut client_io, &mut counted).await;
    assert!(
        (WINDOW..WINDOW + MAX_CHUNK_LEN).contains(&received),
        "{received}"
    );

    let grant = Frame::window_update(9, TOTAL as u64);
    write_frame(&mut client_io, &grant).await.unwrap();
    received += receive_all(&mut client_io, &mut counted).await;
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
        for i in 0..512 {
            let frame = Frame::data(9, i * MAX_CHUNK_LEN as u64, chunk.clone());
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
