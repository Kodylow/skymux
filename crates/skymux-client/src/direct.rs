use anyhow::{anyhow, Result};
use serde::Serialize;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{lookup_host, TcpListener, TcpStream};
use tokio::sync::{RwLock, Semaphore};
use tracing::{debug, info};

const DIRECT_DNS_TTL_SECS: u64 = 180;
const DIRECT_DNS_MAX_ENTRIES: usize = 1024;
const DIRECT_HEDGE_DELAY_MS: u64 = 400;
const DIRECT_DIAL_TIMEOUT_SECS: u64 = 12;
const DIRECT_MAX_CONNS: usize = 256;

#[derive(Debug, Clone)]
struct CachedDns {
    addrs: Vec<SocketAddr>,
    expires_at: Instant,
}

#[derive(Debug, Clone, Serialize)]
pub struct DirectMetrics {
    pub mode: String,
    pub live_carriers: usize,
    pub healthy_carriers: usize,
    pub target_carriers: usize,
    pub avg_rtt_ms: f64,
    pub hedged_failovers: u64,
    pub dns_cache_hits: u64,
    pub dns_cache_misses: u64,
    pub total_streams_opened: u64,
    pub failed_dials: u64,
    pub bytes_tx: u64,
    pub bytes_rx: u64,
    pub uptime_secs: u64,
}

/// Standalone no-relay accelerator:
/// - Bounded in-memory DNS cache (eliminates repeated 1-3s cabin Wi-Fi DNS stalls)
/// - Hedged direct TCP dialing (races a second SYN after 400ms to beat dropped SYNs / Happy Eyeballs stalls)
pub struct DirectAccelerator {
    dns_cache: RwLock<HashMap<(String, u16), CachedDns>>,
    hedge_delay: Duration,
    started_at: Instant,
    dns_hits: AtomicU64,
    dns_misses: AtomicU64,
    hedged_wins: AtomicU64,
    streams_opened: AtomicU64,
    failed_dials: AtomicU64,
    bytes_tx: AtomicU64,
    bytes_rx: AtomicU64,
    ewma_connect_us: AtomicU64,
}

impl Default for DirectAccelerator {
    fn default() -> Self {
        Self::new()
    }
}

impl DirectAccelerator {
    pub fn new() -> Self {
        Self::with_hedge_delay(Duration::from_millis(DIRECT_HEDGE_DELAY_MS))
    }

    pub fn with_hedge_delay(hedge_delay: Duration) -> Self {
        Self {
            dns_cache: RwLock::new(HashMap::new()),
            hedge_delay,
            started_at: Instant::now(),
            dns_hits: AtomicU64::new(0),
            dns_misses: AtomicU64::new(0),
            hedged_wins: AtomicU64::new(0),
            streams_opened: AtomicU64::new(0),
            failed_dials: AtomicU64::new(0),
            bytes_tx: AtomicU64::new(0),
            bytes_rx: AtomicU64::new(0),
            ewma_connect_us: AtomicU64::new(0),
        }
    }

    pub fn metrics(&self) -> DirectMetrics {
        let connect_ms = self.ewma_connect_us.load(Ordering::Relaxed) as f64 / 1000.0;
        DirectMetrics {
            mode: "direct".to_string(),
            live_carriers: 1,
            healthy_carriers: 1,
            target_carriers: 1,
            avg_rtt_ms: (connect_ms * 10.0).round() / 10.0,
            hedged_failovers: self.hedged_wins.load(Ordering::Relaxed),
            dns_cache_hits: self.dns_hits.load(Ordering::Relaxed),
            dns_cache_misses: self.dns_misses.load(Ordering::Relaxed),
            total_streams_opened: self.streams_opened.load(Ordering::Relaxed),
            failed_dials: self.failed_dials.load(Ordering::Relaxed),
            bytes_tx: self.bytes_tx.load(Ordering::Relaxed),
            bytes_rx: self.bytes_rx.load(Ordering::Relaxed),
            uptime_secs: self.started_at.elapsed().as_secs(),
        }
    }

    pub fn diagnostic_bundle(&self) -> serde_json::Value {
        serde_json::json!({
            "schema": "skymux-diagnostics-v1",
            "mode": "direct",
            "metrics": self.metrics(),
            "notes": "Standalone Direct Mode (local DNS cache + hedged direct TCP dialing, no relay)."
        })
    }

