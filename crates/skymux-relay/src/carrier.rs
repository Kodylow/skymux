use crate::auth::{IpAuthRateLimiter, WindowCounter};
use crate::config::RelayConfig;
use crate::dns::{build_edge_tls_config, DnsCache};
use crate::edge::{edge_error_frame, run_edge_request, OriginFetcher};
use crate::express::{self, Owner};
use crate::origin::EdgeUpstream;
use crate::stream::{
    run_target_stream, InteractiveRegistry, StreamFlow, StreamHandle, UpstreamMsg,
};
use anyhow::{anyhow, Result};
use bytes::Bytes;
use rustls::ServerConfig;
use skymux_net::{tune_tcp_stream, HostCongestionControl};
use skymux_proto::express::ExpressReply;
use skymux_proto::flow::RECV_QUEUE_FRAMES;
use skymux_proto::{
    read_frame, write_frame, Frame, FrameType, BULK_QUEUE_FRAMES, HEADER_LEN, PROTO_MAGIC,
};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Mutex, Semaphore};
use tokio_rustls::TlsAcceptor;
use tracing::{debug, info, warn};

/// Bytes gathered before the carrier writer hands them to the transport.
const WRITE_BATCH_LEN: usize = 192 * 1024;
/// Carrier read buffer. TLS yields at most one 16 KiB record per read.
const READ_BUFFER_LEN: usize = 32 * 1024;
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(100);

/// Log the congestion control in use. Without BBR, ordinary packet loss makes long-distance
/// connections slow down sharply. `behind_proxy` relays usually have the client's connection
/// ending at a proxy, so there the host's default is what counts.
pub(crate) fn report_congestion_control(behind_proxy: bool) -> HostCongestionControl {
    let cc = HostCongestionControl::detect();
    let in_use = if behind_proxy {
        &cc.host_default
    } else {
        &cc.skymux
    };
    if in_use == "bbr" {
        info!(skymux = %cc.skymux, host_default = %cc.host_default, "BBR is in use");
    } else {
        warn!(
            skymux = %cc.skymux,
            host_default = %cc.host_default,
            "BBR is not in use, so downloads will be slow on links that lose packets. \
             See \"Speed\" in deploy/README.md"
        );
    }
    cc
}

/// Accept the next connection, riding out transient failures. Running out of file descriptors
/// must delay new carriers, not end the relay and every carrier already on it.
pub(crate) async fn accept_carrier(listener: &TcpListener) -> (TcpStream, SocketAddr) {
    loop {
        match listener.accept().await {
            Ok(conn) => return conn,
            Err(e) => {
                warn!(error = %e, "accept failed; retrying");
                tokio::time::sleep(ACCEPT_RETRY_DELAY).await;
            }
        }
    }
}

/// How long a carrier that used up its frame allowance goes unread. Short enough that pings on it
/// are still answered in time.
const FRAME_PAUSE: Duration = Duration::from_millis(25);

/// Bounds the frames handled per second by leaving the rest in the socket, so TCP slows the
/// sender down. Allows bursts of up to one second's worth.
struct FramePacer {
    per_sec: f64,
    allowance: f64,
    updated: Instant,
}

impl FramePacer {
    /// `per_sec` of 0 means unlimited.
    fn new(per_sec: u32) -> Self {
        Self {
            per_sec: f64::from(per_sec),
            allowance: f64::from(per_sec),
            updated: Instant::now(),
        }
    }

    async fn admit(&mut self) {
        if self.per_sec == 0.0 {
            return;
        }
        self.allowance -= 1.0;
        while self.allowance < 0.0 {
            tokio::time::sleep(FRAME_PAUSE).await;
            let now = Instant::now();
            let earned = (now - self.updated).as_secs_f64() * self.per_sec;
            self.allowance = (self.allowance + earned).min(self.per_sec);
            self.updated = now;
        }
    }
}

