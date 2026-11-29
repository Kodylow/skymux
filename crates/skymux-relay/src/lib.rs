use anyhow::{anyhow, Result};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use rustls_pki_types::{pem::PemObject, CertificateDer};
use skymux_proto::{
    parse_server_name, read_frame, tune_tcp_stream, write_frame, EdgeRequest, EgressPolicy, Frame,
    FrameType, MAX_CHUNK_LEN, MAX_FRAME_LEN, PROTO_MAGIC,
};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{lookup_host, TcpListener, TcpStream};
use tokio::sync::{mpsc, Mutex, RwLock, Semaphore};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

pub const DEFAULT_MAX_EDGE_RESPONSE_BYTES: usize = MAX_FRAME_LEN;
pub const DEFAULT_MAX_EDGE_REQUESTS_PER_CARRIER: usize = 64;
pub const DEFAULT_DNS_CACHE_MAX_ENTRIES: usize = 1024;
pub const DEFAULT_MAX_CONNECTIONS: usize = 256;
pub const DEFAULT_EDGE_REQUEST_TIMEOUT_SECS: u64 = 15;

#[derive(Debug, Clone)]
pub struct RelayConfig {
    pub listen_addr: String,
    pub egress_policy: EgressPolicy,
    pub mss: Option<u32>,
    pub dns_cache_ttl_secs: u64,
    pub dns_cache_max_entries: usize,
    pub priority_scheduling: bool,
    pub max_streams_per_carrier: usize,
    pub max_edge_requests_per_carrier: usize,
    pub max_edge_response_bytes: usize,
    pub edge_request_timeout_secs: u64,
    pub max_connections: usize,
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
            dns_cache_max_entries: DEFAULT_DNS_CACHE_MAX_ENTRIES,
            priority_scheduling: true,
            max_streams_per_carrier: 256,
            max_edge_requests_per_carrier: DEFAULT_MAX_EDGE_REQUESTS_PER_CARRIER,
            max_edge_response_bytes: DEFAULT_MAX_EDGE_RESPONSE_BYTES,
            edge_request_timeout_secs: DEFAULT_EDGE_REQUEST_TIMEOUT_SECS,
            max_connections: DEFAULT_MAX_CONNECTIONS,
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
    max_entries: usize,
    entries: RwLock<DnsCacheMap>,
}

impl DnsCache {
    fn new(ttl_secs: u64, max_entries: usize) -> Self {
        Self {
            ttl: Duration::from_secs(ttl_secs),
            max_entries,
            entries: RwLock::new(HashMap::new()),
        }
    }

    async fn insert(&self, key: (String, u16), addrs: Vec<SocketAddr>) {
        if self.ttl == Duration::ZERO || self.max_entries == 0 {
            return;
        }
        let now = Instant::now();
        let mut map = self.entries.write().await;
        if !map.contains_key(&key) && map.len() >= self.max_entries {
            map.retain(|_, (_, exp)| *exp > now);
            while map.len() >= self.max_entries {
                if let Some(oldest_key) = map
                    .iter()
                    .min_by_key(|(_, (_, exp))| *exp)
                    .map(|(k, _)| k.clone())
                {
                    map.remove(&oldest_key);
                } else {
                    break;
                }
            }
        }
        map.insert(key, (addrs, now + self.ttl));
    }

