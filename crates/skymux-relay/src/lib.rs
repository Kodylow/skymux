use anyhow::{anyhow, Result};
use bytes::Bytes;
use rustls::ServerConfig;
use skymux_proto::{
    read_frame, tune_tcp_stream, write_frame, EgressPolicy, Frame, FrameType, MAX_CHUNK_LEN,
    PROTO_MAGIC,
};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{lookup_host, TcpListener, TcpStream};
use tokio::sync::{mpsc, Mutex, RwLock};
use tokio_rustls::TlsAcceptor;
use tracing::{debug, info, warn};

#[derive(Debug, Clone)]
pub struct RelayConfig {
    pub listen_addr: String,
    pub egress_policy: EgressPolicy,
    pub mss: Option<u32>,
    pub dns_cache_ttl_secs: u64,
    pub priority_scheduling: bool,
    pub max_streams_per_carrier: usize,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            listen_addr: "0.0.0.0:8444".to_string(),
            egress_policy: EgressPolicy::default(),
            mss: Some(1280),
            dns_cache_ttl_secs: 60,
            priority_scheduling: true,
            max_streams_per_carrier: 256,
        }
    }
}

struct DnsCache {
    ttl: Duration,
    entries: RwLock<HashMap<(String, u16), (Vec<SocketAddr>, Instant)>>,
}

impl DnsCache {
    fn new(ttl_secs: u64) -> Self {
        Self {
            ttl: Duration::from_secs(ttl_secs),
            entries: RwLock::new(HashMap::new()),
        }
    }

    async fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>> {
        let key = (host.to_string(), port);
        if self.ttl > Duration::ZERO {
            if let Some((addrs, exp)) = self.entries.read().await.get(&key) {
                if Instant::now() < *exp {
                    return Ok(addrs.clone());
                }
            }
        }
        let addrs: Vec<SocketAddr> = lookup_host((host, port)).await?.collect();
        if addrs.is_empty() {
            return Err(anyhow!("DNS lookup returned no addresses for {host}:{port}"));
        }
        if self.ttl > Duration::ZERO {
            self.entries
                .write()
                .await
                .insert(key, (addrs.clone(), Instant::now() + self.ttl));
        }
        Ok(addrs)
    }
}

enum UpstreamMsg {
    Data(Bytes),
    Fin,
}

pub async fn run_relay(config: RelayConfig, tls_config: Arc<ServerConfig>) -> Result<()> {
    let listener = TcpListener::bind(&config.listen_addr).await?;
    let acceptor = TlsAcceptor::from(tls_config);
    let dns_cache = Arc::new(DnsCache::new(config.dns_cache_ttl_secs));
    let active_interactive = Arc::new(AtomicUsize::new(0));
    let config = Arc::new(config);

    info!(listen = %config.listen_addr, "skymux relay listening (mTLS 1.3)");

    loop {
        let (tcp, peer) = listener.accept().await?;
        let acceptor = acceptor.clone();
        let config = config.clone();
        let dns_cache = dns_cache.clone();
        let active_interactive = active_interactive.clone();

        tokio::spawn(async move {
            let tune = tune_tcp_stream(&tcp, config.mss);
            debug!(%peer, cc = %tune.congestion_control, mss = tune.mss_applied, "carrier TCP accepted");
            match tokio::time::timeout(Duration::from_secs(12), acceptor.accept(tcp)).await {
                Ok(Ok(tls)) => {
                    if let Err(e) = handle_carrier(tls, config, dns_cache, active_interactive).await {
                        debug!(%peer, error = %e, "carrier ended");
                    }
                }
                Ok(Err(e)) => {
                    warn!(%peer, error = %e, "mTLS handshake rejected");
                }
                Err(_) => {
                    warn!(%peer, "mTLS handshake timed out");
                }
            }
        });
    }
}