    async fn resolve_cached(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>> {
        if let Ok(ip) = host.parse::<IpAddr>() {
            return Ok(vec![SocketAddr::new(ip, port)]);
        }
        let key = (host.to_ascii_lowercase(), port);
        let now = Instant::now();
        {
            let guard = self.dns_cache.read().await;
            if let Some(entry) = guard.get(&key) {
                if entry.expires_at > now && !entry.addrs.is_empty() {
                    self.dns_hits.fetch_add(1, Ordering::Relaxed);
                    return Ok(entry.addrs.clone());
                }
            }
        }

        self.dns_misses.fetch_add(1, Ordering::Relaxed);
        let addrs: Vec<SocketAddr> =
            tokio::time::timeout(Duration::from_secs(6), lookup_host((host, port)))
                .await
                .map_err(|_| anyhow!("DNS lookup timed out for {host}:{port}"))??
                .collect();
        if addrs.is_empty() {
            return Err(anyhow!(
                "DNS lookup returned no addresses for {host}:{port}"
            ));
        }

        let mut guard = self.dns_cache.write().await;
        if guard.len() >= DIRECT_DNS_MAX_ENTRIES {
            guard.retain(|_, v| v.expires_at > now);
            if guard.len() >= DIRECT_DNS_MAX_ENTRIES {
                if let Some(oldest_key) = guard
                    .iter()
                    .min_by_key(|(_, v)| v.expires_at)
                    .map(|(k, _)| k.clone())
                {
                    guard.remove(&oldest_key);
                }
            }
        }
        guard.insert(
            key,
            CachedDns {
                addrs: addrs.clone(),
                expires_at: now + Duration::from_secs(DIRECT_DNS_TTL_SECS),
            },
        );
        Ok(addrs)
    }

    fn record_connect_sample(&self, elapsed: Duration) {
        let sample_us = elapsed.as_micros().min(u64::MAX as u128) as u64;
        let prev = self.ewma_connect_us.load(Ordering::Relaxed);
        let next = if prev == 0 {
            sample_us
        } else {
            (prev * 3 + sample_us) / 4
        };
        self.ewma_connect_us.store(next, Ordering::Relaxed);
    }

    /// Connect directly to `host:port` with a hedged second TCP attempt after `hedge_delay`.
    pub async fn dial_hedged(&self, host: &str, port: u16) -> Result<TcpStream> {
        let start = Instant::now();
        let addrs = match self.resolve_cached(host, port).await {
            Ok(a) => a,
            Err(e) => {
                self.failed_dials.fetch_add(1, Ordering::Relaxed);
                return Err(e);
            }
        };

        let primary = addrs[0];
        let secondary = if addrs.len() > 1 { addrs[1] } else { addrs[0] };
        let timeout = Duration::from_secs(DIRECT_DIAL_TIMEOUT_SECS);
        let hedge_delay = self.hedge_delay;

        let mut p_fut = Box::pin(tokio::time::timeout(timeout, TcpStream::connect(primary)));
        let res = tokio::select! {
            r = &mut p_fut => {
                match r {
                    Ok(Ok(stream)) => Ok((stream, false)),
                    _ => {
                        // Primary failed fast; try secondary immediately.
                        match tokio::time::timeout(timeout, TcpStream::connect(secondary)).await {
                            Ok(Ok(stream)) => Ok((stream, true)),
                            Ok(Err(e)) => Err(anyhow!("direct connect to {host}:{port} failed: {e}")),
                            Err(_) => Err(anyhow!("direct connect to {host}:{port} timed out")),
                        }
                    }
                }
            }
            _ = tokio::time::sleep(hedge_delay) => {
                let s_fut = tokio::time::timeout(timeout, TcpStream::connect(secondary));
                tokio::pin!(s_fut);
                tokio::select! {
                    r = &mut p_fut => {
                        match r {
                            Ok(Ok(stream)) => Ok((stream, false)),
                            _ => match s_fut.await {
                                Ok(Ok(stream)) => Ok((stream, true)),
                                Ok(Err(e)) => Err(anyhow!("direct connect to {host}:{port} failed: {e}")),
                                Err(_) => Err(anyhow!("direct connect to {host}:{port} timed out")),
                            }
                        }
                    }
                    r = &mut s_fut => {
                        match r {
                            Ok(Ok(stream)) => Ok((stream, true)),
                            _ => match p_fut.await {
                                Ok(Ok(stream)) => Ok((stream, false)),
                                Ok(Err(e)) => Err(anyhow!("direct connect to {host}:{port} failed: {e}")),
                                Err(_) => Err(anyhow!("direct connect to {host}:{port} timed out")),
                            }
                        }
                    }
                }
            }
        };

        match res {
            Ok((stream, hedge_won)) => {
                let _ = stream.set_nodelay(true);
                self.streams_opened.fetch_add(1, Ordering::Relaxed);
                if hedge_won {
                    self.hedged_wins.fetch_add(1, Ordering::Relaxed);
                }
                self.record_connect_sample(start.elapsed());
                Ok(stream)
            }
            Err(e) => {
                self.failed_dials.fetch_add(1, Ordering::Relaxed);
                Err(e)
            }
        }
    }

    async fn bridge(&self, mut client: TcpStream, mut upstream: TcpStream) {
        if let Ok((tx, rx)) = tokio::io::copy_bidirectional(&mut client, &mut upstream).await {
            self.bytes_tx.fetch_add(tx, Ordering::Relaxed);
            self.bytes_rx.fetch_add(rx, Ordering::Relaxed);
        }
    }
}

pub async fn run_direct_listeners(
    accel: Arc<DirectAccelerator>,
    socks_listen: String,
    http_listen: String,
) -> Result<()> {
    let socks_listener = TcpListener::bind(&socks_listen).await?;
    let http_listener = TcpListener::bind(&http_listen).await?;
    let conn_sem = Arc::new(Semaphore::new(DIRECT_MAX_CONNS));

    info!(
        socks = %socks_listen,
        http = %http_listen,
        "SkyMux Direct Mode listeners active (local DNS cache + hedged TCP dialing)"
    );

    let s_accel = accel.clone();
    let s_sem = conn_sem.clone();
    let socks_task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = socks_listener.accept().await else {
                continue;
            };
            let Ok(permit) = s_sem.clone().try_acquire_owned() else {
                drop(stream);
                continue;
            };
            let a = s_accel.clone();
            tokio::spawn(async move {
                let _permit = permit;
                if let Err(e) = handle_direct_socks5(stream, a).await {
                    debug!(error = %e, "direct socks5 stream ended");
                }
            });
        }
    });

    let h_accel = accel;
    let h_sem = conn_sem;
    let http_task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = http_listener.accept().await else {
                continue;
            };
            let Ok(permit) = h_sem.clone().try_acquire_owned() else {
                drop(stream);
                continue;
            };
            let a = h_accel.clone();
            tokio::spawn(async move {
                let _permit = permit;
                if let Err(e) = handle_direct_http_proxy(stream, a).await {
                    debug!(error = %e, "direct http proxy stream ended");
                }
            });
        }
    });

    tokio::try_join!(socks_task, http_task)?;
    Ok(())
}