    async fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>> {
        let key = (host.to_string(), port);
        if self.ttl > Duration::ZERO && self.max_entries > 0 {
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
        self.insert(key, addrs.clone()).await;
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
    let dns_cache = Arc::new(DnsCache::new(
        config.dns_cache_ttl_secs,
        config.dns_cache_max_entries,
    ));
    let conn_sem = Arc::new(Semaphore::new(config.max_connections.max(1)));
    let active_interactive = Arc::new(AtomicUsize::new(0));
    let config = Arc::new(config);

    info!(listen = %config.listen_addr, "skymux relay listening (mTLS 1.3 + 1-RTT Zstd edge)");

    loop {
        let (tcp, peer) = listener.accept().await?;
        let Ok(conn_permit) = conn_sem.clone().try_acquire_owned() else {
            if !config.zero_knowledge {
                warn!(
                    %peer,
                    max_connections = config.max_connections,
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
        let active_interactive = active_interactive.clone();

        tokio::spawn(async move {
            let _conn_permit = conn_permit;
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
    let dns_cache = Arc::new(DnsCache::new(
        config.dns_cache_ttl_secs,
        config.dns_cache_max_entries,
    ));
    let conn_sem = Arc::new(Semaphore::new(config.max_connections.max(1)));
    let config = Arc::new(config);
    let auth_token = Arc::new(auth_token);
    let active_interactive = Arc::new(AtomicUsize::new(0));
    info!(listen = %config.listen_addr, "SkyMux WebSocket relay listening");

    loop {
        let (mut tcp, peer) = listener.accept().await?;
        let Ok(conn_permit) = conn_sem.clone().try_acquire_owned() else {
            if !config.zero_knowledge {
                warn!(
                    %peer,
                    max_connections = config.max_connections,
                    "ws carrier rejected: connection cap reached"
                );
            }
            drop(tcp);
            continue;
        };
        let edge_tls = edge_tls.clone();
        let config = config.clone();
        let auth_token = auth_token.clone();
        let dns_cache = dns_cache.clone();
        let active_interactive = active_interactive.clone();

        tokio::spawn(async move {
            let _conn_permit = conn_permit;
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
    let edge_sem = Arc::new(Semaphore::new(config.max_edge_requests_per_carrier.max(1)));
    let mut edge_tasks = tokio::task::JoinSet::new();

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
                    // Reap completed Edge workers so JoinSet never accumulates finished handles.
                    while edge_tasks.try_join_next().is_some() {}
                    let Ok(edge_permit) = edge_sem.clone().try_acquire_owned() else {
                        let _ = hi_tx
                            .send(edge_error_frame(
                                sid,
                                503,
                                "too many concurrent edge requests",
                            ))
                            .await;
                        continue;
                    };
                    let payload = frame.payload;
                    let cfg = config.clone();
                    let dns = dns_cache.clone();
                    let etls = edge_tls.clone();
                    let hi = hi_tx.clone();
                    edge_tasks.spawn(async move {
                        let _edge_permit = edge_permit;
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
    // Cancel and join all in-flight Edge workers before returning so their sockets,
    // buffers, and permits are reclaimed before the carrier connection permit is released.
    edge_tasks.abort_all();
    while edge_tasks.join_next().await.is_some() {}
    writer_task.abort();
    let _ = writer_task.await;
    res
}

fn edge_error_frame(sid: u32, status: u16, msg: &str) -> Frame {
    let body = format!(
        "HTTP/1.1 {status} Error\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{msg}",
        msg.len()
    );
    Frame::new(FrameType::EdgeResp, sid, Bytes::from(body))
}

fn is_http_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

fn is_valid_header_value(s: &str) -> bool {
    s.bytes().all(|b| b == b'\t' || (b >= 0x20 && b != 0x7f))
}

fn parse_edge_url(url: &str) -> Result<(bool, String, u16, String)> {
    if url.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(anyhow!(
            "invalid control or whitespace character in edge URL"
        ));
    }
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
    if hostport.is_empty() || hostport.contains('@') {
        return Err(anyhow!("invalid host authority in edge URL"));
    }
    let default_port = if https { 443 } else { 80 };
    let (host, port) = if hostport.starts_with('[') {
        if let Some(end) = hostport.find(']') {
            let h = &hostport[1..end];
            let tail = &hostport[end + 1..];
            if tail.is_empty() {
                (h.to_string(), default_port)
            } else if let Some(p_str) = tail.strip_prefix(':') {
                let port = p_str
                    .parse::<u16>()
                    .map_err(|_| anyhow!("invalid port in edge URL"))?;
                (h.to_string(), port)
            } else {
                return Err(anyhow!("malformed IPv6 host authority in edge URL"));
            }
        } else {
            return Err(anyhow!("unterminated IPv6 literal in edge URL"));
        }
    } else if let Some((h, p)) = hostport.rsplit_once(':') {
        let port = p
            .parse::<u16>()
            .map_err(|_| anyhow!("invalid port in edge URL"))?;
        (h.to_string(), port)
    } else {
        (hostport.to_string(), default_port)
    };
    if host.is_empty()
        || host.len() > 255
        || host
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || matches!(b, b'/' | b'\\' | b'?' | b'#' | b'@'))
    {
        return Err(anyhow!("invalid host in edge URL"));
    }
    if !path.starts_with('/') || path.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(anyhow!("invalid path in edge URL"));
    }
    Ok((https, host, port, path))
}

fn build_edge_http_request(req: &EdgeRequest) -> Result<(bool, String, u16, Vec<u8>)> {
    if req.method.len() > 32 || !is_http_token(&req.method) {
        return Err(anyhow!("invalid HTTP method in edge request"));
    }
    let (https, host, port, path) = parse_edge_url(&req.url)?;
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
        if !is_http_token(k) {
            return Err(anyhow!("invalid HTTP header name in edge request"));
        }
        if !is_valid_header_value(v) {
            return Err(anyhow!("invalid HTTP header value in edge request"));
        }
        let lk = k.to_ascii_lowercase();
        if matches!(
            lk.as_str(),
            "host"
                | "x-skymux-origin-host"
                | "connection"
                | "proxy-connection"
                | "accept-encoding"
                | "content-length"
                | "transfer-encoding"
                | "te"
                | "trailer"
                | "upgrade"
                | "keep-alive"
        ) {
            continue;
        }
        raw_req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !req.body.is_empty() {
        raw_req.push_str(&format!("Content-Length: {}\r\n", req.body.len()));
    }
    raw_req.push_str("\r\n");
    let mut req_bytes = raw_req.into_bytes();
    req_bytes.extend_from_slice(&req.body);
    Ok((https, host, port, req_bytes))
}

/// Every resolved IP address for a target host must satisfy the egress policy.
fn select_allowed_addr(addrs: &[SocketAddr], policy: &EgressPolicy) -> Result<SocketAddr> {
    if addrs.is_empty() {
        return Err(anyhow!("no resolved addresses"));
    }
    for addr in addrs {
        policy.check_addr(*addr)?;
    }
    Ok(addrs[0])
}

async fn read_bounded<R: AsyncRead + Unpin>(reader: &mut R, max_bytes: usize) -> Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(max_bytes.min(16 * 1024));
    let limit = (max_bytes as u64).saturating_add(1);
    reader.take(limit).read_to_end(&mut buf).await?;
    if buf.len() > max_bytes {
        return Err(anyhow!(
            "origin response exceeded maximum allowed size of {max_bytes} bytes"
        ));
    }
    Ok(buf)
}

async fn run_edge_request(
    sid: u32,
    payload: Bytes,
    config: Arc<RelayConfig>,
    dns_cache: Arc<DnsCache>,
    edge_tls: Arc<ClientConfig>,
    hi_tx: mpsc::Sender<Frame>,
) {
    let deadline = Duration::from_secs(config.edge_request_timeout_secs.max(1));
    if tokio::time::timeout(
        deadline,
        run_edge_request_inner(sid, payload, config, dns_cache, edge_tls, hi_tx.clone()),
    )
    .await
    .is_err()
    {
        let _ = hi_tx.try_send(edge_error_frame(sid, 504, "edge request timed out"));
    }
}

async fn run_edge_request_inner(
    sid: u32,
    payload: Bytes,
    config: Arc<RelayConfig>,
    dns_cache: Arc<DnsCache>,
    edge_tls: Arc<ClientConfig>,
    hi_tx: mpsc::Sender<Frame>,
) {
    let req: EdgeRequest = match serde_json::from_slice(&payload) {
        Ok(r) => r,
        Err(e) => {
            let _ = hi_tx
                .send(edge_error_frame(
                    sid,
                    400,
                    &format!("bad edge request: {e}"),
                ))
                .await;
            return;
        }
    };
    let (https, host, port, req_bytes) = match build_edge_http_request(&req) {
        Ok(v) => v,
        Err(e) => {
            let _ = hi_tx.send(edge_error_frame(sid, 400, &e.to_string())).await;
            return;
        }
    };
    let addrs =
        match tokio::time::timeout(Duration::from_secs(6), dns_cache.resolve(&host, port)).await {
            Ok(Ok(a)) => a,
            Ok(Err(e)) => {
                let _ = hi_tx
                    .send(edge_error_frame(sid, 502, &format!("DNS failed: {e}")))
                    .await;
                return;
            }
            Err(_) => {
                let _ = hi_tx
                    .send(edge_error_frame(sid, 504, "DNS lookup timed out"))
                    .await;
                return;
            }
        };
    let target_addr = match select_allowed_addr(&addrs, &config.egress_policy) {
        Ok(addr) => addr,
        Err(_) => {
            let _ = hi_tx
                .send(edge_error_frame(
                    sid,
                    403,
                    "blocked by relay SSRF egress policy",
                ))
                .await;
            return;
        }
    };

    let tcp =
        match tokio::time::timeout(Duration::from_secs(8), TcpStream::connect(target_addr)).await {
            Ok(Ok(s)) => s,
            _ => {
                let _ = hi_tx
                    .send(edge_error_frame(sid, 502, "origin connect failed"))
                    .await;
                return;
            }
        };
    let _ = tcp.set_nodelay(true);

    let max_resp = config.max_edge_response_bytes.max(1);
    let fetch_res: Result<Vec<u8>> = if https {
        let sn = match parse_server_name(&host) {
            Ok(s) => s,
            Err(e) => {
                let _ = hi_tx.send(edge_error_frame(sid, 400, &e.to_string())).await;
                return;
            }
        };
        let connector = TlsConnector::from(edge_tls);
        match tokio::time::timeout(Duration::from_secs(8), connector.connect(sn, tcp)).await {
            Ok(Ok(mut tls)) => {
                let write_res = tokio::time::timeout(Duration::from_secs(8), async {
                    tls.write_all(&req_bytes).await?;
                    tls.flush().await
                })
                .await;
                match write_res {
                    Ok(Ok(())) => match tokio::time::timeout(
                        Duration::from_secs(10),
                        read_bounded(&mut tls, max_resp),
                    )
                    .await
                    {
                        Ok(res) => res,
                        Err(_) => Err(anyhow!("origin TLS read timed out")),
                    },
                    Ok(Err(_)) => Err(anyhow!("origin TLS write failed")),
                    Err(_) => Err(anyhow!("origin TLS write timed out")),
                }
            }
            _ => Err(anyhow!("origin TLS handshake failed")),
        }
    } else {
        let mut tcp = tcp;
        let write_res = tokio::time::timeout(Duration::from_secs(8), async {
            tcp.write_all(&req_bytes).await?;
            tcp.flush().await
        })
        .await;
        match write_res {
            Ok(Ok(())) => match tokio::time::timeout(
                Duration::from_secs(10),
                read_bounded(&mut tcp, max_resp),
            )
            .await
            {
                Ok(res) => res,
                Err(_) => Err(anyhow!("origin TCP read timed out")),
            },
            Ok(Err(_)) => Err(anyhow!("origin TCP write failed")),
            Err(_) => Err(anyhow!("origin TCP write timed out")),
        }
    };

    let resp_bytes = match fetch_res {
        Ok(b) => b,
        Err(e) => {
            let _ = hi_tx.send(edge_error_frame(sid, 502, &e.to_string())).await;
            return;
        }
    };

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
    let target_addr = match select_allowed_addr(&addrs, &config.egress_policy) {
        Ok(addr) => addr,
        Err(_) => {
            if !config.zero_knowledge {
                warn!(%host, port, "destination blocked by egress policy");
            }
            streams.lock().await.remove(&sid);
            let _ = hi_tx
                .send(Frame::new(FrameType::Rst, sid, Bytes::new()))
                .await;
            return;
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edge_request_rejects_crlf_and_control_chars_and_strips_framing_headers() {
        // Valid request with caller-supplied framing headers stripped
        let valid = EdgeRequest {
            method: "POST".to_string(),
            url: "http://example.com/submit?a=1".to_string(),
            headers: vec![
                ("X-Custom".to_string(), "ok-value".to_string()),
                ("Transfer-Encoding".to_string(), "chunked".to_string()),
                ("Content-Length".to_string(), "99999".to_string()),
                ("Host".to_string(), "evil.example".to_string()),
                ("Connection".to_string(), "keep-alive".to_string()),
            ],
            body: b"hello".to_vec(),
        };
        let (https, host, port, raw) = build_edge_http_request(&valid).unwrap();
        assert!(!https);
        assert_eq!(host, "example.com");
        assert_eq!(port, 80);
        let raw_str = String::from_utf8(raw).unwrap();
        assert!(raw_str.starts_with("POST /submit?a=1 HTTP/1.1\r\nHost: example.com\r\n"));
        assert!(raw_str.contains("X-Custom: ok-value\r\n"));
        assert!(raw_str.contains("Content-Length: 5\r\n"));
        assert!(!raw_str.contains("99999"));
        assert!(!raw_str.to_ascii_lowercase().contains("transfer-encoding"));
        assert!(!raw_str.contains("evil.example"));

        // CRLF in method
        let bad_method = EdgeRequest {
            method: "GET /admin HTTP/1.1\r\nX-Injected: 1".to_string(),
            url: "http://example.com/".to_string(),
            headers: vec![],
            body: vec![],
        };
        assert!(build_edge_http_request(&bad_method).is_err());

        // CRLF / space in path
        let bad_path = EdgeRequest {
            method: "GET".to_string(),
            url: "http://example.com/ok\r\nX-Smuggle: yes".to_string(),
            headers: vec![],
            body: vec![],
        };
        assert!(build_edge_http_request(&bad_path).is_err());

        // CRLF in host
        let bad_host = EdgeRequest {
            method: "GET".to_string(),
            url: "http://example.com\r\nX-Host: bad/path".to_string(),
            headers: vec![],
            body: vec![],
        };
        assert!(build_edge_http_request(&bad_host).is_err());

        // CRLF in header name
        let bad_hdr_name = EdgeRequest {
            method: "GET".to_string(),
            url: "http://example.com/".to_string(),
            headers: vec![("X-Bad\r\nInjected".to_string(), "v".to_string())],
            body: vec![],
        };
        assert!(build_edge_http_request(&bad_hdr_name).is_err());

        // CRLF / NUL in header value
        let bad_hdr_val = EdgeRequest {
            method: "GET".to_string(),
            url: "http://example.com/".to_string(),
            headers: vec![(
                "X-Test".to_string(),
                "ok\r\nTransfer-Encoding: chunked".to_string(),
            )],
            body: vec![],
        };
        assert!(build_edge_http_request(&bad_hdr_val).is_err());

        let nul_hdr_val = EdgeRequest {
            method: "GET".to_string(),
            url: "http://example.com/".to_string(),
            headers: vec![("X-Test".to_string(), "ok\0bad".to_string())],
            body: vec![],
        };
        assert!(build_edge_http_request(&nul_hdr_val).is_err());
    }

    #[test]
    fn select_allowed_addr_blocks_mixed_dns_and_special_ranges() {
        let policy = EgressPolicy::default();

        // All public -> allowed
        let public = vec![
            "93.184.216.34:443".parse().unwrap(),
            "1.1.1.1:443".parse().unwrap(),
        ];
        assert_eq!(
            select_allowed_addr(&public, &policy).unwrap(),
            "93.184.216.34:443".parse().unwrap()
        );

        // Mixed public + loopback -> blocked
        let mixed_loopback = vec![
            "93.184.216.34:443".parse().unwrap(),
            "127.0.0.1:443".parse().unwrap(),
        ];
        assert!(select_allowed_addr(&mixed_loopback, &policy).is_err());

        // Mixed public + metadata -> blocked
        let mixed_metadata = vec![
            "1.1.1.1:80".parse().unwrap(),
            "169.254.169.254:80".parse().unwrap(),
        ];
        assert!(select_allowed_addr(&mixed_metadata, &policy).is_err());

        // Mixed public + NAT64 -> blocked
        let mixed_nat64 = vec![
            "1.1.1.1:443".parse().unwrap(),
            "[64:ff9b::10.0.0.1]:443".parse().unwrap(),
        ];
        assert!(select_allowed_addr(&mixed_nat64, &policy).is_err());

        // Mixed public + benchmark range -> blocked
        let mixed_bench = vec![
            "1.1.1.1:443".parse().unwrap(),
            "198.18.0.1:443".parse().unwrap(),
        ];
        assert!(select_allowed_addr(&mixed_bench, &policy).is_err());
    }

    #[tokio::test]
    async fn dns_cache_enforces_max_entries_with_eviction() {
        let cache = DnsCache::new(60, 2);
        let addr: SocketAddr = "93.184.216.34:443".parse().unwrap();
        cache
            .insert(("a.example".to_string(), 443), vec![addr])
            .await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        cache
            .insert(("b.example".to_string(), 443), vec![addr])
            .await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        cache
            .insert(("c.example".to_string(), 443), vec![addr])
            .await;

        let map = cache.entries.read().await;
        assert_eq!(map.len(), 2);
        assert!(
            !map.contains_key(&("a.example".to_string(), 443)),
            "earliest-expiring entry should be evicted"
        );
        assert!(map.contains_key(&("b.example".to_string(), 443)));
        assert!(map.contains_key(&("c.example".to_string(), 443)));
    }

    #[tokio::test]
    async fn read_bounded_rejects_oversized_responses() {
        let exact = vec![b'x'; 128];
        let mut cur = std::io::Cursor::new(exact.clone());
        let got = read_bounded(&mut cur, 128).await.unwrap();
        assert_eq!(got.len(), 128);

        let oversized = vec![b'y'; 129];
        let mut cur_big = std::io::Cursor::new(oversized);
        assert!(read_bounded(&mut cur_big, 128).await.is_err());
    }

    #[tokio::test]
    async fn edge_request_caps_oversized_origin_response_and_rejects_smuggling() {
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin.local_addr().unwrap();
        let origin_hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = origin_hits.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = origin.accept().await {
                hits_bg.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let body = vec![b'A'; 4096];
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                    let _ = sock.shutdown().await;
                });
            }
        });

        let cfg = Arc::new(RelayConfig {
            egress_policy: EgressPolicy {
                allow_loopback: true,
                allow_private: false,
                allowed_ports: None,
            },
            max_edge_response_bytes: 512,
            ..RelayConfig::default()
        });
        let dns = Arc::new(DnsCache::new(60, 16));
        let edge_tls = build_edge_tls_config(None).unwrap();

        // 1) Smuggled CRLF header must be rejected with 400 before touching origin
        let (hi_tx, mut hi_rx) = mpsc::channel(8);
        let bad_req = EdgeRequest {
            method: "GET".to_string(),
            url: format!("http://{origin_addr}/test"),
            headers: vec![("X-Evil".to_string(), "1\r\nX-Injected: 2".to_string())],
            body: vec![],
        };
        run_edge_request(
            1,
            Bytes::from(serde_json::to_vec(&bad_req).unwrap()),
            cfg.clone(),
            dns.clone(),
            edge_tls.clone(),
            hi_tx.clone(),
        )
        .await;
        let f1 = hi_rx.recv().await.unwrap();
        assert_eq!(f1.frame_type, FrameType::EdgeResp);
        assert!(String::from_utf8_lossy(&f1.payload).starts_with("HTTP/1.1 400 "));
        assert_eq!(origin_hits.load(Ordering::Relaxed), 0);

        // 2) Oversized origin response must be capped and return 502
        let ok_req = EdgeRequest {
            method: "GET".to_string(),
            url: format!("http://{origin_addr}/big"),
            headers: vec![],
            body: vec![],
        };
        run_edge_request(
            2,
            Bytes::from(serde_json::to_vec(&ok_req).unwrap()),
            cfg,
            dns,
            edge_tls,
            hi_tx,
        )
        .await;
        let f2 = hi_rx.recv().await.unwrap();
        assert_eq!(f2.frame_type, FrameType::EdgeResp);
        let resp_str = String::from_utf8_lossy(&f2.payload);
        assert!(resp_str.starts_with("HTTP/1.1 502 "), "got: {resp_str}");
        assert!(resp_str.contains("exceeded maximum allowed size"));
    }

    #[tokio::test]
    async fn carrier_enforces_per_carrier_edge_concurrency_limit() {
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = origin.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                        .await;
                    let _ = sock.shutdown().await;
                });
            }
        });

        let (mut client_io, server_io) = tokio::io::duplex(64 * 1024);
        let cfg = Arc::new(RelayConfig {
            egress_policy: EgressPolicy {
                allow_loopback: true,
                allow_private: false,
                allowed_ports: None,
            },
            max_edge_requests_per_carrier: 1,
            ..RelayConfig::default()
        });
        let dns = Arc::new(DnsCache::new(60, 16));
        let edge_tls = build_edge_tls_config(None).unwrap();
        let active_interactive = Arc::new(AtomicUsize::new(0));

        let carrier_task = tokio::spawn(async move {
            let _ = handle_carrier(server_io, edge_tls, cfg, dns, active_interactive).await;
        });

        client_io.write_all(PROTO_MAGIC).await.unwrap();
        let req = EdgeRequest {
            method: "GET".to_string(),
            url: format!("http://{origin_addr}/slow"),
            headers: vec![],
            body: vec![],
        };
        let payload = Bytes::from(serde_json::to_vec(&req).unwrap());
        write_frame(
            &mut client_io,
            &Frame::new(FrameType::EdgeReq, 10, payload.clone()),
        )
        .await
        .unwrap();
        write_frame(&mut client_io, &Frame::new(FrameType::EdgeReq, 11, payload))
            .await
            .unwrap();
        client_io.flush().await.unwrap();

        let first = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut client_io))
            .await
            .unwrap()
            .unwrap();
        let second = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut client_io))
            .await
            .unwrap()
            .unwrap();

        let resps = [
            (
                first.stream_id,
                String::from_utf8_lossy(&first.payload).to_string(),
            ),
            (
                second.stream_id,
                String::from_utf8_lossy(&second.payload).to_string(),
            ),
        ];
        assert!(
            resps
                .iter()
                .any(|(_, body)| body.starts_with("HTTP/1.1 503 ")),
            "expected one 503 concurrency rejection, got: {resps:?}"
        );
        assert!(
            resps
                .iter()
                .any(|(_, body)| body.starts_with("HTTP/1.1 200 ")),
            "expected one 200 response, got: {resps:?}"
        );

        drop(client_io);
        carrier_task.abort();
    }

    #[tokio::test]
    async fn ws_relay_enforces_max_connections_cap() {
        let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = probe.local_addr().unwrap();
        drop(probe);

        let cfg = RelayConfig {
            listen_addr: addr.to_string(),
            max_connections: 1,
            ..RelayConfig::default()
        };
        let srv = tokio::spawn(async move {
            let _ = run_ws_relay(cfg, "test-token".to_string()).await;
        });
        tokio::time::sleep(Duration::from_millis(80)).await;

        // First connection holds the single permit (doesn't send anything yet, stays in peek timeout)
        let _conn1 = TcpStream::connect(addr).await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;

        // Second connection should be dropped immediately because max_connections == 1
        let mut conn2 = TcpStream::connect(addr).await.unwrap();
        let mut buf = [0u8; 64];
        let n = tokio::time::timeout(Duration::from_millis(500), conn2.read(&mut buf))
            .await
            .expect("excess connection should close promptly")
            .unwrap();
        assert_eq!(n, 0, "excess connection must be closed immediately");

        srv.abort();
    }

    #[tokio::test]
    async fn edge_workers_respect_end_to_end_deadline_and_reclaim_on_carrier_disconnect() {
        // Non-reading origin: accepts connections and holds sockets without reading,
        // causing large Edge writes to stall unless deadlines and carrier cancellation work.
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin.local_addr().unwrap();
        let held_sockets: Arc<Mutex<Vec<TcpStream>>> = Arc::new(Mutex::new(Vec::new()));
        let held_bg = held_sockets.clone();
        let origin_task = tokio::spawn(async move {
            while let Ok((sock, _)) = origin.accept().await {
                held_bg.lock().await.push(sock);
            }
        });

        let dns = Arc::new(DnsCache::new(60, 16));
        let edge_tls = build_edge_tls_config(None).unwrap();
        let active_interactive = Arc::new(AtomicUsize::new(0));

        // 1) End-to-end deadline must abort a write/read stalled on a non-reading origin.
        let deadline_cfg = Arc::new(RelayConfig {
            egress_policy: EgressPolicy {
                allow_loopback: true,
                allow_private: false,
                allowed_ports: None,
            },
            edge_request_timeout_secs: 1,
            ..RelayConfig::default()
        });
        let (hi_tx, mut hi_rx) = mpsc::channel(4);
        let big_req = EdgeRequest {
            method: "POST".to_string(),
            url: format!("http://{origin_addr}/stall"),
            headers: vec![],
            body: vec![b'Z'; 512 * 1024],
        };
        let payload = Bytes::from(serde_json::to_vec(&big_req).unwrap());
        tokio::time::timeout(
            Duration::from_secs(3),
            run_edge_request(
                1,
                payload.clone(),
                deadline_cfg,
                dns.clone(),
                edge_tls.clone(),
                hi_tx,
            ),
        )
        .await
        .expect("edge request must finish within end-to-end deadline");
        let timeout_frame = hi_rx.recv().await.unwrap();
        let timeout_body = String::from_utf8_lossy(&timeout_frame.payload);
        assert!(
            timeout_body.starts_with("HTTP/1.1 504 "),
            "expected 504 timeout from stalled origin, got: {timeout_body}"
        );
        held_sockets.lock().await.clear();

        // 2) Repeated disconnect/reconnect cycles must cancel & join Edge workers and close origin sockets.
        let cfg = Arc::new(RelayConfig {
            egress_policy: EgressPolicy {
                allow_loopback: true,
                allow_private: false,
                allowed_ports: None,
            },
            max_edge_requests_per_carrier: 2,
            edge_request_timeout_secs: 15,
            ..RelayConfig::default()
        });

        for round in 0..4u32 {
            let (mut client_io, server_io) = tokio::io::duplex(2 * 1024 * 1024);
            let carrier_task = tokio::spawn(handle_carrier(
                server_io,
                edge_tls.clone(),
                cfg.clone(),
                dns.clone(),
                active_interactive.clone(),
            ));

            client_io.write_all(PROTO_MAGIC).await.unwrap();
            write_frame(
                &mut client_io,
                &Frame::new(FrameType::EdgeReq, round * 10 + 1, payload.clone()),
            )
            .await
            .unwrap();
            write_frame(
                &mut client_io,
                &Frame::new(FrameType::EdgeReq, round * 10 + 2, payload.clone()),
            )
            .await
            .unwrap();
            client_io.flush().await.unwrap();

            // Wait until the non-reading origin has accepted both connections from this carrier.
            let wait_start = Instant::now();
            while held_sockets.lock().await.len() < 2 {
                assert!(
                    wait_start.elapsed() < Duration::from_secs(3),
                    "origin did not receive both Edge connections in round {round}"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }

            // Disconnect carrier; handle_carrier must abort & join both Edge workers promptly.
            drop(client_io);
            tokio::time::timeout(Duration::from_secs(2), carrier_task)
                .await
                .expect("carrier must cancel and join Edge workers promptly on disconnect")
                .unwrap()
                .ok();

            // Drain accepted origin sockets and confirm the relay closed every one of them (EOF).
            let sockets: Vec<TcpStream> = held_sockets.lock().await.drain(..).collect();
            assert_eq!(sockets.len(), 2);
            for mut sock in sockets {
                let mut sink = Vec::new();
                tokio::time::timeout(Duration::from_secs(2), sock.read_to_end(&mut sink))
                    .await
                    .expect("relay must close origin socket when Edge worker is cancelled")
                    .unwrap();
            }
        }

        origin_task.abort();
    }
}
