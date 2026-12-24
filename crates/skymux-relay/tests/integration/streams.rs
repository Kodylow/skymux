//! What a carrier promises the client: isolated, ordered streams that open and close cleanly.

use crate::common::MtlsRelay;
use bytes::Bytes;
use skymux_net::EgressPolicy;
use skymux_proto::flow::{Received, RecvHalf};
use skymux_proto::session::is_counted;
use skymux_proto::{
    read_frame, write_frame, Frame, FrameType, Join, Network, Purpose, MAX_CHUNK_LEN,
};
use skymux_relay::RelayConfig;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::Mutex;
use tokio_rustls::client::TlsStream;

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
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(10), read_frame(rd))
            .await
            .expect("relay should send another frame")
            .expect("carrier should stay open");
        if frame.frame_type != FrameType::Ack {
            return frame;
        }
    }
}

/// Acknowledges what arrives on a carrier, as a device does. Without that, the relay stops sending
/// once enough is on the way.
struct Acks {
    lane: u32,
    received: u64,
}

impl Acks {
    fn on(lane: u32) -> Self {
        Self { lane, received: 0 }
    }

    async fn answer(&mut self, frame: &Frame, wr: &mut (impl AsyncWrite + Unpin)) {
        if is_counted(frame.frame_type) {
            self.received += 1;
            send(wr, Frame::ack(self.lane, self.received)).await;
        }
    }
}

fn open_frame(sid: u32, target: SocketAddr) -> Frame {
    Frame::open(
        sid,
        &target.ip().to_string(),
        target.port(),
        Purpose::Ordinary,
    )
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
    let (mut rd, wr) = tokio::io::split(relay.carrier().await);
    let wr = Arc::new(Mutex::new(wr));
    let mut acks = Acks::on(0);

    let requests = wr.clone();
    let writer = tokio::spawn(async move {
        let payloads: Vec<Vec<u8>> = (1..=STREAMS).map(payload_for).collect();
        for sid in 1..=STREAMS {
            write_frame(&mut *requests.lock().await, &open_frame(sid, origin))
                .await
                .unwrap();
        }
        // Interleave the streams chunk by chunk.
        let chunks = payloads[0].len().div_ceil(MAX_CHUNK_LEN);
        for chunk in 0..chunks {
            for (sid, payload) in (1..).zip(&payloads) {
                let data = payload.chunks(MAX_CHUNK_LEN).nth(chunk).unwrap();
                let offset = (chunk * MAX_CHUNK_LEN) as u64;
                let frame = Frame::data(sid, offset, Bytes::copy_from_slice(data));
                write_frame(&mut *requests.lock().await, &frame)
                    .await
                    .unwrap();
            }
        }
        for sid in 1..=STREAMS {
            write_frame(
                &mut *requests.lock().await,
                &Frame::fin(sid, payloads[0].len() as u64),
            )
            .await
            .unwrap();
        }
        requests.lock().await.flush().await.unwrap();
    });

    let mut received: HashMap<u32, Vec<u8>> = HashMap::new();
    let mut finished = 0;
    while finished < STREAMS {
        let frame = next_frame(&mut rd).await;
        acks.answer(&frame, &mut *wr.lock().await).await;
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
            FrameType::WindowUpdate => {}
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
        Frame::open(1, "10.0.0.1", 80, Purpose::Ordinary),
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
    write_frame(&mut carrier, &Frame::rst(4)).await.unwrap();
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

    write_frame(&mut carrier, &Frame::rst(1)).await.unwrap();
    carrier.flush().await.unwrap();
    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), accepted.read_to_end(&mut rest))
        .await
        .expect("relay must close the origin connection on reset")
        .unwrap();
    assert!(rest.is_empty());
}

const SESSION: [u8; 16] = [7; 16];

async fn send(carrier: &mut (impl AsyncWrite + Unpin), frame: Frame) {
    write_frame(carrier, &frame).await.unwrap();
    carrier.flush().await.unwrap();
}

async fn joined(relay: &MtlsRelay, session: [u8; 16], lane: u32) -> TlsStream<TcpStream> {
    let mut carrier = relay.carrier().await;
    let join = Join {
        session,
        lane,
        known: lane > 1,
        network: Network::Main,
    };
    send(&mut carrier, Frame::join(join)).await;
    carrier
}