async fn send_frame_bounded(
    tx: &mpsc::Sender<Frame>,
    frame: Frame,
    timeout: Duration,
) -> Result<()> {
    if timeout.is_zero() {
        tx.send(frame)
            .await
            .map_err(|_| anyhow!("carrier writer closed"))
    } else {
        match tokio::time::timeout(timeout, tx.send(frame)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(anyhow!("carrier writer closed")),
            Err(_) => Err(anyhow!("carrier evicted: write backpressure timeout")),
        }
    }
}

/// Tells a client that it speaks another protocol version, so that it can say so.
async fn reject_version<S>(
    mut rd: impl AsyncRead + Unpin,
    mut wr: tokio::io::WriteHalf<S>,
    magic: [u8; 4],
    zero_knowledge: bool,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite,
{
    if !zero_knowledge {
        warn!(client = %magic.escape_ascii(), relay = %PROTO_MAGIC.escape_ascii(), "client speaks another protocol version");
    }
    let reply = Frame::new(FrameType::WrongVersion, 0, Bytes::from_static(PROTO_MAGIC));
    // Closing with unread input would reset the connection and could destroy the reply.
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        write_frame(&mut wr, &reply).await?;
        wr.shutdown().await?;
        tokio::io::copy(&mut rd, &mut tokio::io::sink()).await?;
        anyhow::Ok(())
    })
    .await;
    Err(anyhow!("client speaks another protocol version"))
}

pub async fn run_relay(config: RelayConfig, tls_config: Arc<ServerConfig>) -> Result<()> {
    let listener = TcpListener::bind(&config.listen_addr).await?;
    let acceptor = TlsAcceptor::from(tls_config);
    let edge_tls = build_edge_tls_config(if config.zero_knowledge {
        None
    } else {
        config.edge_ca_cert.as_ref()
    })?;
    let dns_ttl = if config.zero_knowledge {
        0
    } else {
        config.dns_cache_ttl_secs
    };
    let dns_cache = Arc::new(DnsCache::new(
        dns_ttl,
        config.effective_dns_cache_max_entries(),
    ));
    let max_connections = config.effective_max_connections();
    let conn_sem = Arc::new(Semaphore::new(max_connections));
    let auth_limiter = Arc::new(IpAuthRateLimiter::from_config(&config));
    let interactive = InteractiveRegistry::default();
    let config = Arc::new(config);

    info!(
        listen = %config.listen_addr,
        zero_knowledge = config.zero_knowledge,
        "skymux relay listening"
    );
    report_congestion_control(false);

    loop {
        let (tcp, peer) = accept_carrier(&listener).await;
        let peer_ip = peer.ip();
        if let Err(retry_after) = auth_limiter.check(peer_ip).await {
            if !config.zero_knowledge {
                warn!(
                    %peer,
                    retry_after_ms = retry_after.as_millis() as u64,
                    "mTLS carrier dropped: IP in auth failure backoff"
                );
            }
            drop(tcp);
            continue;
        }
        let Ok(conn_permit) = conn_sem.clone().try_acquire_owned() else {
            if !config.zero_knowledge {
                warn!(
                    %peer,
                    max_connections,
                    "mTLS carrier rejected: connection cap reached"
                );
            }
            drop(tcp);
            continue;
        };
        let acceptor = acceptor.clone();
        let edge_tls = edge_tls.clone();
        let config = config.clone();
        let dns_cache = dns_cache.clone();
        let auth_limiter = auth_limiter.clone();
        let client = Client {
            active_interactive: interactive.for_client(peer_ip),
            owner: Owner::new(None),
        };

        tokio::spawn(async move {
            let _conn_permit = conn_permit;
            let tune = tune_tcp_stream(&tcp, config.mss);
            if !config.zero_knowledge {
                debug!(%peer, cc = %tune.congestion_control, mss = tune.mss_applied, "carrier TCP accepted");
            }
            match tokio::time::timeout(Duration::from_secs(12), acceptor.accept(tcp)).await {
                Ok(Ok(tls)) => {
                    auth_limiter.record_success(peer_ip).await;
                    if let Err(e) =
                        handle_carrier(tls, edge_tls, config.clone(), dns_cache, client).await
                    {
                        if !config.zero_knowledge {
                            debug!(%peer, error = %e, "carrier ended");
                        }
                    }
                }
                Ok(Err(e)) => {
                    let backoff = auth_limiter.record_failure(peer_ip).await;
                    if !config.zero_knowledge {
                        warn!(
                            %peer,
                            error = %e,
                            backoff_ms = backoff.map(|d| d.as_millis() as u64),
                            "mTLS handshake rejected"
                        );
                    }
                }
                Err(_) => {
                    let backoff = auth_limiter.record_failure(peer_ip).await;
                    if !config.zero_knowledge {
                        warn!(
                            %peer,
                            backoff_ms = backoff.map(|d| d.as_millis() as u64),
                            "mTLS handshake timed out"
                        );
                    }
                }
            }
        });
    }
}

