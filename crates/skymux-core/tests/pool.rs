//! Carrier pool behaviour, driven by a scripted relay that controls every frame on the wire.

use bytes::Bytes;
use skymux_core::{CarrierPool, CarrierSnapshot, MuxStream, PoolConfig, StreamEvent};
use skymux_net::{build_client_tls_config, build_server_tls_config, generate_mtls_pki};
use skymux_proto::flow::{Received, RecvHalf};
use skymux_proto::session::is_counted;
use skymux_proto::{
    read_frame, write_frame, Frame, FrameType, Join, Open, MAX_CHUNK_LEN, PROTO_MAGIC,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::Instant;
use tokio_rustls::server::TlsStream;
use tokio_rustls::TlsAcceptor;

const WAIT: Duration = Duration::from_secs(10);

/// The relay end of one carrier. It does nothing until the test tells it to.
struct RelayCarrier {
    tls: TlsStream<TcpStream>,
    join: Join,
    /// Bytes sent so far, by stream.
    sent: HashMap<u32, u64>,
    /// Frames received that the pool wants acknowledged.
    counted: u64,
}

impl RelayCarrier {
    /// Read the next frame about a stream, acknowledging it and answering pings before it.
    async fn recv(&mut self) -> Frame {
        loop {
            let frame = self.recv_silently().await;
            let reply = match frame.frame_type {
                FrameType::Ping => Frame::pong(frame.payload.clone()),
                _ if is_counted(frame.frame_type) => Frame::ack(self.join.lane, self.counted),
                _ => continue,
            };
            self.send_frame(reply).await;
            if !matches!(
                frame.frame_type,
                FrameType::Ping | FrameType::LaneClosed | FrameType::LaneStalled
            ) {
                return frame;
            }
        }
    }

    /// Read the next frame of any kind and tell the pool nothing.
    async fn recv_silently(&mut self) -> Frame {
        let frame = tokio::time::timeout(WAIT, read_frame(&mut self.tls))
            .await
            .expect("pool should send another frame")
            .expect("carrier should stay open");
        self.counted += u64::from(is_counted(frame.frame_type));
        frame
    }

    async fn send_frame(&mut self, frame: Frame) {
        write_frame(&mut self.tls, &frame).await.unwrap();
        self.tls.flush().await.unwrap();
    }

    async fn send(&mut self, frame_type: FrameType, sid: u32, payload: &'static [u8]) {
        let offset = self.sent.entry(sid).or_default();
        let mut frame = Frame::new(frame_type, sid, Bytes::from_static(payload));
        if matches!(frame_type, FrameType::Data | FrameType::Fin) {
            frame.offset = *offset;
            *offset += payload.len() as u64;
        }
        write_frame(&mut self.tls, &frame).await.unwrap();
        self.tls.flush().await.unwrap();
    }

    /// Read a request to open or take over a stream, returning its id.
    async fn expect_open(&mut self) -> (u32, Open) {
        let frame = self.recv().await;
        assert_eq!(frame.frame_type, FrameType::Open);
        (frame.stream_id, frame.parse_open().unwrap())
    }

    /// Read a frame the test expects next, returning its stream id and payload.
    async fn expect(&mut self, frame_type: FrameType) -> (u32, Bytes) {
        let frame = self.recv().await;
        assert_eq!(frame.frame_type, frame_type);
        (frame.stream_id, frame.payload)
    }
}

struct ScriptedRelay {
    listener: TcpListener,
    acceptor: TlsAcceptor,
    /// How long it takes to answer a handshake.
    answers_in: Duration,
}

impl ScriptedRelay {
    /// Start a relay and a pool that dials it, returning once every carrier is connected.
    async fn with_pool(
        configure: impl FnOnce(&mut PoolConfig),
    ) -> (Self, Arc<CarrierPool>, Vec<RelayCarrier>) {
        Self::answering_in(Duration::ZERO, configure).await
    }

    async fn answering_in(
        answers_in: Duration,
        configure: impl FnOnce(&mut PoolConfig),
    ) -> (Self, Arc<CarrierPool>, Vec<RelayCarrier>) {
        static NEXT_DIR: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "skymux-pool-test-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        generate_mtls_pki(&dir, &["localhost".to_string()]).unwrap();
        let ca = dir.join("ca.crt");
        let server_tls =
            build_server_tls_config(&ca, &dir.join("relay.crt"), &dir.join("relay.key")).unwrap();
        let client_tls =
            build_client_tls_config(&ca, &dir.join("client.crt"), &dir.join("client.key")).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();

        let relay = Self {
            listener: TcpListener::bind("127.0.0.1:0").await.unwrap(),
            acceptor: TlsAcceptor::from(server_tls),
            answers_in,
        };
        let mut config = PoolConfig::default();
        config.relay_addr = relay.listener.local_addr().unwrap().to_string();
        config.num_carriers = 1;
        config.optimistic_open = true;
        config.priority_scheduling = true;
        configure(&mut config);
        let num_carriers = config.num_carriers;
        let pool = CarrierPool::start(config, client_tls).unwrap();

        let mut carriers = Vec::new();
        for _ in 0..num_carriers {
            carriers.push(relay.accept().await);
        }
        wait_until(&pool, |c| c.len() == num_carriers).await;
        (relay, pool, carriers)
    }

    /// Accept the pool's next carrier, skipping dials it gave up on before the relay got to them.
    async fn accept(&self) -> RelayCarrier {
        let accept = async {
            loop {
                let (tcp, _) = self.listener.accept().await.unwrap();
                if let Ok(carrier) = self.handshake(tcp).await {
                    return carrier;
                }
            }
        };
        tokio::time::timeout(WAIT, accept)
            .await
            .expect("pool should connect a carrier")
    }

    async fn handshake(&self, tcp: TcpStream) -> std::io::Result<RelayCarrier> {
        tokio::time::sleep(self.answers_in).await;
        let mut tls = self.acceptor.accept(tcp).await?;
        let mut magic = [0u8; 4];
        tls.read_exact(&mut magic).await?;
        assert_eq!(&magic, PROTO_MAGIC);
        let join = read_frame(&mut tls).await.map_err(std::io::Error::other)?;
        assert_eq!(join.frame_type, FrameType::Join);
        Ok(RelayCarrier {
            join: join.parse_join().unwrap(),
            tls,
            sent: HashMap::new(),
            counted: 0,
        })
    }
}

/// Wait for the pool's carriers to reach a state that no frame on the wire reveals.
async fn wait_until(pool: &CarrierPool, done: impl Fn(&[CarrierSnapshot]) -> bool) {
    let reached = async {
        while !done(&pool.metrics().await.carriers) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    if tokio::time::timeout(WAIT, reached).await.is_err() {
        panic!("pool never got there: {:?}", pool.metrics().await.carriers);
    }
}

async fn recv(stream: &mut MuxStream) -> Option<StreamEvent> {
    tokio::time::timeout(WAIT, stream.recv())
        .await
        .expect("stream should produce an event")
}

#[tokio::test]
async fn optimistic_open_sends_data_without_waiting_and_keeps_it_in_order() {
    let (_relay, pool, mut carriers) = ScriptedRelay::with_pool(|_| {}).await;
    let carrier = &mut carriers[0];
    // Crosses the switch from the high to the low priority queue, in uneven writes.
    let sent: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();

    // The relay never answers, so this only completes if OPEN does not cost a round trip.
    let mut stream = pool.open_stream("example.com", 443).await.unwrap();
    let to_send = sent.clone();
    let sender = tokio::spawn(async move {
        for part in to_send.chunks(3_001) {
            stream.send_data(part).await.unwrap();
        }
        stream.send_fin();
        stream
    });

    let (sid, open) = carrier.expect_open().await;
    assert_eq!((open.host.as_str(), open.port), ("example.com", 443));
    let mut received = Vec::new();
    loop {
        let frame = carrier.recv().await;
        assert_eq!(frame.stream_id, sid);
        match frame.frame_type {
            FrameType::Data => received.extend_from_slice(&frame.payload),
            FrameType::Fin => break,
            other => panic!("unexpected {other:?}"),
        }
    }
    assert!(received == sent, "bytes were reordered, changed or lost");
    sender.await.unwrap();
}

#[tokio::test]
async fn confirmed_open_follows_the_relays_answer() {
    let (_relay, pool, mut carriers) =
        ScriptedRelay::with_pool(|cfg| cfg.optimistic_open = false).await;
    let carrier = &mut carriers[0];

    for (answer, should_open) in [(FrameType::OpenOk, true), (FrameType::Rst, false)] {
        let (opened, ()) = tokio::join!(pool.open_stream("example.com", 443), async {
            let (sid, _) = carrier.expect(FrameType::Open).await;
            carrier.send(answer, sid, b"").await;
        });
        assert_eq!(opened.is_ok(), should_open, "after {answer:?}");
        if let Ok(mut stream) = opened {
            stream.send_rst();
            carrier.expect(FrameType::Rst).await;
        }
    }
}

#[tokio::test]
async fn new_page_overtakes_a_queued_upload() {
    const UPLOAD: usize = 32 << 20;
    let (_relay, pool, mut carriers) = ScriptedRelay::with_pool(|_| {}).await;
    let carrier = &mut carriers[0];

    let accepted = Arc::new(AtomicUsize::new(0));
    let mut upload = pool.open_stream("upload.example", 443).await.unwrap();
    let count = accepted.clone();
    let uploading = tokio::spawn(async move {
        let chunk = vec![0u8; MAX_CHUNK_LEN];
        for _ in 0..UPLOAD / MAX_CHUNK_LEN {
            upload.send_data(&chunk).await.unwrap();
            count.fetch_add(MAX_CHUNK_LEN, Ordering::Relaxed);
        }
        upload.send_fin();
        upload
    });
    let (upload_sid, _) = carrier.expect_open().await;
    carrier
        .send_frame(Frame::window_update(upload_sid, u64::MAX))
        .await;

    // The relay reads nothing more yet, so the upload fills the socket and then its own queue.
    let mut queued_by_page = 0;
    loop {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let now = accepted.load(Ordering::Relaxed);
        if now == queued_by_page && now > 0 {
            break;
        }
        queued_by_page = now;
    }
    assert!(queued_by_page < UPLOAD);
    let _page = tokio::time::timeout(WAIT, pool.open_stream("page.example", 443))
        .await
        .expect("a full queue must not hold up a new page")
        .unwrap();

    let mut before_page = 0;
    loop {
        let frame = carrier.recv().await;
        match frame.frame_type {
            FrameType::Open => break,
            FrameType::Data => before_page += frame.payload.len(),
            other => panic!("unexpected {other:?}"),
        }
    }
    assert!(
        before_page <= queued_by_page / 2,
        "{before_page} of {queued_by_page} bytes came first, including queued ones"
    );
    while carrier.recv().await.frame_type != FrameType::Fin {}
    uploading.await.unwrap();
}

#[tokio::test]
async fn a_download_continues_on_another_carrier_when_one_is_lost() {
    let (relay, pool, mut carriers) = ScriptedRelay::with_pool(|cfg| cfg.num_carriers = 2).await;
    let mut stream = pool.open_stream("a.example", 443).await.unwrap();
    let (mut lost, mut other) = (carriers.remove(0), carriers.remove(0));
    assert_eq!(lost.join.session, other.join.session);
    assert_ne!(lost.join.lane, other.join.lane);
    // The request takes both ways at once, so that it does not matter if one of them is dead.
    let (sid, _) = lost.expect_open().await;
    assert_eq!(other.expect_open().await.0, sid);

    lost.send(FrameType::Data, sid, b"0123456789").await;
    assert!(
        matches!(recv(&mut stream).await, Some(StreamEvent::Data(d)) if d == b"0123456789"[..])
    );
    let gone = lost.join.lane;
    drop(lost);

    // The relay hears what arrived, and may repeat bytes. The reader must not see them twice.
    let told = loop {
        let frame = other.recv_silently().await;
        if frame.frame_type == FrameType::LaneClosed {
            break frame;
        }
    };
    assert_eq!((told.stream_id, told.offset), (gone, 1));
    other.sent.insert(sid, 5);
    other.send(FrameType::Data, sid, b"56789abc").await;
    other.send(FrameType::Fin, sid, b"").await;
    assert!(matches!(recv(&mut stream).await, Some(StreamEvent::Data(d)) if d == b"abc"[..]));
    assert!(matches!(recv(&mut stream).await, Some(StreamEvent::Fin)));

    let replacement = relay.accept().await;
    assert_eq!(replacement.join.session, other.join.session);
    assert!(![gone, other.join.lane].contains(&replacement.join.lane));
}

#[tokio::test]
async fn an_upload_resends_only_what_the_relay_did_not_acknowledge() {
    let (relay, pool, mut carriers) = ScriptedRelay::with_pool(|_| {}).await;
    let mut carrier = carriers.remove(0);
    let mut stream = pool.open_stream("a.example", 443).await.unwrap();
    let sent: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
    // More than waits in line at once, so it is sent while the relay reads.
    let data = sent.clone();
    let _sending = tokio::spawn(async move {
        stream.send_data(&data).await.unwrap();
        stream.send_fin();
        std::future::pending::<()>().await;
        drop(stream);
    });
    carrier.expect_open().await;
    let mut acked = 0;
    while acked < 30_000 {
        acked += carrier.recv().await.payload.len();
    }
    // Let the acknowledgement arrive before the carrier goes.
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(carrier);

    let mut carrier = relay.accept().await;
    let mut resent = Vec::new();
    loop {
        let frame = carrier.recv().await;
        match frame.frame_type {
            FrameType::Data => {
                assert_eq!(frame.offset, (acked + resent.len()) as u64);
                resent.extend_from_slice(&frame.payload);
            }
            FrameType::Fin => break,
            other => panic!("unexpected {other:?}"),
        }
    }
    assert!(resent == sent[acked..], "bytes changed or lost");
}

#[tokio::test]
async fn an_upload_gets_past_a_carrier_that_went_silent() {
    let (relay, pool, mut carriers) = ScriptedRelay::with_pool(|cfg| {
        cfg.num_carriers = 2;
        cfg.blackhole_watchdog = true;
    })
    .await;
    let _silent = carriers.remove(0);
    let mut other = carriers.remove(0);
    let mut stream = pool.open_stream("a.example", 443).await.unwrap();
    let sent: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    // More than waits in line at once, so it is sent while the relay reads.
    let data = sent.clone();
    let _sending = tokio::spawn(async move {
        stream.send_data(&data).await.unwrap();
        stream.send_fin();
        std::future::pending::<()>().await;
        drop(stream);
    });

    let received = RecvHalf::new(1 << 20);
    let answering = async {
        loop {
            let frame = other.recv().await;
            match frame.frame_type {
                FrameType::Data => received.data(frame.offset, frame.payload).unwrap(),
                FrameType::Fin => received.fin(frame.offset).unwrap(),
                _ => {}
            }
        }
    };
    let reading = async {
        let mut got = Vec::new();
        while let Some(Received::Data(bytes)) = received.next().await {
            got.extend_from_slice(&bytes);
        }
        // Long enough for the watchdog to act.
        relay.accept().await;
        wait_until(&pool, |c| c.len() == 2).await;
        got
    };
    let got = tokio::select! {
        () = answering => unreachable!(),
        got = reading => got,
    };
    assert!(got == sent, "bytes changed or lost");
    assert_eq!(pool.metrics().await.blackhole_evictions, 1);
}

#[tokio::test]
async fn a_relay_that_restarted_ends_the_old_streams() {
    let (relay, pool, mut carriers) = ScriptedRelay::with_pool(|_| {}).await;
    let mut stream = pool.open_stream("a.example", 443).await.unwrap();
    let old = carriers[0].join.session;
    carriers[0].send(FrameType::SessionLost, 0, b"").await;
    assert!(matches!(recv(&mut stream).await, Some(StreamEvent::Rst)));
    let mut carrier = relay.accept().await;
    assert_ne!(carrier.join.session, old);
    assert!(!carrier.join.known);
    let _next = pool.open_stream("b.example", 443).await.unwrap();
    assert_eq!(carrier.expect_open().await.1.host, "b.example");
}

#[tokio::test]
async fn without_any_carrier_answers_are_given_up_before_quiet_connections() {
    let (relay, pool, mut carriers) = ScriptedRelay::with_pool(|_| {}).await;
    let mut page = pool.open_stream("a.example", 443).await.unwrap();
    page.send_data(b"GET /").await.unwrap();
    carriers[0].expect_open().await;
    let mut quiet = pool.open_stream("b.example", 443).await.unwrap();
    drop((relay, carriers));
    wait_until(&pool, |c| c.is_empty()).await;

    tokio::time::pause();
    let lost_at = Instant::now();
    for (stream, minutes) in [(&mut page, 1), (&mut quiet, 15)] {
        let event = tokio::time::timeout(Duration::from_secs(1200), stream.recv()).await;
        assert!(matches!(event, Ok(Some(StreamEvent::Rst))));
        let waited = lost_at.elapsed().as_secs();
        assert!(
            (60 * minutes - 5..60 * minutes + 60).contains(&waited),
            "{waited} s"
        );
    }
}

#[tokio::test]
async fn a_stream_nobody_reads_does_not_block_others() {
    let (_relay, pool, mut carriers) = ScriptedRelay::with_pool(|_| {}).await;
    let carrier = &mut carriers[0];

    let _paused_download = pool.open_stream("video.example", 443).await.unwrap();
    let mut page = pool.open_stream("page.example", 443).await.unwrap();
    let (paused_sid, _) = carrier.expect(FrameType::Open).await;
    let (page_sid, _) = carrier.expect(FrameType::Open).await;

    // 100 KB, far below the 1 MiB default stream window.
    for _ in 0..100 {
        carrier.send(FrameType::Data, paused_sid, &[0; 1024]).await;
    }
    carrier.send(FrameType::Data, page_sid, b"page").await;
    let event = tokio::time::timeout(Duration::from_secs(1), page.recv())
        .await
        .expect("the page must load while the download is paused");
    assert!(matches!(event, Some(StreamEvent::Data(d)) if d == b"page"[..]));
}

#[tokio::test]
async fn streams_closed_without_data_stop_counting_as_opening() {
    let (_relay, pool, mut carriers) = ScriptedRelay::with_pool(|_| {}).await;
    let carrier = &mut carriers[0];

    // One stream cancelled by the client, one ended by the origin before it sent anything.
    let cancelled = pool.open_stream("a.example", 443).await.unwrap();
    carrier.expect_open().await;
    drop(cancelled);
    carrier.expect(FrameType::Rst).await;
    let mut ended = pool.open_stream("b.example", 443).await.unwrap();
    let (ended_sid, _) = carrier.expect_open().await;
    carrier.send(FrameType::Fin, ended_sid, b"").await;
    assert!(matches!(recv(&mut ended).await, Some(StreamEvent::Fin)));
    drop(ended);
    carrier.expect(FrameType::Rst).await;

    let metrics = pool.metrics().await;
    assert_eq!(metrics.active_streams, 0);
    assert_eq!(metrics.unanswered_streams, 0);
}

#[tokio::test]
async fn an_open_the_relay_never_answers_stops_counting_as_opening() {
    let (_relay, pool, mut carriers) =
        ScriptedRelay::with_pool(|cfg| cfg.optimistic_open = false).await;

    // Skip through the seconds the pool waits for an answer.
    tokio::time::pause();
    assert!(pool.open_stream("example.com", 443).await.is_err());
    tokio::time::resume();

    carriers[0].expect(FrameType::Open).await;
    let metrics = pool.metrics().await;
    assert_eq!(metrics.active_streams, 0);
    assert_eq!(metrics.unanswered_streams, 0);
}

#[tokio::test]
async fn reconnect_delay_grows_on_repeated_failure_and_resets_after_a_stable_connection() {
    let (relay, pool, mut carriers) = ScriptedRelay::with_pool(|_| {}).await;
    let mut carrier = carriers.remove(0);

    let mut delays = Vec::new();
    for stable in [false, false, false, true, true] {
        if stable {
            tokio::time::pause();
            tokio::time::sleep(Duration::from_secs(6)).await;
            tokio::time::resume();
        }
        drop(carrier);
        wait_until(&pool, |c| c.is_empty()).await;

        // A paused clock can jump to the dial timeout before the OS delivers
        // the loopback connection. Keep real time while waiting for real I/O.
        let lost_at = Instant::now();
        let (tcp, _) = tokio::time::timeout(WAIT, relay.listener.accept())
            .await
            .unwrap()
            .unwrap();
        delays.push(lost_at.elapsed());
        carrier = relay.handshake(tcp).await.unwrap();
        wait_until(&pool, |c| c.len() == 1).await;
    }

    // Two steps apart, because the spread between slots can make neighbouring waits overlap.
    assert!(delays[2] > delays[0], "{delays:?}");
    for delay in &delays[3..] {
        assert!(*delay <= Duration::from_millis(350), "{delays:?}");
    }
}

/// Whether a pool sends padding in its first seconds without traffic, when pings take `answers_in`.
async fn sends_padding_when_quiet(answers_in: Duration) -> bool {
    let watched = |cfg: &mut PoolConfig| cfg.blackhole_watchdog = true;
    let (_relay, _pool, mut carriers) = ScriptedRelay::answering_in(answers_in, watched).await;
    let carrier = &mut carriers[0];
    let until = Instant::now() + Duration::from_secs(5);
    while let Ok(frame) = tokio::time::timeout_at(until, carrier.recv_silently()).await {
        match frame.frame_type {
            FrameType::Ping => {
                tokio::time::sleep(answers_in).await;
                carrier.send_frame(Frame::pong(frame.payload)).await;
            }
            FrameType::Padding => return true,
            _ => {}
        }
    }
    false
}

#[tokio::test]
async fn a_quiet_pool_far_from_its_relay_finds_out_how_fast_uploads_are() {
    let (far, near) = tokio::join!(
        sends_padding_when_quiet(Duration::from_millis(300)),
        sends_padding_when_quiet(Duration::ZERO),
    );
    assert!(far);
    assert!(!near);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn second_network_connects_for_real_traffic_and_stops_at_its_limit() {
    let (relay, pool, mut carriers) = ScriptedRelay::with_pool(|_| {}).await;
    use skymux_core::ExtraNetwork;
    use skymux_net::DeviceNetwork;
    use skymux_proto::Network;
    pool.set_extra_network(Some(ExtraNetwork {
        network: DeviceNetwork::Interface("lo".to_string()),
        allowance: 300_000,
    }))
    .await;
    let before = pool.metrics().await.extra_network;
    assert_eq!((before.on, before.used_bytes), (true, 0), "used while idle");

    let page = Frame::new(FrameType::Padding, 0, vec![0; MAX_CHUNK_LEN]);
    for _ in 0..80_000_usize.div_ceil(MAX_CHUNK_LEN) {
        carriers[0].send_frame(page.clone()).await;
    }
    let mut extra = relay.accept().await;
    assert_eq!(extra.join.network, Network::Extra);
    assert_eq!(extra.join.session, carriers[0].join.session);

    // More than it may carry. The connection ends before all of it is through.
    let flood = async { while write_frame(&mut extra.tls, &page).await.is_ok() {} };
    tokio::time::timeout(WAIT, flood)
        .await
        .expect("the second network should be turned off at its limit");
    let after = pool.metrics().await.extra_network;
    assert!(!after.on, "{after:?}");
    wait_until(&pool, |c| c.len() == 1).await;
    // The main network carries on.
    let _stream = pool.open_stream("a.example", 443).await.unwrap();
    carriers[0].expect_open().await;
}
