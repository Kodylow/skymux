use anyhow::{anyhow, Result};
use bytes::Bytes;
use skymux_core::{AbProbeModeStats, AbProbeRun, CarrierPool, MuxStream, StreamEvent};
use skymux_proto::{EdgeRequest, MAX_CHUNK_LEN};
use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::RwLock;
use tracing::{debug, info};

const FLIGHT_DECK_HTML: &str = include_str!("flight_deck.html");

struct CachedResponse {
    raw_http: Bytes,
    fresh_until: Instant,
    stale_until: Instant,
}

struct EdgeCache {
    entries: RwLock<HashMap<String, CachedResponse>>,
    max_entries: usize,
}

impl EdgeCache {
    fn new(max_entries: usize) -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
            max_entries,
        }
    }

    async fn get(&self, key: &str) -> Option<(Bytes, bool)> {
        let now = Instant::now();
        let map = self.entries.read().await;
        let entry = map.get(key)?;
        if now <= entry.fresh_until {
            Some((entry.raw_http.clone(), false)) // fresh hit
        } else if now <= entry.stale_until {
            Some((entry.raw_http.clone(), true)) // stale-while-revalidate hit
        } else {
            None
        }
    }

    async fn insert(&self, key: String, raw_http: Bytes, max_age_secs: u64) {
        let now = Instant::now();
        let fresh = Duration::from_secs(max_age_secs);
        let stale = Duration::from_secs(max_age_secs.saturating_mul(2).max(30));
        let mut map = self.entries.write().await;
        if map.len() >= self.max_entries {
            map.retain(|_, v| now <= v.stale_until);
            if map.len() >= self.max_entries {
                if let Some(first_key) = map.keys().next().cloned() {
                    map.remove(&first_key);
                }
            }
        }
        map.insert(
            key,
            CachedResponse {
                raw_http,
                fresh_until: now + fresh,
                stale_until: now + stale,
            },
        );
    }
}

/// Parse RFC 9111 Cache-Control from raw HTTP/1.1 response bytes.
/// Returns Some(max_age_secs) only for cacheable 200 OK responses without no-store/private.
fn parse_cacheable_max_age(raw_http: &[u8]) -> Option<u64> {
    let header_end = raw_http
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(raw_http.len().min(4096));
    let head = std::str::from_utf8(&raw_http[..header_end]).ok()?;
    let mut lines = head.lines();
    let status_line = lines.next()?;
    if !status_line.contains(" 200 ") {
        return None;
    }
    let mut max_age: Option<u64> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("cache-control") {
                let lower = v.to_ascii_lowercase();
                if lower.contains("no-store")
                    || lower.contains("private")
                    || lower.contains("no-cache")
                {
                    return None;
                }
                for part in lower.split(',') {
                    let p = part.trim();
                    if let Some(secs_str) = p.strip_prefix("max-age=") {
                        if let Ok(secs) = secs_str.trim().parse::<u64>() {
                            if secs > 0 {
                                max_age = Some(secs.min(86400));
                            }
                        }
                    }
                }
            }
        }
    }
    max_age
}

#[derive(Debug, Clone)]
pub struct ClientListenConfig {
    pub socks_listen: String,
    pub http_listen: String,
    pub accel_listen: Option<String>,
    pub control_listen: Option<String>,
}

impl Default for ClientListenConfig {
    fn default() -> Self {
        Self {
            socks_listen: "127.0.0.1:1080".to_string(),
            http_listen: "127.0.0.1:8080".to_string(),
            accel_listen: Some("127.0.0.1:8081".to_string()),
            control_listen: Some("127.0.0.1:19840".to_string()),
        }
    }
}

