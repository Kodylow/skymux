use anyhow::{anyhow, Result};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use rustls_pki_types::{pem::PemObject, CertificateDer};
use skymux_proto::{
    parse_server_name, read_frame, tune_tcp_stream, write_frame, EdgeRequest, EgressPolicy, Frame,
    FrameType, MAX_CHUNK_LEN, PROTO_MAGIC,
};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{lookup_host, TcpListener, TcpStream};
use tokio::sync::{mpsc, Mutex, RwLock};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

#[derive(Debug, Clone)]
pub struct RelayConfig {
    pub listen_addr: String,
    pub egress_policy: EgressPolicy,
    pub mss: Option<u32>,
    pub dns_cache_ttl_secs: u64,
    pub priority_scheduling: bool,
    pub max_streams_per_carrier: usize,
    pub edge_ca_cert: Option<PathBuf>,
    /// Blind zero-knowledge mode: hard-disables 1-RTT Edge TLS termination,
    /// suppresses all peer-IP / destination-host logs, and avoids DNS hostname caching.
    pub zero_knowledge: bool,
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
            edge_ca_cert: None,
            zero_knowledge: false,
        }
    }
}

fn build_edge_tls_config(extra_ca: Option<&PathBuf>) -> Result<Arc<ClientConfig>> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(path) = extra_ca {
        let data = std::fs::read(path)?;
        let mut rd = std::io::BufReader::new(data.as_slice());
        for cert in CertificateDer::pem_reader_iter(&mut rd) {
            roots.add(cert?)?;
        }
    }
    let cfg =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth();
    Ok(Arc::new(cfg))
}

type DnsCacheMap = HashMap<(String, u16), (Vec<SocketAddr>, Instant)>;

struct DnsCache {
    ttl: Duration,
    entries: RwLock<DnsCacheMap>,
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
            return Err(anyhow!(
                "DNS lookup returned no addresses for {host}:{port}"
            ));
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
    let edge_tls = build_edge_tls_config(config.edge_ca_cert.as_ref())?;
    let dns_cache = Arc::new(DnsCache::new(config.dns_cache_ttl_secs));
    let active_interactive = Arc::new(AtomicUsize::new(0));
    let config = Arc::new(config);

    info!(listen = %config.listen_addr, "skymux relay listening (mTLS 1.3 + 1-RTT Zstd edge)");