async fn handle_direct_socks5(mut stream: TcpStream, accel: Arc<DirectAccelerator>) -> Result<()> {
    let _ = stream.set_nodelay(true);
    let mut head = [0u8; 2];
    stream.read_exact(&mut head).await?;
    if head[0] != 0x05 {
        return Err(anyhow!("not SOCKS5"));
    }
    let mut methods = vec![0u8; head[1] as usize];
    stream.read_exact(&mut methods).await?;
    stream.write_all(&[0x05, 0x00]).await?;

    let mut req = [0u8; 4];
    stream.read_exact(&mut req).await?;
    if req[0] != 0x05 || req[1] != 0x01 {
        let _ = stream
            .write_all(&[0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await;
        return Err(anyhow!("unsupported SOCKS5 cmd"));
    }
    let host = match req[3] {
        0x01 => {
            let mut b = [0u8; 4];
            stream.read_exact(&mut b).await?;
            Ipv4Addr::from(b).to_string()
        }
        0x03 => {
            let mut len = [0u8; 1];
            stream.read_exact(&mut len).await?;
            let mut domain = vec![0u8; len[0] as usize];
            stream.read_exact(&mut domain).await?;
            String::from_utf8(domain)?
        }
        0x04 => {
            let mut b = [0u8; 16];
            stream.read_exact(&mut b).await?;
            Ipv6Addr::from(b).to_string()
        }
        _ => return Err(anyhow!("unsupported SOCKS5 atyp")),
    };
    let mut port_b = [0u8; 2];
    stream.read_exact(&mut port_b).await?;
    let port = u16::from_be_bytes(port_b);

    let upstream = match accel.dial_hedged(&host, port).await {
        Ok(u) => u,
        Err(e) => {
            let _ = stream
                .write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            return Err(e);
        }
    };
    stream
        .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await?;
    accel.bridge(stream, upstream).await;
    Ok(())
}

async fn handle_direct_http_proxy(stream: TcpStream, accel: Arc<DirectAccelerator>) -> Result<()> {
    let _ = stream.set_nodelay(true);
    let mut reader = BufReader::new(stream);
    let mut req_line = String::new();
    let n =
        tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut req_line)).await??;
    if n == 0 {
        return Ok(());
    }
    let parts: Vec<&str> = req_line.split_whitespace().collect();
    if parts.len() < 3 {
        return Err(anyhow!("malformed HTTP proxy request"));
    }
    let method = parts[0];
    let target = parts[1];
    let version = parts[2];

    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        let read =
            tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut line)).await??;
        if read == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if headers.len() >= 128 {
            return Err(anyhow!("too many HTTP headers"));
        }
        headers.push(line);
    }

    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = parse_host_port(target, 443)?;
        let upstream = match accel.dial_hedged(&host, port).await {
            Ok(u) => u,
            Err(e) => {
                let mut client = reader.into_inner();
                let _ = client
                    .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
                return Err(e);
            }
        };
        let mut client = reader.into_inner();
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await?;
        accel.bridge(client, upstream).await;
        return Ok(());
    }

    // Plain HTTP absolute-URI proxy request (e.g. http://example.com/path)
    let stripped = target
        .strip_prefix("http://")
        .ok_or_else(|| anyhow!("unsupported HTTP proxy target: {target}"))?;
    let (authority, path) = match stripped.find('/') {
        Some(idx) => (&stripped[..idx], &stripped[idx..]),
        None => (stripped, "/"),
    };
    let (host, port) = parse_host_port(authority, 80)?;
    let mut upstream = accel.dial_hedged(&host, port).await?;

    let mut out = format!("{method} {path} {version}\r\n");
    for h in headers {
        let lower = h.to_ascii_lowercase();
        if lower.starts_with("proxy-connection:") || lower.starts_with("proxy-authorization:") {
            continue;
        }
        out.push_str(&h);
    }
    out.push_str("\r\n");
    upstream.write_all(out.as_bytes()).await?;
    let buffered = reader.buffer().to_vec();
    if !buffered.is_empty() {
        upstream.write_all(&buffered).await?;
    }
    let client = reader.into_inner();
    accel.bridge(client, upstream).await;
    Ok(())
}