async fn handle_carrier(
    tls: tokio_rustls::server::TlsStream<TcpStream>,
    config: Arc<RelayConfig>,
    dns_cache: Arc<DnsCache>,
    active_interactive: Arc<AtomicUsize>,
) -> Result<()> {
    let (mut rd, mut wr) = tokio::io::split(tls);
    let mut magic = [0u8; 4];
    tokio::time::timeout(Duration::from_secs(10), rd.read_exact(&mut magic)).await??;
    if &magic != PROTO_MAGIC {
        return Err(anyhow!("invalid protocol magic"));
    }

    let (hi_tx, mut hi_rx) = mpsc::channel::<Frame>(256);
    let (lo_tx, mut lo_rx) = mpsc::channel::<Frame>(256);
    let prio = config.priority_scheduling;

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
            if write_frame(&mut wr, &frame).await.is_err() {
                break;
            }
            let mut coalesced = 0;
            while coalesced < 8 {
                let next = if prio {
                    hi_rx.try_recv().ok().or_else(|| lo_rx.try_recv().ok())
                } else {
                    lo_rx.try_recv().ok().or_else(|| hi_rx.try_recv().ok())
                };
                match next {
                    Some(nf) => {
                        if write_frame(&mut wr, &nf).await.is_err() {
                            return;
                        }
                        coalesced += 1;
                    }
                    None => break,
                }
            }
            if wr.flush().await.is_err() {
                break;
            }
        }
    });

    let streams: Arc<Mutex<HashMap<u32, mpsc::Sender<UpstreamMsg>>>> =
        Arc::new(Mutex::new(HashMap::new()));

    let res = async {
        loop {
            let frame = read_frame(&mut rd).await?;
            match frame.frame_type {
                FrameType::Ping => {
                    let _ = hi_tx.send(Frame::pong(frame.payload)).await;
                }
                FrameType::Open => {
                    let sid = frame.stream_id;
                    let (host, port) = match Frame::parse_open(&frame.payload) {
                        Ok(hp) => hp,
                        Err(_) => {
                            let _ = hi_tx.send(Frame::new(FrameType::Rst, sid, Bytes::new())).await;
                            continue;
                        }
                    };
                    let mut map = streams.lock().await;
                    if map.len() >= config.max_streams_per_carrier {
                        drop(map);
                        let _ = hi_tx.send(Frame::new(FrameType::Rst, sid, Bytes::new())).await;
                        continue;
                    }
                    // Pre-register bounded channel synchronously so pipelined 0-RTT ClientHello frames queue safely
                    let (up_tx, up_rx) = mpsc::channel::<UpstreamMsg>(64);
                    map.insert(sid, up_tx);
                    drop(map);

                    let cfg = config.clone();
                    let dns = dns_cache.clone();
                    let hi = hi_tx.clone();
                    let lo = lo_tx.clone();
                    let map_ref = streams.clone();
                    let inter_ref = active_interactive.clone();

                    tokio::spawn(async move {
                        run_target_stream(sid, host, port, up_rx, cfg, dns, hi, lo, map_ref, inter_ref).await;
                    });
                }
                FrameType::Data => {
                    let tx = streams.lock().await.get(&frame.stream_id).cloned();
                    if let Some(tx) = tx {
                        let _ = tx.send(UpstreamMsg::Data(frame.payload)).await;
                    }
                }
                FrameType::Fin => {
                    let tx = streams.lock().await.get(&frame.stream_id).cloned();
                    if let Some(tx) = tx {
                        let _ = tx.send(UpstreamMsg::Fin).await;
                    }
                }
                FrameType::Rst => {
                    streams.lock().await.remove(&frame.stream_id);
                }
                _ => {}
            }
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    }
    .await;

    streams.lock().await.clear();
    writer_task.abort();
    res
}

struct InteractiveGuard {
    counter: Arc<AtomicUsize>,
    active: bool,
}

