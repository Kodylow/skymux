//! Carrier pool behaviour, driven by a scripted relay that controls every frame on the wire.

use bytes::Bytes;
use skymux_core::{CarrierPool, CarrierSnapshot, MuxStream, PoolConfig, StreamEvent};
use skymux_net::{build_client_tls_config, build_server_tls_config, generate_mtls_pki};
use skymux_proto::{
    read_frame, write_frame, Frame, FrameType, BULK_QUEUE_FRAMES, MAX_CHUNK_LEN, PROTO_MAGIC,
};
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
struct RelayCarrier(TlsStream<TcpStream>);

impl RelayCarrier {
    /// Read the next frame, answering any pings that come first.
    async fn recv(&mut self) -> Frame {
        loop {
            let frame = tokio::time::timeout(WAIT, read_frame(&mut self.0))
                .await
                .expect("pool should send another frame")
                .expect("carrier should stay open");
            if frame.frame_type != FrameType::Ping {
                return frame;
            }
            write_frame(&mut self.0, &Frame::pong(frame.payload))
                .await
                .unwrap();
            self.0.flush().await.unwrap();
        }
    }

    async fn send(&mut self, frame_type: FrameType, sid: u32, payload: &'static [u8]) {
        let frame = Frame::new(frame_type, sid, Bytes::from_static(payload));
        write_frame(&mut self.0, &frame).await.unwrap();
        self.0.flush().await.unwrap();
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
}

impl ScriptedRelay {
    /// Start a relay and a pool that dials it, returning once every carrier is connected.
    async fn with_pool(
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
        let mut tls = self.acceptor.accept(tcp).await?;
        let mut magic = [0u8; 4];
        tls.read_exact(&mut magic).await?;
        assert_eq!(&magic, PROTO_MAGIC);
        Ok(RelayCarrier(tls))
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
        stream.send_fin().await;
        stream
    });

    let (sid, target) = carrier.expect(FrameType::Open).await;
    assert_eq!(
        Frame::parse_open(&target).unwrap(),
        ("example.com".to_string(), 443)
    );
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
            stream.send_rst().await;
            carrier.expect(FrameType::Rst).await;
        }
    }
}

#[tokio::test]
async fn new_page_overtakes_a_queued_upload() {
    const UPLOAD_CHUNKS: usize = 600;
    let (_relay, pool, mut carriers) = ScriptedRelay::with_pool(|_| {}).await;
    let carrier = &mut carriers[0];

    let accepted = Arc::new(AtomicUsize::new(0));
    let mut upload = pool.open_stream("upload.example", 443).await.unwrap();
    let count = accepted.clone();
    let uploading = tokio::spawn(async move {
        let chunk = vec![0u8; MAX_CHUNK_LEN];
        for _ in 0..UPLOAD_CHUNKS {
            upload.send_data(&chunk).await.unwrap();
            count.fetch_add(1, Ordering::Relaxed);
        }
        upload.send_fin().await;
        upload
    });
    let (upload_sid, _) = carrier.expect(FrameType::Open).await;
    let grant = Frame::window_update(upload_sid, u32::MAX);
    write_frame(&mut carrier.0, &grant).await.unwrap();
    carrier.0.flush().await.unwrap();

    // The relay reads nothing more yet, so the upload fills the socket and then the bulk queue.
    let mut queued_by_page = 0;
    loop {
        wait_until(&pool, |c| c[0].queued_lo == BULK_QUEUE_FRAMES).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        let now = accepted.load(Ordering::Relaxed);
        if now == queued_by_page {
            break;
        }
        queued_by_page = now;
    }
    let _page = tokio::time::timeout(WAIT, pool.open_stream("page.example", 443))
        .await
        .expect("a full bulk queue must not hold up a new page")
        .unwrap();

    let mut chunks_before_page = 0;
    loop {
        let frame = carrier.recv().await;
        match frame.frame_type {
            FrameType::Open => break,
            FrameType::Data => chunks_before_page += 1,
            other => panic!("unexpected {other:?}"),
        }
    }
    assert!(
        chunks_before_page <= queued_by_page - BULK_QUEUE_FRAMES,
        "{chunks_before_page} of {queued_by_page} chunks came first, including queued ones"
    );
    while carrier.recv().await.frame_type != FrameType::Fin {}
    uploading.await.unwrap();
}

#[tokio::test]
async fn losing_a_carrier_ends_only_its_own_streams_and_the_pool_reconnects() {
    let (relay, pool, carriers) = ScriptedRelay::with_pool(|cfg| cfg.num_carriers = 2).await;

    let mut first = pool.open_stream("a.example", 443).await.unwrap();
    let mut second = pool
        .open_stream_excluding("b.example", 443, first.carrier_id())
        .await
        .unwrap();
    assert_ne!(first.carrier_id(), second.carrier_id());

    // Work out which relay end carries which stream.
    let mut survivor = None;
    for mut carrier in carriers {
        let (sid, target) = carrier.expect(FrameType::Open).await;
        if Frame::parse_open(&target).unwrap().0 == "b.example" {
            survivor = Some((carrier, sid));
        } // The other end is dropped here, closing the first stream's carrier.
    }
    let (mut survivor, sid) = survivor.expect("one carrier must hold the second stream");

    assert!(matches!(recv(&mut first).await, Some(StreamEvent::Rst)));
    survivor.send(FrameType::Data, sid, b"still here").await;
    assert!(
        matches!(recv(&mut second).await, Some(StreamEvent::Data(d)) if d == b"still here"[..])
    );

    let mut replacement = relay.accept().await;
    wait_until(&pool, |c| c.len() == 2).await;
    let _third = pool
        .open_stream_excluding("c.example", 443, second.carrier_id())
        .await
        .unwrap();
    replacement.expect(FrameType::Open).await;
}