    loop {
        let (tcp, peer) = listener.accept().await?;
        let acceptor = acceptor.clone();
        let edge_tls = edge_tls.clone();
        let config = config.clone();
        let dns_cache = dns_cache.clone();
        let active_interactive = active_interactive.clone();

        tokio::spawn(async move {
            let tune = tune_tcp_stream(&tcp, config.mss);
            if !config.zero_knowledge {
                debug!(%peer, cc = %tune.congestion_control, mss = tune.mss_applied, "carrier TCP accepted");
            }
            match tokio::time::timeout(Duration::from_secs(12), acceptor.accept(tcp)).await {
                Ok(Ok(tls)) => {
                    if let Err(e) =
                        handle_carrier(tls, edge_tls, config.clone(), dns_cache, active_interactive)
                            .await
                    {
                        if !config.zero_knowledge {
                            debug!(%peer, error = %e, "carrier ended");
                        }
                    }
                }
                Ok(Err(e)) => {
                    if !config.zero_knowledge {
                        warn!(%peer, error = %e, "mTLS handshake rejected");
                    }
                }
                Err(_) => {
                    if !config.zero_knowledge {
                        warn!(%peer, "mTLS handshake timed out");
                    }
                }
            }
        });
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Run a WebSocket (`ws://` behind TLS edge proxy like Replit Reserved VM or Cloudflare) relay.
/// Plain HTTP `GET /health` or `GET /` returns 200 OK JSON for deployment health checks;
/// WebSocket upgrades require `Authorization: Bearer <auth_token>`.
pub async fn run_ws_relay(config: RelayConfig, auth_token: String) -> Result<()> {
    let listener = TcpListener::bind(&config.listen_addr).await?;
    let edge_tls = build_edge_tls_config(config.edge_ca_cert.as_ref())?;
    let config = Arc::new(config);
    let auth_token = Arc::new(auth_token);
    let dns_cache = Arc::new(DnsCache::new(config.dns_cache_ttl_secs));
    let active_interactive = Arc::new(AtomicUsize::new(0));
    info!(listen = %config.listen_addr, "SkyMux WebSocket relay listening");

    loop {
        let (mut tcp, peer) = listener.accept().await?;
        let edge_tls = edge_tls.clone();
        let config = config.clone();
        let auth_token = auth_token.clone();
        let dns_cache = dns_cache.clone();
        let active_interactive = active_interactive.clone();

        tokio::spawn(async move {
            let _ = tune_tcp_stream(&tcp, config.mss);
            let mut peek_buf = [0u8; 512];
            let Ok(Ok(n)) =
                tokio::time::timeout(Duration::from_secs(5), tcp.peek(&mut peek_buf)).await
            else {
                return;
            };
            let head = String::from_utf8_lossy(&peek_buf[..n]).to_ascii_lowercase();
            if !head.contains("upgrade: websocket") {
                let mut drain = [0u8; 1024];
                let _ = tcp.read(&mut drain).await;
                let body = format!(
                    "{{\"ok\":true,\"service\":\"skymux-ws-relay\",\"ws_path\":\"/mux\",\"zero_knowledge\":{}}}\n",
                    config.zero_knowledge
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = tcp.write_all(resp.as_bytes()).await;
                return;
            }

            let expected = format!("Bearer {}", auth_token);
            #[allow(clippy::result_large_err)]
            let auth_cb = move |req: &Request,
                                resp: Response|
                  -> std::result::Result<Response, ErrorResponse> {
                let provided = req
                    .headers()
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
                    Ok(resp)
                } else {
                    let mut err = ErrorResponse::new(Some("Unauthorized".to_string()));
                    *err.status_mut() = StatusCode::UNAUTHORIZED;
                    Err(err)
                }
            };
            let ws_res = tokio::time::timeout(
                Duration::from_secs(12),
                tokio_tungstenite::accept_hdr_async(tcp, auth_cb),
            )
            .await;

            match ws_res {
                Ok(Ok(ws)) => {
                    let (mut ws_tx, mut ws_rx) = ws.split();
                    let (relay_io, bridge_io) = tokio::io::duplex(512 * 1024);
                    let (mut b_rd, mut b_wr) = tokio::io::split(bridge_io);
                    let pump_out = tokio::spawn(async move {
                        let mut buf = vec![0u8; 64 * 1024];
                        while let Ok(n) = b_rd.read(&mut buf).await {
                            if n == 0 {
                                let _ = ws_tx.send(Message::Close(None)).await;
                                break;
                            }
                            if ws_tx
                                .send(Message::Binary(buf[..n].to_vec()))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    });
                    let pump_in = tokio::spawn(async move {
                        while let Some(Ok(msg)) = ws_rx.next().await {
                            match msg {
                                Message::Binary(data) => {
                                    if b_wr.write_all(&data).await.is_err() {
                                        break;
                                    }
                                }
                                Message::Close(_) => break,
                                _ => {}
                            }
                        }
                        let _ = b_wr.shutdown().await;
                    });

                    if let Err(e) = handle_carrier(
                        relay_io,
                        edge_tls,
                        config.clone(),
                        dns_cache,
                        active_interactive,
                    )
                    .await
                    {
                        if !config.zero_knowledge {
                            debug!(%peer, error = %e, "ws carrier ended");
                        }
                    }
                    pump_out.abort();
                    pump_in.abort();
                }
                Ok(Err(e)) => {
                    if !config.zero_knowledge {
                        warn!(%peer, error = %e, "ws carrier rejected");
                    }
                }
                Err(_) => {
                    if !config.zero_knowledge {
                        warn!(%peer, "ws handshake timed out");
                    }
                }
            }
        });
    }
}

async fn handle_carrier<S>(
    stream: S,
    edge_tls: Arc<ClientConfig>,
    config: Arc<RelayConfig>,
    dns_cache: Arc<DnsCache>,
    active_interactive: Arc<AtomicUsize>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (rd, wr) = tokio::io::split(stream);
    let mut rd = tokio::io::BufReader::with_capacity(256 * 1024, rd);
    let mut wr = tokio::io::BufWriter::with_capacity(256 * 1024, wr);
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
            while coalesced < 32 {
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
                            let _ = hi_tx
                                .send(Frame::new(FrameType::Rst, sid, Bytes::new()))
                                .await;
                            continue;
                        }
                    };
                    let mut map = streams.lock().await;
                    if map.len() >= config.max_streams_per_carrier {
                        drop(map);
                        let _ = hi_tx
                            .send(Frame::new(FrameType::Rst, sid, Bytes::new()))
                            .await;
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
                        run_target_stream(
                            sid, host, port, up_rx, cfg, dns, hi, lo, map_ref, inter_ref,
                        )
                        .await;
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
                FrameType::EdgeReq => {
                    let sid = frame.stream_id;
                    if config.zero_knowledge {
                        let _ = hi_tx
                            .send(Frame::new(FrameType::Rst, sid, Bytes::new()))
                            .await;
                        continue;
                    }
                    let payload = frame.payload;
                    let cfg = config.clone();
                    let dns = dns_cache.clone();
                    let etls = edge_tls.clone();
                    let hi = hi_tx.clone();
                    tokio::spawn(async move {
                        run_edge_request(sid, payload, cfg, dns, etls, hi).await;
                    });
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

fn parse_edge_url(url: &str) -> Result<(bool, String, u16, String)> {
    let (https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(anyhow!("unsupported URL scheme in edge request"));
    };
    let (hostport, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_string()),
        None => (rest, "/".to_string()),
    };
    let default_port = if https { 443 } else { 80 };
    let (host, port) = if let Some(after_bracket) = hostport.strip_prefix('[') {
        let end = after_bracket
            .find(']')
            .ok_or_else(|| anyhow!("invalid IPv6 host in edge request"))?;
        let host = after_bracket[..end].to_string();
        let rem = &after_bracket[end + 1..];
        let port = if let Some(p) = rem.strip_prefix(':') {
            p.parse::<u16>()
                .map_err(|_| anyhow!("invalid port in edge request"))?
        } else {
            default_port
        };
        (host, port)
    } else if let Some((h, p)) = hostport.rsplit_once(':') {
        if let Ok(port) = p.parse::<u16>() {
            (h.to_string(), port)
        } else {
            (hostport.to_string(), default_port)
        }
    } else {
        (hostport.to_string(), default_port)
    };
    Ok((https, host, port, path))
}

async fn run_edge_request(
    sid: u32,
    payload: Bytes,
    config: Arc<RelayConfig>,
    dns_cache: Arc<DnsCache>,
    edge_tls: Arc<ClientConfig>,
    hi_tx: mpsc::Sender<Frame>,
) {
    let send_err = |status: u16, msg: &str| {
        let body = format!(
            "HTTP/1.1 {status} Error\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{msg}",
            msg.len()
        );
        Frame::new(FrameType::EdgeResp, sid, Bytes::from(body))
    };

    let req: EdgeRequest = match serde_json::from_slice(&payload) {
        Ok(r) => r,
        Err(e) => {
            let _ = hi_tx
                .send(send_err(400, &format!("bad edge request: {e}")))
                .await;
            return;
        }
    };
    let (https, host, port, path) = match parse_edge_url(&req.url) {
        Ok(v) => v,
        Err(e) => {
            let _ = hi_tx.send(send_err(400, &e.to_string())).await;
            return;
        }
    };
    let addrs = match dns_cache.resolve(&host, port).await {
        Ok(a) => a,
        Err(e) => {
            let _ = hi_tx.send(send_err(502, &format!("DNS failed: {e}"))).await;
            return;
        }
    };
    let mut allowed_addr = None;
    for a in &addrs {
        if config.egress_policy.check_addr(*a).is_ok() {
            allowed_addr = Some(*a);
            break;
        }
    }
    let Some(target_addr) = allowed_addr else {
        let _ = hi_tx
            .send(send_err(403, "blocked by relay SSRF egress policy"))
            .await;
        return;
    };

    let tcp =
        match tokio::time::timeout(Duration::from_secs(8), TcpStream::connect(target_addr)).await {
            Ok(Ok(s)) => s,
            _ => {
                let _ = hi_tx.send(send_err(502, "origin connect failed")).await;
                return;
            }
        };
    let _ = tcp.set_nodelay(true);

    // Build HTTP/1.1 request to origin on ground fiber.
    // Preserve an explicit X-SkyMux-Origin-Host override (used when the client pins a validated
    // destination IP to prevent DNS rebinding) without forwarding the internal header to origin.
    let origin_host_header = req
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("x-skymux-origin-host"))
        .map(|(_, v)| v.trim())
        .filter(|v| !v.is_empty() && !v.bytes().any(|b| b <= 0x20 || b == 0x7f))
        .map(str::to_string)
        .unwrap_or_else(|| {
            if host.contains(':') {
                format!("[{host}]")
            } else {
                host.clone()
            }
        });
    let mut raw_req = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n",
        req.method, path, origin_host_header
    );
    for (k, v) in &req.headers {
        let lk = k.to_ascii_lowercase();
        if lk != "host"
            && lk != "x-skymux-origin-host"
            && lk != "connection"
            && lk != "proxy-connection"
            && lk != "accept-encoding"
        {
            raw_req.push_str(&format!("{k}: {v}\r\n"));
        }
    }
    if !req.body.is_empty() {
        raw_req.push_str(&format!("Content-Length: {}\r\n", req.body.len()));
    }
    raw_req.push_str("\r\n");
    let mut req_bytes = raw_req.into_bytes();
    req_bytes.extend_from_slice(&req.body);

    let mut resp_bytes = Vec::with_capacity(16 * 1024);
    let fetch_res: Result<()> = if https {
        let sn = match parse_server_name(&host) {
            Ok(s) => s,
            Err(e) => {
                let _ = hi_tx.send(send_err(400, &e.to_string())).await;
                return;
            }
        };
        let connector = TlsConnector::from(edge_tls);
        match tokio::time::timeout(Duration::from_secs(8), connector.connect(sn, tcp)).await {
            Ok(Ok(mut tls)) => {
                if tls.write_all(&req_bytes).await.is_ok() {
                    let _ = tls.flush().await;
                    let _ = tokio::time::timeout(
                        Duration::from_secs(10),
                        tls.read_to_end(&mut resp_bytes),
                    )
                    .await;
                    Ok(())
                } else {
                    Err(anyhow!("origin TLS write failed"))
                }
            }
            _ => Err(anyhow!("origin TLS handshake failed")),
        }
    } else {
        let mut tcp = tcp;
        if tcp.write_all(&req_bytes).await.is_ok() {
            let _ = tcp.flush().await;
            let _ = tokio::time::timeout(Duration::from_secs(10), tcp.read_to_end(&mut resp_bytes))
                .await;
            Ok(())
        } else {
            Err(anyhow!("origin TCP write failed"))
        }
    };

    if let Err(e) = fetch_res {
        let _ = hi_tx.send(send_err(502, &e.to_string())).await;
        return;
    }

    // Wire-speed Zstd compression over the satellite pipe when payload shrinks!
    let frame = if resp_bytes.len() >= 256 {
        match zstd::bulk::compress(&resp_bytes, 3) {
            Ok(compressed) if compressed.len() + 16 < resp_bytes.len() => {
                Frame::new(FrameType::EdgeRespZstd, sid, Bytes::from(compressed))
            }
            _ => Frame::new(FrameType::EdgeResp, sid, Bytes::from(resp_bytes)),
        }
    } else {
        Frame::new(FrameType::EdgeResp, sid, Bytes::from(resp_bytes))
    };
    let _ = hi_tx.send(frame).await;
}

struct InteractiveGuard {
    counter: Arc<AtomicUsize>,
    active: bool,
}

impl InteractiveGuard {
    fn new(counter: Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        Self {
            counter,
            active: true,
        }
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

#[allow(clippy::too_many_arguments)]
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
    let addrs =
        match tokio::time::timeout(Duration::from_secs(6), dns_cache.resolve(&host, port)).await {
            Ok(Ok(a)) => a,
            _ => {
                streams.lock().await.remove(&sid);
                let _ = hi_tx
                    .send(Frame::new(FrameType::Rst, sid, Bytes::new()))
                    .await;
                return;
            }
        };

    // Enforce egress policy on every resolved address before dialing
    let allowed_addr = addrs
        .into_iter()
        .find(|a| config.egress_policy.check_addr(*a).is_ok());
    let Some(target_addr) = allowed_addr else {
        if !config.zero_knowledge {
            warn!(%host, port, "destination blocked by egress policy");
        }
        streams.lock().await.remove(&sid);
        let _ = hi_tx
            .send(Frame::new(FrameType::Rst, sid, Bytes::new()))
            .await;
        return;
    };

    let target =
        match tokio::time::timeout(Duration::from_secs(8), TcpStream::connect(target_addr)).await {
            Ok(Ok(s)) => s,
            _ => {
                streams.lock().await.remove(&sid);
                let _ = hi_tx
                    .send(Frame::new(FrameType::Rst, sid, Bytes::new()))
                    .await;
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
                let _ = fin_tx
                    .send(Frame::new(FrameType::Fin, sid, Bytes::new()))
                    .await;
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
                let _ = hi_tx
                    .send(Frame::new(FrameType::Rst, sid, Bytes::new()))
                    .await;
                break;
            }
        }
    }

    c2t.abort();
    streams.lock().await.remove(&sid);
}