impl InteractiveGuard {
    fn new(counter: Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        Self { counter, active: true }
    }
    fn release(&mut self) {
        if self.active {
            self.active = false;
            self.counter.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

impl Drop for InteractiveGuard {
    fn drop(&mut self) {
        self.release();
    }
}

async fn run_target_stream(
    sid: u32,
    host: String,
    port: u16,
    mut up_rx: mpsc::Receiver<UpstreamMsg>,
    config: Arc<RelayConfig>,
    dns_cache: Arc<DnsCache>,
    hi_tx: mpsc::Sender<Frame>,
    lo_tx: mpsc::Sender<Frame>,
    streams: Arc<Mutex<HashMap<u32, mpsc::Sender<UpstreamMsg>>>>,
    active_interactive: Arc<AtomicUsize>,
) {
    let mut inter_guard = InteractiveGuard::new(active_interactive.clone());
    let addrs = match tokio::time::timeout(Duration::from_secs(6), dns_cache.resolve(&host, port)).await {
        Ok(Ok(a)) => a,
        _ => {
            streams.lock().await.remove(&sid);
            let _ = hi_tx.send(Frame::new(FrameType::Rst, sid, Bytes::new())).await;
            return;
        }
    };

    // Enforce egress policy on every resolved address before dialing
    let allowed_addr = addrs.into_iter().find(|a| config.egress_policy.check_addr(*a).is_ok());
    let Some(target_addr) = allowed_addr else {
        warn!(%host, port, "destination blocked by egress policy");
        streams.lock().await.remove(&sid);
        let _ = hi_tx.send(Frame::new(FrameType::Rst, sid, Bytes::new())).await;
        return;
    };

    let target = match tokio::time::timeout(Duration::from_secs(8), TcpStream::connect(target_addr)).await {
        Ok(Ok(s)) => s,
        _ => {
            streams.lock().await.remove(&sid);
            let _ = hi_tx.send(Frame::new(FrameType::Rst, sid, Bytes::new())).await;
            return;
        }
    };

    let _ = tune_tcp_stream(&target, None);
    if hi_tx
        .send(Frame::new(FrameType::OpenOk, sid, Bytes::new()))
        .await
        .is_err()
    {
        streams.lock().await.remove(&sid);
        return;
    }

    let (mut t_rd, mut t_wr) = target.into_split();

    let c2t = tokio::spawn(async move {
        while let Some(msg) = up_rx.recv().await {
            match msg {
                UpstreamMsg::Data(b) => {
                    if t_wr.write_all(&b).await.is_err() {
                        break;
                    }
                }
                UpstreamMsg::Fin => {
                    let _ = t_wr.shutdown().await;
                    break;
                }
            }
        }
    });

    // Pump target -> carrier with interactive-first priority on the first 16 KiB (ServerHello + HTTP headers)
    // and cross-carrier bulk yielding while interactive streams are active so bulk transfers do not
    // bloat the aircraft's shared per-seat downlink shaper.
    let mut buf = vec![0u8; MAX_CHUNK_LEN];
    let mut sent_bytes: usize = 0;
    let mut used_lo = false;
    loop {
        if config.priority_scheduling && sent_bytes >= 32768 {
            inter_guard.release();
            if active_interactive.load(Ordering::Relaxed) > 0 {
                tokio::time::sleep(Duration::from_millis(35)).await;
            }
        }
        match t_rd.read(&mut buf).await {
            Ok(0) => {
                let fin_tx = if config.priority_scheduling && !used_lo {
                    &hi_tx
                } else {
                    &lo_tx
                };
                let _ = fin_tx.send(Frame::new(FrameType::Fin, sid, Bytes::new())).await;
                break;
            }
            Ok(n) => {
                let frame = Frame::new(FrameType::Data, sid, Bytes::copy_from_slice(&buf[..n]));
                let use_hi = config.priority_scheduling && !used_lo && sent_bytes < 16384;
                if !use_hi {
                    used_lo = true;
                }
                let tx = if use_hi { &hi_tx } else { &lo_tx };
                sent_bytes += n;
                if tx.send(frame).await.is_err() {
                    break;
                }
            }
            Err(_) => {
                let _ = hi_tx.send(Frame::new(FrameType::Rst, sid, Bytes::new())).await;
                break;
            }
        }
    }

    c2t.abort();
    streams.lock().await.remove(&sid);
}