#[tokio::test]
async fn watchdog_replaces_only_the_carrier_that_went_silent() {
    let (relay, pool, mut carriers) = ScriptedRelay::with_pool(|cfg| {
        cfg.num_carriers = 2;
        cfg.blackhole_watchdog = true;
    })
    .await;
    let mut stream = pool.open_stream("example.com", 443).await.unwrap();

    // Find the end that holds the stream and leave it open but silent. The other answers pings.
    let mut silent = None;
    for (i, carrier) in carriers.iter_mut().enumerate() {
        let open = tokio::time::timeout(Duration::from_millis(50), carrier.expect(FrameType::Open));
        if open.await.is_ok() {
            silent = Some(i);
            break;
        }
    }
    let _silent = carriers.remove(silent.expect("one carrier must hold the stream"));
    let mut healthy = carriers.remove(0);
    let answering = tokio::spawn(async move {
        while let Ok(frame) = read_frame(&mut healthy.0).await {
            if frame.frame_type == FrameType::Ping {
                write_frame(&mut healthy.0, &Frame::pong(frame.payload))
                    .await
                    .unwrap();
                healthy.0.flush().await.unwrap();
            }
        }
    });

    // Skip through the seconds of silence the watchdog waits for.
    tokio::time::pause();
    assert!(matches!(recv(&mut stream).await, Some(StreamEvent::Rst)));
    tokio::time::resume();

    let metrics = pool.metrics().await;
    assert_eq!(metrics.blackhole_evictions, 1);
    assert_eq!(metrics.healthy_carriers, 1);
    assert_ne!(metrics.carriers[0].id, stream.carrier_id());
    relay.accept().await;
    answering.abort();
}

#[tokio::test]
async fn rescue_waits_for_a_carrier_that_answers() {
    let (_relay, pool, mut carriers) = ScriptedRelay::with_pool(|cfg| {
        cfg.num_carriers = 2;
        cfg.blackhole_watchdog = true;
    })
    .await;
    let (mut slow, mut quick) = (carriers.remove(0), carriers.remove(0));

    // A slower first answer earns this carrier more patience than the other one.
    let ping = read_frame(&mut slow.0).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    write_frame(&mut slow.0, &Frame::pong(ping.payload))
        .await
        .unwrap();
    slow.0.flush().await.unwrap();

    let first = pool.open_stream("a.example", 443).await.unwrap();
    let second = pool
        .open_stream_excluding("b.example", 443, first.carrier_id())
        .await
        .unwrap();
    let (_, target) = quick.expect(FrameType::Open).await;
    slow.expect(FrameType::Open).await;
    let on_quick = if Frame::parse_open(&target).unwrap().0 == "a.example" {
        &first
    } else {
        &second
    };

    // Let the last answers land. Then both go silent, and the quick one is late first.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let stuck = [on_quick.carrier().clone()];
    let rescue = pool.open_rescue(&stuck, "rescue.example", 443);
    tokio::pin!(rescue);
    let early = tokio::time::timeout(Duration::from_millis(1500), &mut rescue).await;
    assert!(early.is_err(), "took a carrier that may be just as dead");

    let (rescued, (_, target)) = tokio::join!(rescue, slow.expect(FrameType::Open));
    rescued.unwrap();
    assert_eq!(Frame::parse_open(&target).unwrap().0, "rescue.example");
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
    drop(cancelled);
    let mut ended = pool.open_stream("b.example", 443).await.unwrap();
    let (_, _) = carrier.expect(FrameType::Open).await;
    let mut ended_sid = None;
    for _ in 0..2 {
        let frame = carrier.recv().await;
        if frame.frame_type == FrameType::Open {
            ended_sid = Some(frame.stream_id);
        }
    }
    carrier.send(FrameType::Fin, ended_sid.unwrap(), b"").await;
    assert!(matches!(recv(&mut ended).await, Some(StreamEvent::Fin)));
    drop(ended);
    carrier.expect(FrameType::Rst).await;

    let carriers = pool.metrics().await.carriers;
    assert_eq!(carriers[0].active_streams, 0);
    assert_eq!(carriers[0].inflight_opens, 0);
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
    let carriers = pool.metrics().await.carriers;
    assert_eq!(carriers[0].active_streams, 0);
    assert_eq!(carriers[0].inflight_opens, 0);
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

        // Skip through the wait before the pool dials again, measuring it on the paused clock.
        let lost_at = Instant::now();
        tokio::time::pause();
        let (tcp, _) = relay.listener.accept().await.unwrap();
        delays.push(lost_at.elapsed());
        tokio::time::resume();
        carrier = relay.handshake(tcp).await.unwrap();
        wait_until(&pool, |c| c.len() == 1).await;
    }

    // Two steps apart, because the spread between slots can make neighbouring waits overlap.
    assert!(delays[2] > delays[0], "{delays:?}");
    for delay in &delays[3..] {
        assert!(*delay <= Duration::from_millis(350), "{delays:?}");
    }
}