/// Who is at the other end of a carrier.
#[derive(Clone)]
pub(crate) struct Client {
    /// Loading streams of everyone at the client's address.
    pub(crate) active_interactive: Arc<AtomicUsize>,
    pub(crate) owner: Owner,
}

pub(crate) async fn handle_carrier<S>(
    stream: S,
    edge_tls: Arc<EdgeUpstream>,
    config: Arc<RelayConfig>,
    dns_cache: Arc<DnsCache>,
    client: Client,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (rd, mut wr) = tokio::io::split(stream);
    let mut rd = tokio::io::BufReader::with_capacity(READ_BUFFER_LEN, rd);
    let mut magic = [0u8; 4];
    tokio::time::timeout(Duration::from_secs(10), rd.read_exact(&mut magic)).await??;
    if &magic != PROTO_MAGIC {
        return reject_version(rd, wr, magic, config.zero_knowledge).await;
    }

    let (hi_tx, mut hi_rx) = mpsc::channel::<Frame>(256);
    let (lo_tx, mut lo_rx) = mpsc::channel::<Frame>(BULK_QUEUE_FRAMES);
    let prio = config.priority_scheduling;
    let io_timeout = config.carrier_idle_timeout;

    let writer_task = tokio::spawn(async move {
        loop {
            let frame = if prio {
                // Strict biased priority: hi_rx is bounded to control + first 16 KiB per stream,
                // guaranteeing one-way hi_tx -> lo_tx transitions preserve strict per-stream FIFO.
                tokio::select! {
                    biased;
                    Some(f) = hi_rx.recv() => f,
                    Some(f) = lo_rx.recv() => f,
                    else => break,
                }
            } else {
                tokio::select! {
                    Some(f) = lo_rx.recv() => f,
                    Some(f) = hi_rx.recv() => f,
                    else => break,
                }
            };
            let write_batch = async {
                // Dropped after the flush, so an idle carrier holds no write buffer.
                let mut batch = Vec::with_capacity(HEADER_LEN + frame.payload.len());
                write_frame(&mut batch, &frame).await?;
                let mut coalesced = 0;
                while coalesced < 32 {
                    if batch.len() >= WRITE_BATCH_LEN {
                        wr.write_all(&batch).await?;
                        batch.clear();
                    }
                    let next = if prio {
                        hi_rx.try_recv().ok().or_else(|| lo_rx.try_recv().ok())
                    } else {
                        lo_rx.try_recv().ok().or_else(|| hi_rx.try_recv().ok())
                    };
                    match next {
                        Some(nf) => {
                            write_frame(&mut batch, &nf).await?;
                            coalesced += 1;
                        }
                        None => break,
                    }
                }
                wr.write_all(&batch).await?;
                wr.flush().await?;
                Ok::<(), anyhow::Error>(())
            };
            let write_ok = if io_timeout.is_zero() {
                write_batch.await.is_ok()
            } else {
                matches!(
                    tokio::time::timeout(io_timeout, write_batch).await,
                    Ok(Ok(()))
                )
            };
            if !write_ok {
                break;
            }
        }
    });

    let streams: Arc<Mutex<HashMap<u32, StreamHandle>>> = Arc::new(Mutex::new(HashMap::new()));
    let edge_sem = Arc::new(Semaphore::new(
        config.effective_max_edge_requests_per_carrier(),
    ));
    let origin = OriginFetcher {
        config: config.clone(),
        dns_cache: dns_cache.clone(),
        upstream: edge_tls,
    };
    let mut edge_tasks = tokio::task::JoinSet::new();
    let mut stream_tasks = tokio::task::JoinSet::new();
    let mut ping_limiter = WindowCounter::new(config.max_pings_per_sec);
    let mut frame_pacer = FramePacer::new(config.max_frames_per_sec);

    let res = async {
        loop {
            let frame = if io_timeout.is_zero() {
                read_frame(&mut rd).await?
            } else {
                match tokio::time::timeout(io_timeout, read_frame(&mut rd)).await {
                    Ok(res) => res?,
                    Err(_) => return Err(anyhow!("carrier evicted: idle read timeout")),
                }
            };
            frame_pacer.admit().await;
            match frame.frame_type {
                FrameType::Ping => {
                    if !ping_limiter.check_and_increment() {
                        return Err(anyhow!("carrier evicted: ping flood limit exceeded"));
                    }
                    send_frame_bounded(&hi_tx, Frame::pong(frame.payload), io_timeout).await?;
                }
                FrameType::WindowUpdate => {
                    if let Some(credit) = Frame::parse_window_update(&frame.payload) {
                        if let Some(h) = streams.lock().await.get(&frame.stream_id) {
                            h.flow.send_credit.grant(credit);
                        }
                    }
                }
                FrameType::Open => {
                    let sid = frame.stream_id;
                    let (host, port) = match Frame::parse_open(&frame.payload) {
                        Ok(hp) => hp,
                        Err(_) => {
                            send_frame_bounded(
                                &hi_tx,
                                Frame::new(FrameType::Rst, sid, Bytes::new()),
                                io_timeout,
                            )
                            .await?;
                            continue;
                        }
                    };
                    while stream_tasks.try_join_next().is_some() {}
                    let mut map = streams.lock().await;
                    if map.len() >= config.max_streams_per_carrier {
                        drop(map);
                        send_frame_bounded(
                            &hi_tx,
                            Frame::new(FrameType::Rst, sid, Bytes::new()),
                            io_timeout,
                        )
                        .await?;
                        continue;
                    }
                    // Pre-register bounded channel synchronously so pipelined 0-RTT ClientHello frames queue safely
                    let (up_tx, up_rx) = mpsc::channel::<UpstreamMsg>(RECV_QUEUE_FRAMES);
                    let flow = StreamFlow::new();

                    let cfg = config.clone();
                    let dns = dns_cache.clone();
                    let hi = hi_tx.clone();
                    let lo = lo_tx.clone();
                    let map_ref = streams.clone();
                    let inter_ref = client.active_interactive.clone();

                    let task_flow = flow.clone();
                    let abort = stream_tasks.spawn(async move {
                        run_target_stream(
                            sid, host, port, up_rx, cfg, dns, hi, lo, map_ref, inter_ref, task_flow,
                        )
                        .await;
                    });
                    let handle = StreamHandle {
                        tx: up_tx,
                        abort,
                        flow,
                    };
                    if let Some(prev) = map.insert(sid, handle) {
                        prev.abort.abort();
                    }
                    drop(map);
                }
                FrameType::Data => {
                    let target = streams
                        .lock()
                        .await
                        .get(&frame.stream_id)
                        .map(|h| (h.tx.clone(), h.flow.recv_window.clone()));
                    if let Some((tx, recv_window)) = target {
                        // Credit bounds the queue, so a full one means the client ignored it.
                        let within_window = recv_window.receive(frame.payload.len());
                        let queued = tx.try_send(UpstreamMsg::Data(frame.payload)).is_ok();
                        if !(within_window && queued) {
                            if let Some(h) = streams.lock().await.remove(&frame.stream_id) {
                                h.abort.abort();
                            }
                            send_frame_bounded(
                                &hi_tx,
                                Frame::new(FrameType::Rst, frame.stream_id, Bytes::new()),
                                io_timeout,
                            )
                            .await?;
                        }
                    }
                }
                FrameType::Fin => {
                    let target = streams
                        .lock()
                        .await
                        .get(&frame.stream_id)
                        .map(|h| h.tx.clone());
                    if let Some(tx) = target {
                        if tx.try_send(UpstreamMsg::Fin).is_err() {
                            if let Some(h) = streams.lock().await.remove(&frame.stream_id) {
                                h.abort.abort();
                            }
                            send_frame_bounded(
                                &hi_tx,
                                Frame::new(FrameType::Rst, frame.stream_id, Bytes::new()),
                                io_timeout,
                            )
                            .await?;
                        }
                    }
                }
                FrameType::Rst => {
                    if let Some(h) = streams.lock().await.remove(&frame.stream_id) {
                        h.abort.abort();
                    }
                }
                FrameType::EdgeReq => {
                    let sid = frame.stream_id;
                    if config.zero_knowledge {
                        send_frame_bounded(
                            &hi_tx,
                            Frame::new(FrameType::Rst, sid, Bytes::new()),
                            io_timeout,
                        )
                        .await?;
                        continue;
                    }
                    // Reap completed Edge workers so JoinSet never accumulates finished handles.
                    while edge_tasks.try_join_next().is_some() {}
                    let Ok(edge_permit) = edge_sem.clone().try_acquire_owned() else {
                        send_frame_bounded(
                            &hi_tx,
                            edge_error_frame(sid, 503, "too many concurrent edge requests"),
                            io_timeout,
                        )
                        .await?;
                        continue;
                    };
                    let payload = frame.payload;
                    let origin = origin.clone();
                    let hi = hi_tx.clone();
                    edge_tasks.spawn(async move {
                        let _edge_permit = edge_permit;
                        run_edge_request(sid, payload, origin, hi).await;
                    });
                }
                FrameType::ExpressReq => {
                    let sid = frame.stream_id;
                    let mut map = streams.lock().await;
                    let refusal = if !config.express_pages {
                        Some(ExpressReply::TurnedOff)
                    } else {
                        (map.len() >= config.max_streams_per_carrier).then(express::too_busy)
                    };
                    if let Some(reply) = refusal {
                        drop(map);
                        send_frame_bounded(&hi_tx, express::reply_frame(sid, &reply), io_timeout)
                            .await?;
                        continue;
                    }
                    while stream_tasks.try_join_next().is_some() {}
                    // The client sends nothing more on this stream, so its queue has no reader.
                    let (tx, _) = mpsc::channel(1);
                    let flow = StreamFlow::new();
                    let reader = express::PageReader {
                        sid,
                        hi_tx: hi_tx.clone(),
                        lo_tx: lo_tx.clone(),
                        credit: flow.send_credit.clone(),
                        owner: client.owner.clone(),
                    };
                    let (origin, map_ref) = (origin.clone(), streams.clone());
                    let abort = stream_tasks.spawn(async move {
                        reader.run(frame.payload, origin).await;
                        map_ref.lock().await.remove(&sid);
                    });
                    if let Some(prev) = map.insert(sid, StreamHandle { tx, abort, flow }) {
                        prev.abort.abort();
                    }
                }
                _ => {}
            }
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    }
    .await;

    streams.lock().await.clear();
    // Cancel and join all in-flight stream & Edge workers before returning so sockets,
    // buffers, and permits are reclaimed before the carrier connection permit is released.
    stream_tasks.abort_all();
    while stream_tasks.join_next().await.is_some() {}
    edge_tasks.abort_all();
    while edge_tasks.join_next().await.is_some() {}
    writer_task.abort();
    let _ = writer_task.await;
    res
}