pub async fn run_client_listeners(pool: Arc<CarrierPool>, cfg: ClientListenConfig) -> Result<()> {
    let socks_listener = TcpListener::bind(&cfg.socks_listen).await?;
    let http_listener = TcpListener::bind(&cfg.http_listen).await?;
    let http_proxy_port = http_listener.local_addr()?.port();
    let edge_cache = Arc::new(EdgeCache::new(512));

    info!(
        socks = %cfg.socks_listen,
        http = %cfg.http_listen,
        accel = ?cfg.accel_listen,
        control = ?cfg.control_listen,
        "skymux client listeners ready"
    );

    let p_socks = pool.clone();
    let socks_task = tokio::spawn(async move {
        loop {
            match socks_listener.accept().await {
                Ok((stream, _)) => {
                    let _ = stream.set_nodelay(true);
                    let p = p_socks.clone();
                    tokio::spawn(async move {
                        if let Err(e) = handle_socks5(stream, p).await {
                            debug!(error = %e, "socks5 session ended");
                        }
                    });
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
    });

    let p_http = pool.clone();
    let http_task = tokio::spawn(async move {
        loop {
            match http_listener.accept().await {
                Ok((stream, _)) => {
                    let _ = stream.set_nodelay(true);
                    let p = p_http.clone();
                    tokio::spawn(async move {
                        if let Err(e) = handle_http(stream, p).await {
                            debug!(error = %e, "http proxy session ended");
                        }
                    });
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
    });

    let socks_addr_for_ctrl = cfg.socks_listen.clone();
    let accel_addr_for_ctrl = cfg.accel_listen.clone();
    let _accel_task = if let Some(accel_addr) = cfg.accel_listen {
        let accel_listener = TcpListener::bind(&accel_addr).await?;
        let p_accel = pool.clone();
        let c_accel = edge_cache.clone();
        Some(tokio::spawn(async move {
            loop {
                match accel_listener.accept().await {
                    Ok((stream, _)) => {
                        let _ = stream.set_nodelay(true);
                        let p = p_accel.clone();
                        let c = c_accel.clone();
                        tokio::spawn(async move {
                            if let Err(e) = handle_accel_edge(stream, p, c).await {
                                debug!(error = %e, "1-RTT edge session ended");
                            }
                        });
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                }
            }
        }))
    } else {
        None
    };

    let control_task = if let Some(ctrl_addr) = cfg.control_listen {
        let ctrl_listener = TcpListener::bind(&ctrl_addr).await?;
        let p_ctrl = pool.clone();
        Some(tokio::spawn(async move {
            loop {
                match ctrl_listener.accept().await {
                    Ok((stream, _)) => {
                        let p = p_ctrl.clone();
                        let s_addr = socks_addr_for_ctrl.clone();
                        let a_addr = accel_addr_for_ctrl.clone();
                        tokio::spawn(async move {
                            let _ = handle_control_http(stream, p, http_proxy_port, s_addr, a_addr)
                                .await;
                        });
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                }
            }
        }))
    } else {
        None
    };

    if let Some(ct) = control_task {
        tokio::select! {
            _ = socks_task => {},
            _ = http_task => {},
            _ = ct => {},
        }
    } else {
        tokio::select! {
            _ = socks_task => {},
            _ = http_task => {},
        }
    }
    Ok(())
}

async fn handle_socks5(mut local: TcpStream, pool: Arc<CarrierPool>) -> Result<()> {
    let mut hdr = [0u8; 2];
    local.read_exact(&mut hdr).await?;
    if hdr[0] != 5 {
        return Err(anyhow!("unsupported socks version {}", hdr[0]));
    }
    let mut methods = vec![0u8; hdr[1] as usize];
    local.read_exact(&mut methods).await?;
    local.write_all(&[5, 0]).await?;

    let mut req = [0u8; 4];
    local.read_exact(&mut req).await?;
    if req[0] != 5 || req[1] != 1 {
        local.write_all(&[5, 7, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
        return Err(anyhow!("unsupported socks command {}", req[1]));
    }

    let host = match req[3] {
        1 => {
            let mut b = [0u8; 4];
            local.read_exact(&mut b).await?;
            Ipv4Addr::from(b).to_string()
        }
        3 => {
            let mut l = [0u8; 1];
            local.read_exact(&mut l).await?;
            let mut d = vec![0u8; l[0] as usize];
            local.read_exact(&mut d).await?;
            String::from_utf8(d)?
        }
        4 => {
            let mut b = [0u8; 16];
            local.read_exact(&mut b).await?;
            Ipv6Addr::from(b).to_string()
        }
        other => return Err(anyhow!("invalid socks atyp {other}")),
    };
    let mut pbuf = [0u8; 2];
    local.read_exact(&mut pbuf).await?;
    let port = u16::from_be_bytes(pbuf);

    let stream = match pool.open_stream(&host, port).await {
        Ok(s) => s,
        Err(e) => {
            let _ = local.write_all(&[5, 4, 0, 1, 0, 0, 0, 0, 0, 0]).await;
            return Err(e);
        }
    };

    local.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
    bridge_stream(local, stream, pool, &host, port, None).await
}

async fn handle_http(local: TcpStream, pool: Arc<CarrierPool>) -> Result<()> {
    let mut br = BufReader::new(local);
    let mut req_line = String::new();
    let n = tokio::time::timeout(Duration::from_secs(10), br.read_line(&mut req_line)).await??;
    if n == 0 {
        return Ok(());
    }
    let parts: Vec<&str> = req_line.split_whitespace().collect();
    if parts.len() < 3 {
        return Err(anyhow!("malformed HTTP proxy request line"));
    }
    let (method, target, proto) = (parts[0], parts[1], parts[2]);

    let mut headers = Vec::new();
    loop {
        let mut hl = String::new();
        let m = br.read_line(&mut hl).await?;
        if m == 0 || hl == "\r\n" || hl == "\n" {
            break;
        }
        headers.push(hl);
    }

    let mut local = br.into_inner();
    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = split_host_port(target, 443)?;
        let stream = match pool.open_stream(&host, port).await {
            Ok(s) => s,
            Err(e) => {
                let _ = local.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
                return Err(e);
            }
        };
        local
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await?;
        bridge_stream(local, stream, pool, &host, port, None).await
    } else {
        let (hostport, path) = if let Some(rest) = target.strip_prefix("http://") {
            match rest.find('/') {
                Some(idx) => (rest[..idx].to_string(), rest[idx..].to_string()),
                None => (rest.to_string(), "/".to_string()),
            }
        } else {
            let hp = headers
                .iter()
                .find(|h| h.to_ascii_lowercase().starts_with("host:"))
                .and_then(|h| h.split_once(':'))
                .map(|(_, v)| v.trim().to_string())
                .unwrap_or_default();
            (hp, target.to_string())
        };
        let (host, port) = split_host_port(&hostport, 80)?;
        let stream = match pool.open_stream(&host, port).await {
            Ok(s) => s,
            Err(e) => {
                let _ = local.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
                return Err(e);
            }
        };
        let mut rebuilt = format!("{method} {path} {proto}\r\n");
        for h in &headers {
            if !h.to_ascii_lowercase().starts_with("proxy-") {
                rebuilt.push_str(h);
            }
        }
        rebuilt.push_str("\r\n");
        bridge_stream(local, stream, pool, &host, port, Some(rebuilt.into_bytes())).await
    }
}

fn split_host_port(s: &str, default_port: u16) -> Result<(String, u16)> {
    if let Some(rest) = s.strip_prefix('[') {
        let end = rest.find(']').ok_or_else(|| anyhow!("invalid IPv6 host"))?;
        let host = rest[..end].to_string();
        let port = rest[end + 1..]
            .strip_prefix(':')
            .map(|p| p.parse::<u16>())
            .transpose()?
            .unwrap_or(default_port);
        return Ok((host, port));
    }
    if let Some((h, p)) = s.rsplit_once(':') {
        if let Ok(port) = p.parse::<u16>() {
            return Ok((h.to_string(), port));
        }
    }
    Ok((s.to_string(), default_port))
}

fn looks_like_tls_client_hello(buf: &[u8]) -> bool {
    // TLS record header: ContentType=0x16 (Handshake), LegacyVersion=0x03 0x01..0x04, HandshakeType=0x01 (ClientHello)
    buf.len() >= 6 && buf[0] == 0x16 && buf[1] == 0x03 && buf[5] == 0x01
}

async fn bridge_stream(
    local: TcpStream,
    mut mux: MuxStream,
    pool: Arc<CarrierPool>,
    host: &str,
    port: u16,
    initial_payload: Option<Vec<u8>>,
) -> Result<()> {
    let (mut l_rd, mut l_wr) = local.into_split();

    // Pre-first-byte hedged failover for idempotent TLS ClientHello when watchdog is enabled:
    // If the first carrier silently blackholes before returning ServerHello, race a backup carrier!
    if pool.config().blackhole_watchdog && initial_payload.is_none() {
        let mut first_buf = vec![0u8; 4096];
        let first_n =
            match tokio::time::timeout(Duration::from_secs(5), l_rd.read(&mut first_buf)).await {
                Ok(Ok(0)) => {
                    mux.send_fin().await;
                    return Ok(());
                }
                Ok(Ok(n)) => n,
                _ => {
                    mux.send_rst().await;
                    return Ok(());
                }
            };
        let first_slice = &first_buf[..first_n];
        let can_hedge = looks_like_tls_client_hello(first_slice);
        if mux.send_data(first_slice).await.is_err() {
            if can_hedge {
                if let Ok(mut backup) = pool
                    .open_stream_excluding(host, port, mux.carrier_id())
                    .await
                {
                    pool.record_hedged_failover();
                    if backup.send_data(first_slice).await.is_ok() {
                        mux = backup;
                    } else {
                        return Ok(());
                    }
                } else {
                    return Ok(());
                }
            } else {
                return Ok(());
            }
        }

        if can_hedge {
            // Move 37: Proactive Dual-Carrier ClientHello Racing!
            // A TLS ClientHello is ~300-512 bytes and strictly idempotent before ServerHello.
            // Racing it across 2 independent carriers costs <0.2% bandwidth, preserves 100% E2E TLS,
            // cuts p95 jitter via min(carrier_A, carrier_B), and makes single-carrier blackholes
            // completely invisible (0 ms failover penalty) by cancelling the slower leg the instant
            // the first ServerHello arrives.
            if let Ok(mut backup) = pool
                .open_stream_excluding(host, port, mux.carrier_id())
                .await
            {
                if backup.send_data(first_slice).await.is_ok() {
                    enum Winner {
                        Primary(Option<StreamEvent>),
                        Backup(Option<StreamEvent>),
                    }
                    let first = tokio::select! {
                        ev = mux.recv() => Winner::Primary(ev),
                        ev = backup.recv() => Winner::Backup(ev),
                    };
                    match first {
                        Winner::Primary(Some(StreamEvent::Data(d))) => {
                            backup.send_rst().await;
                            l_wr.write_all(&d).await?;
                        }
                        Winner::Primary(Some(StreamEvent::Fin)) => {
                            backup.send_rst().await;
                            let _ = l_wr.shutdown().await;
                            return Ok(());
                        }
                        Winner::Primary(_) => {
                            // Primary failed/blackholed while backup is in flight: promote backup!
                            pool.record_hedged_failover();
                            mux = backup;
                            match mux.recv().await {
                                Some(StreamEvent::Data(d)) => {
                                    l_wr.write_all(&d).await?;
                                }
                                Some(StreamEvent::Fin) => {
                                    let _ = l_wr.shutdown().await;
                                    return Ok(());
                                }
                                _ => return Ok(()),
                            }
                        }
                        Winner::Backup(Some(StreamEvent::Data(d))) => {
                            pool.record_hedged_failover();
                            mux.send_rst().await;
                            mux = backup;
                            l_wr.write_all(&d).await?;
                        }
                        Winner::Backup(Some(StreamEvent::Fin)) => {
                            pool.record_hedged_failover();
                            mux.send_rst().await;
                            let _ = l_wr.shutdown().await;
                            return Ok(());
                        }
                        Winner::Backup(_) => {
                            // Backup failed; continue waiting on primary
                            match mux.recv().await {
                                Some(StreamEvent::Data(d)) => {
                                    l_wr.write_all(&d).await?;
                                }
                                Some(StreamEvent::Fin) => {
                                    let _ = l_wr.shutdown().await;
                                    return Ok(());
                                }
                                _ => return Ok(()),
                            }
                        }
                    }
                }
            }
        }
    } else if let Some(init) = initial_payload {
        mux.send_data(&init).await?;
    }

    // Standard full-duplex pump after handshake / first byte
    let mut rbuf = vec![0u8; MAX_CHUNK_LEN];
    let mut local_eof = false;
    loop {
        tokio::select! {
            ev = mux.recv() => {
                match ev {
                    Some(StreamEvent::Data(d)) => {
                        if l_wr.write_all(&d).await.is_err() {
                            mux.send_rst().await;
                            break;
                        }
                    }
                    Some(StreamEvent::Fin) => {
                        let _ = l_wr.shutdown().await;
                        break;
                    }
                    Some(StreamEvent::EdgeResp(_)) | Some(StreamEvent::EdgeRespZstd(_)) => {}
                    Some(StreamEvent::Rst) | None => {
                        break;
                    }
                }
            }
            n = l_rd.read(&mut rbuf), if !local_eof => {
                match n {
                    Ok(0) => {
                        local_eof = true;
                        mux.send_fin().await;
                    }
                    Ok(sz) => {
                        if mux.send_data(&rbuf[..sz]).await.is_err() {
                            break;
                        }
                    }
                    Err(_) => {
                        mux.send_rst().await;
                        break;
                    }
                }
            }
        }
    }
    Ok(())
}

async fn fetch_edge_over_pool(
    pool: &Arc<CarrierPool>,
    edge_req: EdgeRequest,
    idempotent: bool,
) -> Result<Option<Bytes>> {
    let payload = Bytes::from(serde_json::to_vec(&edge_req)?);
    let (cid1, mut rx1) = pool.send_edge_request(payload.clone(), None).await?;
    let ev = if idempotent && pool.config().blackhole_watchdog {
        if let Ok((_, mut rx2)) = pool.send_edge_request(payload, Some(cid1)).await {
            tokio::select! {
                r1 = tokio::time::timeout(Duration::from_secs(12), rx1.recv()) => {
                    match r1 {
                        Ok(Some(e)) if !matches!(e, StreamEvent::Rst) => Some(e),
                        _ => tokio::time::timeout(Duration::from_secs(12), rx2.recv()).await.ok().flatten(),
                    }
                }
                r2 = tokio::time::timeout(Duration::from_secs(12), rx2.recv()) => {
                    match r2 {
                        Ok(Some(e)) if !matches!(e, StreamEvent::Rst) => {
                            pool.record_hedged_failover();
                            Some(e)
                        }
                        _ => tokio::time::timeout(Duration::from_secs(12), rx1.recv()).await.ok().flatten(),
                    }
                }
            }
        } else {
            tokio::time::timeout(Duration::from_secs(12), rx1.recv())
                .await
                .ok()
                .flatten()
        }
    } else {
        tokio::time::timeout(Duration::from_secs(12), rx1.recv())
            .await
            .ok()
            .flatten()
    };

    match ev {
        Some(StreamEvent::EdgeRespZstd(compressed)) => {
            let wire_len = compressed.len() as u64;
            let raw = zstd::bulk::decompress(&compressed, 8 * 1024 * 1024)
                .map_err(|e| anyhow!("zstd decompress failed: {e}"))?;
            pool.record_edge_compression(raw.len() as u64, wire_len);
            Ok(Some(Bytes::from(raw)))
        }
        Some(StreamEvent::EdgeResp(raw)) => {
            pool.record_edge_compression(raw.len() as u64, raw.len() as u64);
            Ok(Some(raw))
        }
        _ => Ok(None),
    }
}

async fn handle_accel_edge(
    local: TcpStream,
    pool: Arc<CarrierPool>,
    cache: Arc<EdgeCache>,
) -> Result<()> {
    let mut br = BufReader::new(local);
    let mut req_line = String::new();
    let n = tokio::time::timeout(Duration::from_secs(10), br.read_line(&mut req_line)).await??;
    if n == 0 {
        return Ok(());
    }
    let parts: Vec<&str> = req_line.split_whitespace().collect();
    if parts.len() < 3 {
        return Err(anyhow!("malformed 1-RTT edge request line"));
    }
    let (method, target) = (parts[0].to_string(), parts[1].to_string());

    let mut headers = Vec::new();
    let mut content_len: usize = 0;
    let mut has_auth_or_nocache = false;
    loop {
        let mut hl = String::new();
        let m = br.read_line(&mut hl).await?;
        if m == 0 || hl == "\r\n" || hl == "\n" {
            break;
        }
        if let Some((k, v)) = hl.split_once(':') {
            let kt = k.trim().to_string();
            let vt = v.trim().to_string();
            if kt.eq_ignore_ascii_case("content-length") {
                content_len = vt.parse::<usize>().unwrap_or(0).min(1024 * 1024);
            }
            if kt.eq_ignore_ascii_case("authorization")
                || kt.eq_ignore_ascii_case("cookie")
                || (kt.eq_ignore_ascii_case("cache-control")
                    && (vt.to_ascii_lowercase().contains("no-cache")
                        || vt.to_ascii_lowercase().contains("no-store")))
            {
                has_auth_or_nocache = true;
            }
            headers.push((kt, vt));
        }
    }

    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        br.read_exact(&mut body).await?;
    }
    let mut local = br.into_inner();

    // Accept either `GET https://host/path` or `GET /fetch?url=https://...`
    let url = if target.starts_with("http://") || target.starts_with("https://") {
        target
    } else if let Some(u) = target
        .strip_prefix("/?url=")
        .or_else(|| target.strip_prefix("/fetch?url="))
    {
        u.to_string()
    } else {
        let _ = local
            .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 38\r\nConnection: close\r\n\r\nExpected full URL or /fetch?url=<url>\n")
            .await;
        return Ok(());
    };

    let cacheable_req = method == "GET" && body.is_empty() && !has_auth_or_nocache;
    if cacheable_req {
        if let Some((cached_raw, is_stale)) = cache.get(&url).await {
            pool.record_edge_cache_hit();
            local.write_all(&cached_raw).await?;
            if is_stale {
                // Stale-while-revalidate: refresh asynchronously over 1-RTT without blocking caller
                let p_bg = pool.clone();
                let c_bg = cache.clone();
                let u_bg = url.clone();
                let req_bg = EdgeRequest {
                    method,
                    url,
                    headers,
                    body,
                };
                tokio::spawn(async move {
                    if let Ok(Some(fresh)) = fetch_edge_over_pool(&p_bg, req_bg, true).await {
                        if let Some(max_age) = parse_cacheable_max_age(&fresh) {
                            c_bg.insert(u_bg, fresh, max_age).await;
                        }
                    }
                });
            }
            return Ok(());
        }
    }

    let idempotent = matches!(method.as_str(), "GET" | "HEAD" | "OPTIONS");
    let edge_req = EdgeRequest {
        method,
        url: url.clone(),
        headers,
        body,
    };

    match fetch_edge_over_pool(&pool, edge_req, idempotent).await? {
        Some(raw) => {
            if cacheable_req {
                if let Some(max_age) = parse_cacheable_max_age(&raw) {
                    cache.insert(url, raw.clone(), max_age).await;
                }
            }
            local.write_all(&raw).await?;
        }
        None => {
            let _ = local
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 21\r\nConnection: close\r\n\r\nEdge request failed\r\n")
                .await;
        }
    }
    Ok(())
}

fn parse_http_url_parts(url: &str) -> Result<(String, u16, String)> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| anyhow!("probe url must start with http://"))?;
    let (hostport, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_string()),
        None => (rest, "/".to_string()),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse::<u16>()?),
        None => (hostport.to_string(), 80u16),
    };
    Ok((host, port, path))
}

async fn probe_http_direct(host: &str, port: u16, path: &str) -> Result<usize> {
    let mut s =
        tokio::time::timeout(Duration::from_secs(8), TcpStream::connect((host, port))).await??;
    let _ = s.set_nodelay(true);
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).await?;
    let mut buf = vec![0u8; 32 * 1024];
    let mut total = 0usize;
    loop {
        let n = tokio::time::timeout(Duration::from_secs(8), s.read(&mut buf)).await??;
        if n == 0 {
            break;
        }
        total += n;
    }
    Ok(total)
}

async fn probe_http_via_socks(
    socks_addr: &str,
    host: &str,
    port: u16,
    path: &str,
) -> Result<usize> {
    let connect_addr = socks_addr.replacen("0.0.0.0:", "127.0.0.1:", 1);
    let mut s =
        tokio::time::timeout(Duration::from_secs(8), TcpStream::connect(&connect_addr)).await??;
    let _ = s.set_nodelay(true);
    s.write_all(&[0x05, 0x01, 0x00]).await?;
    let mut rep = [0u8; 2];
    s.read_exact(&mut rep).await?;
    if rep != [0x05, 0x00] {
        return Err(anyhow!("socks5 greeting rejected"));
    }
    let mut req = Vec::with_capacity(7 + host.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00, 0x03, host.len() as u8]);
    req.extend_from_slice(host.as_bytes());
    req.extend_from_slice(&port.to_be_bytes());
    s.write_all(&req).await?;
    let mut hdr = [0u8; 4];
    s.read_exact(&mut hdr).await?;
    if hdr[1] != 0x00 {
        return Err(anyhow!("socks5 connect err {}", hdr[1]));
    }
    match hdr[3] {
        0x01 => {
            let mut skip = [0u8; 6];
            s.read_exact(&mut skip).await?;
        }
        0x03 => {
            let mut l = [0u8; 1];
            s.read_exact(&mut l).await?;
            let mut skip = vec![0u8; l[0] as usize + 2];
            s.read_exact(&mut skip).await?;
        }
        0x04 => {
            let mut skip = [0u8; 18];
            s.read_exact(&mut skip).await?;
        }
        _ => return Err(anyhow!("bad socks5 atyp")),
    }
    let http_req =
        format!("GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n");
    s.write_all(http_req.as_bytes()).await?;
    let mut buf = vec![0u8; 32 * 1024];
    let mut total = 0usize;
    loop {
        let n = tokio::time::timeout(Duration::from_secs(8), s.read(&mut buf)).await??;
        if n == 0 {
            break;
        }
        total += n;
    }
    Ok(total)
}

async fn probe_http_via_edge(accel_addr: &str, full_url: &str) -> Result<usize> {
    let connect_addr = accel_addr.replacen("0.0.0.0:", "127.0.0.1:", 1);
    let mut s =
        tokio::time::timeout(Duration::from_secs(8), TcpStream::connect(&connect_addr)).await??;
    let _ = s.set_nodelay(true);
    let http_req = format!(
        "GET /fetch?url={full_url} HTTP/1.1\r\nHost: {connect_addr}\r\nConnection: close\r\n\r\n"
    );
    s.write_all(http_req.as_bytes()).await?;
    let mut buf = vec![0u8; 32 * 1024];
    let mut total = 0usize;
    loop {
        let n = tokio::time::timeout(Duration::from_secs(8), s.read(&mut buf)).await??;
        if n == 0 {
            break;
        }
        total += n;
    }
    Ok(total)
}

fn summarize_probe_samples(
    samples: Vec<f64>,
    total: usize,
    bytes: usize,
    last_error: Option<String>,
) -> AbProbeModeStats {
    let mut sorted = samples.clone();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let p50 = sorted.get(sorted.len() / 2).copied().unwrap_or(0.0);
    let p95 = sorted
        .get(((sorted.len().saturating_sub(1)) * 95) / 100)
        .copied()
        .unwrap_or(0.0);
    AbProbeModeStats {
        ok: samples.len(),
        total,
        samples_ms: samples,
        p50_ms: (p50 * 10.0).round() / 10.0,
        p95_ms: (p95 * 10.0).round() / 10.0,
        bytes,
        last_error,
    }
}

pub async fn run_ab_probe(
    pool: &CarrierPool,
    socks_addr: &str,
    accel_addr: Option<&str>,
    target_url: &str,
    rounds: usize,
) -> Result<AbProbeRun> {
    let rounds = rounds.clamp(1, 10);
    let (host, port, path) = parse_http_url_parts(target_url)?;

    let mut direct_ms = Vec::new();
    let mut direct_bytes = 0usize;
    let mut direct_err = None;

    let mut socks_ms = Vec::new();
    let mut socks_bytes = 0usize;
    let mut socks_err = None;

    let mut edge_ms = Vec::new();
    let mut edge_bytes = 0usize;
    let mut edge_err = None;

    // Interleaved ABABAB trials so changing satellite/Wi-Fi conditions hit every mode equally
    for _ in 0..rounds {
        let t0 = Instant::now();
        match probe_http_direct(&host, port, &path).await {
            Ok(n) => {
                direct_ms.push((t0.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0);
                direct_bytes += n;
            }
            Err(e) => direct_err = Some(e.to_string()),
        }

        let t1 = Instant::now();
        match probe_http_via_socks(socks_addr, &host, port, &path).await {
            Ok(n) => {
                socks_ms.push((t1.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0);
                socks_bytes += n;
            }
            Err(e) => socks_err = Some(e.to_string()),
        }

        if let Some(a_addr) = accel_addr {
            let t2 = Instant::now();
            match probe_http_via_edge(a_addr, target_url).await {
                Ok(n) => {
                    edge_ms.push((t2.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0);
                    edge_bytes += n;
                }
                Err(e) => edge_err = Some(e.to_string()),
            }
        }
    }

    let baseline_direct = summarize_probe_samples(direct_ms, rounds, direct_bytes, direct_err);
    let skymux_socks_e2e = summarize_probe_samples(socks_ms, rounds, socks_bytes, socks_err);
    let skymux_edge_1rtt =
        accel_addr.map(|_| summarize_probe_samples(edge_ms, rounds, edge_bytes, edge_err));

    let socks_vs_direct_speedup = if baseline_direct.p50_ms > 0.0 && skymux_socks_e2e.p50_ms > 0.0 {
        Some(((baseline_direct.p50_ms / skymux_socks_e2e.p50_ms) * 100.0).round() / 100.0)
    } else {
        None
    };
    let edge_vs_direct_speedup = skymux_edge_1rtt.as_ref().and_then(|e| {
        if baseline_direct.p50_ms > 0.0 && e.p50_ms > 0.0 {
            Some(((baseline_direct.p50_ms / e.p50_ms) * 100.0).round() / 100.0)
        } else {
            None
        }
    });

    let ts_unix_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;

    let run = AbProbeRun {
        ts_unix_ms,
        target_url: target_url.to_string(),
        rounds,
        baseline_direct,
        skymux_socks_e2e,
        skymux_edge_1rtt,
        socks_vs_direct_speedup,
        edge_vs_direct_speedup,
    };
    pool.record_ab_probe(run.clone()).await;
    pool.record_event(
        "ab_probe",
        None,
        format!(
            "direct={}ms socks={}ms edge={}ms",
            run.baseline_direct.p50_ms,
            run.skymux_socks_e2e.p50_ms,
            run.skymux_edge_1rtt
                .as_ref()
                .map(|e| e.p50_ms)
                .unwrap_or(0.0)
        ),
    )
    .await;
    Ok(run)
}

async fn handle_control_http(
    mut stream: TcpStream,
    pool: Arc<CarrierPool>,
    http_proxy_port: u16,
    socks_addr: String,
    accel_addr: Option<String>,
) -> Result<()> {
    let mut buf = [0u8; 2048];
    let n = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut buf)).await??;
    if n == 0 {
        return Ok(());
    }
    let req = String::from_utf8_lossy(&buf[..n]);
    let raw_target = req
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("/");
    let (path, query) = match raw_target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (raw_target, None),
    };
    let host_header = req
        .lines()
        .find(|l| l.to_ascii_lowercase().starts_with("host:"))
        .and_then(|l| l.split_once(':'))
        .map(|(_, v)| v.trim().split(':').next().unwrap_or("127.0.0.1"))
        .unwrap_or("127.0.0.1");

    let (status, content_type, body) = match path {
        "/" | "/index.html" => (
            "200 OK",
            "text/html; charset=utf-8",
            FLIGHT_DECK_HTML.to_string(),
        ),
        "/health" => ("200 OK", "application/json", "{\"ok\":true}\n".to_string()),
        "/status" | "/metrics" => {
            let m = pool.metrics().await;
            (
                "200 OK",
                "application/json",
                serde_json::to_string_pretty(&m)?,
            )
        }
        "/diagnostics/bundle" => {
            let bundle = pool.diagnostic_bundle().await;
            (
                "200 OK",
                "application/json",
                serde_json::to_string_pretty(&bundle)?,
            )
        }
        "/diagnostics/probe" => {
            let mut target_url = "http://1.1.1.1/cdn-cgi/trace".to_string();
            let mut rounds = 3usize;
            if let Some(q) = query {
                for pair in q.split('&') {
                    if let Some((k, v)) = pair.split_once('=') {
                        if k == "url" && !v.is_empty() {
                            target_url = v.replace("%3A", ":").replace("%2F", "/");
                        } else if k == "rounds" {
                            if let Ok(r) = v.parse::<usize>() {
                                rounds = r;
                            }
                        }
                    }
                }
            }
            match run_ab_probe(
                &pool,
                &socks_addr,
                accel_addr.as_deref(),
                &target_url,
                rounds,
            )
            .await
            {
                Ok(run) => (
                    "200 OK",
                    "application/json",
                    serde_json::to_string_pretty(&run)?,
                ),
                Err(e) => (
                    "500 Internal Server Error",
                    "application/json",
                    serde_json::json!({ "error": e.to_string() }).to_string(),
                ),
            }
        }
        "/proxy.pac" => {
            // Universal Android / iOS / macOS / Windows PAC with automatic airline captive-portal bypass!
            let pac = format!(
                r#"function FindProxyForURL(url, host) {{
  if (isPlainHostName(host) ||
      shExpMatch(host, "localhost") ||
      shExpMatch(host, "127.*") ||
      shExpMatch(host, "10.*") ||
      shExpMatch(host, "192.168.*") ||
      shExpMatch(host, "172.16.*") ||
      shExpMatch(host, "*.local") ||
      dnsDomainIs(host, "captive.apple.com") ||
      dnsDomainIs(host, "connectivitycheck.gstatic.com") ||
      dnsDomainIs(host, "clients3.google.com") ||
      dnsDomainIs(host, "msftconnecttest.com") ||
      shExpMatch(host, "*.gogoinflight.com") ||
      shExpMatch(host, "*.viasat.com") ||
      shExpMatch(host, "*.panasonic.aero") ||
      shExpMatch(host, "*.inflightinternet.com") ||
      shExpMatch(host, "*.aainflight.com") ||
      shExpMatch(host, "*.unitedwifi.com") ||
      shExpMatch(host, "*.deltawifi.com")) {{
    return "DIRECT";
  }}
  return "PROXY {host_header}:{http_proxy_port}; DIRECT";
}}
"#
            );
            ("200 OK", "application/x-ns-proxy-autoconfig", pac)
        }
        _ => (
            "404 Not Found",
            "application/json",
            "{\"error\":\"not found\"}\n".to_string(),
        ),
    };

    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(resp.as_bytes()).await?;
    Ok(())
}
