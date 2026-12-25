use crate::ask;
use crate::auth::{Handshakes, WindowCounter};
use crate::config::RelayConfig;
use crate::detour::{DetourVia, Detours};
use crate::dns::{build_edge_tls_config, DnsCache};
use crate::edge::{edge_error_frame, run_edge_request, OriginFetcher};
use crate::express;
use crate::origin::EdgeUpstream;
use crate::owner::Owner;
use crate::packages;
use crate::session::{Membership, Opened, Sessions};
use crate::stream::run_target_stream;
use anyhow::{anyhow, Context, Result};
use bytes::Bytes;
use futures_util::future::{select_all, try_join_all};
use rustls::ServerConfig;
use skymux_net::{tune_tcp_stream, CrowdStream, CrowdWatch, HostCongestionControl};
use skymux_proto::express::{MAX_REQUEST_BYTES, SEALED_HOST};
use skymux_proto::learning::Note;
use skymux_proto::{read_frame, write_frame, write_frames, Frame, FrameType, PROTO_MAGIC};
use socket2::SockRef;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Semaphore};
use tokio_rustls::TlsAcceptor;
use tracing::{debug, info, warn};

/// Edge responses waiting to be written.
const EDGE_QUEUE_FRAMES: usize = 64;
/// Carrier read buffer. TLS yields at most one 16 KiB record per read.
const READ_BUFFER_LEN: usize = 32 * 1024;
/// Connections the system holds until the relay takes them. Tokio asks for 128, which a full plane that
/// reconnects at once goes over, and those left out wait a second or more to try again. Linux itself
/// allows 4,096 unless told otherwise.
const ACCEPT_QUEUE: i32 = 4096;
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

/// Opens every address in the settings, or none if one is taken.
pub(crate) async fn listen(config: &RelayConfig) -> Result<Vec<TcpListener>> {
    let addrs = std::iter::once(&config.listen_addr).chain(&config.also_listen);
    try_join_all(addrs.map(|addr| async move {
        TcpListener::bind(addr)
            .await
            .with_context(|| format!("cannot listen on {addr}"))
    }))
    .await
}