fn parse_host_port(raw: &str, default_port: u16) -> Result<(String, u16)> {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        let end = rest
            .find(']')
            .ok_or_else(|| anyhow!("invalid IPv6 host: {raw}"))?;
        let host = rest[..end].to_string();
        let after = &rest[end + 1..];
        let port = if let Some(p) = after.strip_prefix(':') {
            p.parse::<u16>()?
        } else {
            default_port
        };
        return Ok((host, port));
    }
    if let Some((h, p)) = trimmed.rsplit_once(':') {
        if let Ok(port) = p.parse::<u16>() {
            return Ok((h.to_string(), port));
        }
    }
    Ok((trimmed.to_string(), default_port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn direct_accelerator_caches_dns_and_bridges_http_connect() {
        // Spin up a tiny local echo server.
        let echo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_addr = echo_listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = echo_listener.accept().await {
                let mut buf = [0u8; 64];
                if let Ok(n) = s.read(&mut buf).await {
                    let _ = s.write_all(&buf[..n]).await;
                }
            }
        });

        let accel = Arc::new(DirectAccelerator::new());
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let a_clone = accel.clone();
        tokio::spawn(async move {
            if let Ok((s, _)) = proxy_listener.accept().await {
                let _ = handle_direct_http_proxy(s, a_clone).await;
            }
        });

        // Connect through HTTP CONNECT to localhost:<echo_port>
        let mut client = TcpStream::connect(proxy_addr).await.unwrap();
        let req = format!(
            "CONNECT localhost:{} HTTP/1.1\r\nHost: localhost:{}\r\n\r\n",
            echo_addr.port(),
            echo_addr.port()
        );
        client.write_all(req.as_bytes()).await.unwrap();
        let mut resp_buf = [0u8; 64];
        let n = client.read(&mut resp_buf).await.unwrap();
        let resp_str = String::from_utf8_lossy(&resp_buf[..n]);
        assert!(resp_str.contains("200 Connection Established"));

        client.write_all(b"ping-direct").await.unwrap();
        let mut echo_buf = [0u8; 64];
        let en = client.read(&mut echo_buf).await.unwrap();
        assert_eq!(&echo_buf[..en], b"ping-direct");

        // Second DNS resolution for localhost should hit the cache.
        let _ = accel
            .resolve_cached("localhost", echo_addr.port())
            .await
            .unwrap();
        let m = accel.metrics();
        assert_eq!(m.mode, "direct");
        assert_eq!(m.total_streams_opened, 1);
        assert!(m.dns_cache_hits >= 1);
    }
}