/// Feed stream data to `recv` until `len` bytes or the end arrived.
async fn read_data(
    carrier: &mut (impl AsyncRead + AsyncWrite + Unpin),
    acks: &mut Acks,
    recv: &RecvHalf,
    len: usize,
) -> usize {
    let mut got = 0;
    while got < len {
        let frame = next_frame(carrier).await;
        acks.answer(&frame, carrier).await;
        match frame.frame_type {
            FrameType::Data => {
                got += frame.payload.len();
                recv.data(frame.offset, frame.payload).unwrap();
            }
            FrameType::Fin => {
                recv.fin(frame.offset).unwrap();
                break;
            }
            FrameType::OpenOk | FrameType::WindowUpdate | FrameType::LaneClosed => {}
            other => panic!("unexpected {other:?}"),
        }
    }
    got
}

/// Everything in `recv`, which must have ended.
async fn whole(recv: &RecvHalf) -> Vec<u8> {
    let mut all = Vec::new();
    loop {
        let next = tokio::time::timeout(Duration::from_secs(5), recv.next()).await;
        match next.expect("bytes are missing") {
            Some(Received::Data(bytes)) => all.extend_from_slice(&bytes),
            other => {
                assert_eq!(other, Some(Received::Fin));
                return all;
            }
        }
    }
}

/// An upload and its reply each lose a carrier halfway, without the destination noticing.
#[tokio::test]
async fn stream_continues_on_another_carrier_after_losing_its_own() {
    let origin = start_echo_after_eof_origin().await;
    let relay = MtlsRelay::start(loopback_config()).await;
    let body = payload_for(1);

    let mut first = joined(&relay, SESSION, 1).await;
    send(&mut first, open_frame(1, origin)).await;
    send(&mut first, Frame::data(1, 0, body[..50_000].to_vec())).await;
    assert_eq!(next_frame(&mut first).await.frame_type, FrameType::OpenOk);
    drop(first);

    // The device does not know how much arrived, so it repeats everything.
    let mut second = joined(&relay, SESSION, 2).await;
    send(&mut second, open_frame(1, origin)).await;
    for (i, chunk) in body.chunks(50_000).enumerate() {
        let frame = Frame::data(1, i as u64 * 50_000, chunk.to_vec());
        send(&mut second, frame).await;
    }
    send(&mut second, Frame::fin(1, body.len() as u64)).await;
    let reply = RecvHalf::new(1 << 24);
    let got = read_data(&mut second, &mut Acks::on(2), &reply, 60_000).await;
    assert!(got < body.len());

    // What was on its way over the second carrier comes again on the third.
    let mut third = joined(&relay, SESSION, 3).await;
    drop(second);
    let mut acks = Acks::on(3);
    let mut rest = 0;
    while rest + got < body.len() {
        rest += read_data(&mut third, &mut acks, &reply, usize::MAX).await;
    }
    assert!(whole(&reply).await == body, "bytes were lost or changed");
}

/// Connecting again could repeat a request that the destination already acted on.
#[tokio::test]
async fn stream_is_never_opened_twice() {
    let origin = start_echo_after_eof_origin().await;
    let relay = MtlsRelay::start(loopback_config()).await;
    let mut carrier = joined(&relay, SESSION, 1).await;
    send(&mut carrier, open_frame(1, origin)).await;
    assert_eq!(next_frame(&mut carrier).await.frame_type, FrameType::OpenOk);
    for ended in [false, true] {
        if ended {
            send(&mut carrier, Frame::rst(1)).await;
        }
        send(&mut carrier, open_frame(1, origin)).await;
        send(&mut carrier, Frame::ping(1, 1)).await;
        assert_eq!(next_frame(&mut carrier).await.frame_type, FrameType::Pong);
    }

    // A relay that restarted cannot know, so the device must start over.
    let mut carrier = joined(&relay, [8; 16], 2).await;
    let reply = next_frame(&mut carrier).await;
    assert_eq!(reply.frame_type, FrameType::SessionLost);
}

#[tokio::test]
async fn streams_end_when_the_device_does_not_come_back() {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = MtlsRelay::start(RelayConfig {
        stream_grace: Duration::from_millis(300),
        ..loopback_config()
    })
    .await;
    let mut carrier = joined(&relay, SESSION, 1).await;
    let target = origin.local_addr().unwrap();
    send(&mut carrier, open_frame(1, target)).await;
    let (mut accepted, _) = origin.accept().await.unwrap();
    drop(carrier);
    let mut buf = [0; 1];
    let early = tokio::time::timeout(Duration::from_millis(100), accepted.read(&mut buf)).await;
    assert!(early.is_err(), "closed before the grace period");
    tokio::time::timeout(Duration::from_secs(2), accepted.read(&mut buf))
        .await
        .expect("the relay must close it after the grace period")
        .unwrap();
}