/// Accept the next connection, riding out transient failures. Running out of file descriptors
/// must delay new carriers, not end the relay and every carrier already on it.
pub(crate) async fn accept_carrier(listeners: &[TcpListener]) -> (TcpStream, SocketAddr) {
    loop {
        let (accepted, ..) = select_all(listeners.iter().map(|l| Box::pin(l.accept()))).await;
        match accepted {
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

/// Tells a client that it speaks another protocol version, so that it can say so.
async fn reject_version<S>(
    mut rd: impl AsyncRead + Unpin,
    wr: tokio::io::WriteHalf<S>,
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
    say_goodbye(&mut rd, wr, &reply).await;
    Err(anyhow!("client speaks another protocol version"))
}

/// Sends a last frame and hangs up.
async fn say_goodbye<S>(
    rd: &mut (impl AsyncRead + Unpin),
    mut wr: tokio::io::WriteHalf<S>,
    frame: &Frame,
) where
    S: AsyncRead + AsyncWrite,
{
    // Closing with unread input would reset the connection and could destroy the frame.
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        write_frame(&mut wr, frame).await?;
        wr.shutdown().await?;
        tokio::io::copy(rd, &mut tokio::io::sink()).await?;
        anyhow::Ok(())
    })
    .await;
}

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(12);

pub async fn run_relay(config: RelayConfig, tls_config: Arc<ServerConfig>) -> Result<()> {
    let listeners = listen(&config).await?;
    for listener in &listeners {
        SockRef::from(listener).listen(ACCEPT_QUEUE)?;
    }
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
    let max_connections = config.connection_limit();
    let handshakes = Arc::new(Handshakes::new(Arc::new(Semaphore::new(max_connections))));
    let sessions = Arc::new(Sessions::new(&config, None).await?);
    let config = Arc::new(config);

    info!(
        listen = %config.listen_addr,
        zero_knowledge = config.zero_knowledge,
        "skymux relay listening"
    );
    report_congestion_control(false);

    loop {
        let (tcp, peer) = accept_carrier(&listeners).await;
        let Some(mut handshake) = handshakes.begin(peer.ip()) else {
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
        let sessions = sessions.clone();

        tokio::spawn(async move {
            let tune = tune_tcp_stream(&tcp);
            let (tcp, crowd) = CrowdStream::new(tcp);
            if !config.zero_knowledge {
                debug!(%peer, cc = %tune.congestion_control, "carrier TCP accepted");
            }
            let evicted = || {
                if !config.zero_knowledge {
                    debug!(%peer, "mTLS handshake ended: a newer one needed its room");
                }
            };
            let accepted = tokio::select! {
                accepted = tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(tcp)) => accepted,
                () = handshake.evicted() => return evicted(),
            };
            let Some(_conn_permit) = handshake.finish() else {
                return evicted();
            };
            let ended = match accepted {
                Ok(Ok(tls)) => {
                    handle_carrier(
                        tls,
                        Some(crowd),
                        edge_tls,
                        config.clone(),
                        dns_cache,
                        sessions,
                        None,
                    )
                    .await
                }
                Ok(Err(e)) => Err(anyhow!("mTLS handshake rejected: {e}")),
                Err(_) => Err(anyhow!("mTLS handshake timed out")),
            };
            if let Err(e) = ended {
                if !config.zero_knowledge {
                    debug!(%peer, error = %e, "carrier ended");
                }
            }
        });
    }
}

/// `pass_hash` tells who is at the other end, if they came with a pass.
pub(crate) async fn handle_carrier<S>(
    stream: S,
    crowd: Option<CrowdWatch>,
    edge_tls: Arc<EdgeUpstream>,
    config: Arc<RelayConfig>,
    dns_cache: Arc<DnsCache>,
    sessions: Arc<Sessions>,
    owner: Option<Owner>,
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

    let io_timeout = config.carrier_idle_timeout;
    let first = read_frame_within(&mut rd, io_timeout).await?;
    let membership = if first.frame_type == FrameType::Join {
        match sessions.join(first.parse_join()?, owner.as_ref(), &config) {
            Some(membership) => membership,
            None => {
                let lost = Frame::new(FrameType::SessionLost, 0, Bytes::new());
                say_goodbye(&mut rd, wr, &lost).await;
                return Err(anyhow!("device resumed a session this relay does not know"));
            }
        }
    } else {
        Membership::private(&sessions, owner.as_ref(), &config)
    };
    let session = membership.session.clone();
    let outbox = session.outbox.clone();
    let lane = membership.lane;
    let owner = owner.unwrap_or(Owner::Session(session.number));

    if let Some(calls) = &sessions.calls {
        session.offer_calls(calls, &owner);
    }

    if let Some(crowd) = &crowd {
        crowd.start();
    }
    let writing = outbox.clone();
    let mut writer_task = tokio::spawn(async move {
        let mut frames = Vec::new();
        let mut crowded = false;
        while writing.next(lane, &mut frames).await {
            let write_batch = async {
                write_frames(&mut wr, &frames).await?;
                wr.flush().await?;
                Ok::<(), anyhow::Error>(())
            };
            let written = if io_timeout.is_zero() {
                write_batch.await
            } else {
                tokio::time::timeout(io_timeout, write_batch)
                    .await
                    .unwrap_or_else(|_| Err(anyhow!("write backpressure timeout")))
            };
            if written.is_err() {
                break;
            }
            // An idle carrier must not keep payloads that have arrived.
            frames.clear();
            let now = crowd.as_ref().is_some_and(CrowdWatch::crowded);
            if now != crowded {
                crowded = now;
                writing.lane_crowded(lane, now);
            }
        }
    });

    // Edge responses belong to this carrier.
    let (edge_tx, mut edge_rx) = mpsc::channel::<Frame>(EDGE_QUEUE_FRAMES);
    let edge_out = outbox.clone();
    let edge_forward = tokio::spawn(async move {
        while let Some(frame) = edge_rx.recv().await {
            edge_out.send_on(lane, frame);
        }
    });

    let edge_sem = Arc::new(Semaphore::new(
        config.effective_max_edge_requests_per_carrier(),
    ));
    let origin = OriginFetcher {
        config: config.clone(),
        dns_cache: dns_cache.clone(),
        upstream: edge_tls,
        owner: Some(owner.clone()),
    };
    let mut edge_tasks = tokio::task::JoinSet::new();
    let mut ping_limiter = WindowCounter::new(config.max_pings_per_sec);
    let mut frame_pacer = FramePacer::new(config.max_frames_per_sec);

    let mut first = (first.frame_type != FrameType::Join).then_some(first);
    let reader = async {
        loop {
            let frame = match first.take() {
                Some(frame) => frame,
                None => read_frame_within(&mut rd, io_timeout).await?,
            };
            session.heard();
            outbox.count_received(lane, &frame);
            frame_pacer.admit().await;
            match frame.frame_type {
                FrameType::Ping => {
                    if !ping_limiter.check_and_increment() {
                        return Err(anyhow!("carrier evicted: ping flood limit exceeded"));
                    }
                    outbox.send_on(lane, Frame::pong(frame.payload));
                }
                FrameType::Join => return Err(anyhow!("carrier joined a session too late")),
                FrameType::Ack => outbox.acknowledge(&frame),
                FrameType::LaneClosed => outbox.lane_closed(frame.stream_id, frame.offset),
                FrameType::LaneStalled => outbox.lane_stalled(frame.stream_id, frame.offset),
                FrameType::Tune => outbox.tuned(&frame),
                FrameType::Note => {
                    let note = Note::parse(&frame.payload);
                    if let (Some(app), Some(person), Some(note)) =
                        (&sessions.app, owner.person(), note)
                    {
                        app.learn(&person, note);
                    }
                }
                FrameType::Call => outbox.call_changed(frame.offset),
                FrameType::WindowUpdate => {
                    if let Some(stream) = session.get(frame.stream_id) {
                        stream.send.allow(frame.offset);
                    }
                }
                FrameType::Open => {
                    let sid = frame.stream_id;
                    let open = frame.parse_open().ok();
                    let opened = match &open {
                        Some(open) => session.open(sid, open.limit, open.purpose, &config),
                        None => Opened::Refused,
                    };
                    match (opened, open) {
                        // Frames that follow at once wait in the stream while it connects.
                        (Opened::New(stream), Some(open)) => {
                            let slot = if open.host == SEALED_HOST {
                                let Some(slot) = sessions.sealed.enter(&owner) else {
                                    session.end(sid);
                                    outbox.send(Frame::rst(sid));
                                    continue;
                                };
                                Some(slot)
                            } else {
                                None
                            };
                            let detours = match (&owner, &sessions.sisters) {
                                (Owner::Sister, _) => Detours::OnlyNearby,
                                (_, Some(sisters)) if sisters.count() > 0 => {
                                    Detours::Through(DetourVia {
                                        sisters: sisters.clone(),
                                        session: session.clone(),
                                    })
                                }
                                _ => Detours::None,
                            };
                            let work = run_target_stream(
                                (session.clone(), stream),
                                (open.host, open.port),
                                config.clone(),
                                dns_cache.clone(),
                                owner.clone(),
                                sessions.kept.enter(session.person()),
                                detours,
                            );
                            session.run(sid, async move {
                                let _slot = slot;
                                work.await;
                            });
                        }
                        (Opened::Refused, _) => outbox.send(Frame::rst(sid)),
                        _ => {}
                    }
                }
                FrameType::Data | FrameType::Fin => {
                    let sid = frame.stream_id;
                    let Some(stream) = session.get(sid) else {
                        // One answer for each stream, however much was sent on it.
                        if !session.has_ended(sid) {
                            session.end(sid);
                            outbox.send(Frame::rst(sid));
                        }
                        continue;
                    };
                    let taken = if frame.frame_type == FrameType::Data {
                        // Websites that take nothing must not fill the memory that all share.
                        if let Some(worst) = session.upload_to_end(&stream) {
                            session.end(worst);
                            outbox.send(Frame::rst(worst));
                            if worst == sid {
                                continue;
                            }
                        }
                        stream.recv.data(frame.offset, frame.payload)
                    } else {
                        stream.recv.fin(frame.offset)
                    };
                    if taken.is_err() {
                        session.end(sid);
                        outbox.send(Frame::rst(sid));
                    }
                }
                FrameType::Rst => session.end(frame.stream_id),
                FrameType::EdgeReq => {
                    let sid = frame.stream_id;
                    if config.zero_knowledge {
                        outbox.send_on(lane, Frame::rst(sid));
                        continue;
                    }
                    // Reap completed Edge workers so JoinSet never accumulates finished handles.
                    while edge_tasks.try_join_next().is_some() {}
                    let Ok(edge_permit) = edge_sem.clone().try_acquire_owned() else {
                        outbox.send_on(
                            lane,
                            edge_error_frame(sid, 503, "too many concurrent edge requests"),
                        );
                        continue;
                    };
                    let payload = frame.payload;
                    let origin = origin.clone();
                    let hi = edge_tx.clone();
                    edge_tasks.spawn(async move {
                        let _edge_permit = edge_permit;
                        run_edge_request(sid, payload, origin, hi).await;
                    });
                }
                FrameType::ExpressReq => {
                    let sid = frame.stream_id;
                    if frame.payload.len() > MAX_REQUEST_BYTES {
                        outbox.send(Frame::rst(sid));
                        continue;
                    }
                    match session.open(sid, frame.offset, express::purpose(&frame.payload), &config)
                    {
                        Opened::New(stream) => {
                            let (origin, owner) = (origin.clone(), owner.clone());
                            if packages::is_for_packages(&frame.payload) {
                                let work = packages::serve(stream, frame.payload, origin, owner);
                                session.run(sid, work);
                            } else if let Ok(request) = serde_json::from_slice(&frame.payload) {
                                session.run(sid, ask::serve(stream, request, origin, owner));
                            } else {
                                let work = express::serve(stream, frame.payload, origin, owner);
                                session.run(sid, work);
                            }
                        }
                        Opened::Refused => outbox.send(Frame::rst(sid)),
                        Opened::Known => {}
                    }
                }
                _ => {}
            }
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    let res = tokio::select! {
        res = reader => res,
        // The connection broke, or the device gave up on this carrier.
        _ = &mut writer_task => Err(anyhow!("carrier writer ended")),
    };

    // Streams stay in the session for the device's other carriers.
    drop(membership);
    // Cancel and join all in-flight Edge workers before returning so sockets, buffers, and
    // permits are reclaimed before the carrier connection permit is released.
    edge_forward.abort();
    edge_tasks.abort_all();
    while edge_tasks.join_next().await.is_some() {}
    writer_task.abort();
    if !writer_task.is_finished() {
        let _ = writer_task.await;
    }
    res
}

/// Reads the next frame. A `timeout` of zero waits forever.
async fn read_frame_within(rd: &mut (impl AsyncRead + Unpin), timeout: Duration) -> Result<Frame> {
    if timeout.is_zero() {
        return read_frame(rd).await;
    }
    tokio::time::timeout(timeout, read_frame(rd))
        .await
        .map_err(|_| anyhow!("carrier evicted: idle read timeout"))?
}