/// An earlier absence must not shorten the time a device gets now.
#[tokio::test]
async fn every_absence_gets_the_whole_grace_period() {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = MtlsRelay::start(RelayConfig {
        stream_grace: Duration::from_millis(1000),
        ..loopback_config()
    })
    .await;
    let mut carrier = joined(&relay, SESSION, 1).await;
    let target = origin.local_addr().unwrap();
    send(&mut carrier, open_frame(1, target)).await;
    let (mut accepted, _) = origin.accept().await.unwrap();
    drop(carrier);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mut carrier = joined(&relay, SESSION, 2).await;
    send(&mut carrier, Frame::ping(1, 1)).await;
    next_frame(&mut carrier).await;
    drop(carrier);
    let mut buf = [0; 1];
    let early = tokio::time::timeout(Duration::from_millis(750), accepted.read(&mut buf)).await;
    assert!(early.is_err(), "closed because of the first absence");
}

/// Servers give up on a download that takes nothing for a while.
#[tokio::test]
async fn a_download_keeps_moving_while_the_device_is_away() {
    const LEN: usize = 24 * 1024 * 1024;
    // Room for a write shows once a third of this is gone, so a small one keeps the test short.
    let socket = TcpSocket::new_v4().unwrap();
    socket.set_send_buffer_size(64 * 1024).unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let origin = socket.listen(1).unwrap();
    let relay = MtlsRelay::start(RelayConfig {
        away_after: Duration::from_millis(200),
        ..loopback_config()
    })
    .await;
    let mut carrier = joined(&relay, SESSION, 1).await;
    send(&mut carrier, open_frame(1, origin.local_addr().unwrap())).await;
    let (mut accepted, _) = origin.accept().await.unwrap();
    let body: Vec<u8> = (0..LEN).map(|i| (i / 7 % 251) as u8).collect();
    let mut sent = 0;
    // Fill everything between the origin and the device.
    while let Ok(n) =
        tokio::time::timeout(Duration::from_millis(500), accepted.write(&body[sent..])).await
    {
        sent += n.unwrap();
    }
    drop(carrier);
    let more = tokio::time::timeout(Duration::from_secs(60), accepted.write(&body[sent..])).await;
    sent += more.expect("the origin is stuck").unwrap();

    let mut carrier = joined(&relay, SESSION, 2).await;
    let rest = body[sent..].to_vec();
    tokio::spawn(async move { accepted.write_all(&rest).await });
    let reply = RecvHalf::new(LEN as u64);
    send(&mut carrier, Frame::window_update(1, 2 * LEN as u64)).await;
    let mut arrived = 0;
    loop {
        let frame = next_frame(&mut carrier).await;
        arrived += u64::from(is_counted(frame.frame_type));
        match frame.frame_type {
            FrameType::Data => reply.data(frame.offset, frame.payload).unwrap(),
            FrameType::Fin => break reply.fin(frame.offset).unwrap(),
            _ => {}
        }
        send(&mut carrier, Frame::ack(2, arrived)).await;
    }
    assert!(whole(&reply).await == body, "bytes were lost or changed");
}

/// Streams belong to whoever knows the session's secret id.
#[tokio::test]
async fn another_session_cannot_take_over_a_stream() {
    let origin = start_echo_after_eof_origin().await;
    let relay = MtlsRelay::start(loopback_config()).await;
    let mut owner = joined(&relay, SESSION, 1).await;
    send(&mut owner, open_frame(1, origin)).await;
    send(&mut owner, Frame::data(1, 0, b"secret".to_vec())).await;
    assert_eq!(next_frame(&mut owner).await.frame_type, FrameType::OpenOk);

    let mut other = joined(&relay, [9; 16], 1).await;
    send(&mut other, open_frame(1, origin)).await;
    send(&mut other, Frame::fin(1, 0)).await;
    let stolen = RecvHalf::new(1 << 20);
    read_data(&mut other, &mut Acks::on(1), &stolen, usize::MAX).await;
    assert!(whole(&stolen).await.is_empty());

    send(&mut owner, Frame::fin(1, 6)).await;
    let reply = RecvHalf::new(1 << 20);
    read_data(&mut owner, &mut Acks::on(1), &reply, usize::MAX).await;
    assert_eq!(whole(&reply).await, b"secret");
}
