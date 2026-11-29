use anyhow::{anyhow, Result};
use skymux_core::{CarrierPool, MuxStream, StreamEvent};
use skymux_proto::MAX_CHUNK_LEN;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tracing::{debug, info};

#[derive(Debug, Clone)]
pub struct ClientListenConfig {
    pub socks_listen: String,
    pub http_listen: String,
    pub control_listen: Option<String>,
}

impl Default for ClientListenConfig {
    fn default() -> Self {
        Self {
            socks_listen: "127.0.0.1:1080".to_string(),
            http_listen: "127.0.0.1:8080".to_string(),
            control_listen: Some("127.0.0.1:19840".to_string()),
        }
    }
}

pub async fn run_client_listeners(pool: Arc<CarrierPool>, cfg: ClientListenConfig) -> Result<()> {
    let socks_listener = TcpListener::bind(&cfg.socks_listen).await?;
    let http_listener = TcpListener::bind(&cfg.http_listen).await?;

    info!(
        socks = %cfg.socks_listen,
        http = %cfg.http_listen,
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

    let control_task = if let Some(ctrl_addr) = cfg.control_listen {
        let ctrl_listener = TcpListener::bind(&ctrl_addr).await?;
        let p_ctrl = pool.clone();
        Some(tokio::spawn(async move {
            loop {
                match ctrl_listener.accept().await {
                    Ok((stream, _)) => {
                        let p = p_ctrl.clone();
                        tokio::spawn(async move {
                            let _ = handle_control_http(stream, p).await;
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
    let parts: Vec<&str> = req_line.trim().split_whitespace().collect();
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
        let first_n = match tokio::time::timeout(Duration::from_secs(5), l_rd.read(&mut first_buf)).await {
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
                if let Ok(mut backup) = pool.open_stream_excluding(host, port, mux.carrier_id()).await {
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
            let avg_rtt = pool.avg_rtt_ms().await;
            let hedge_after = Duration::from_millis((avg_rtt * 2.2).clamp(400.0, 1750.0) as u64);
            match tokio::time::timeout(hedge_after, mux.recv()).await {
                Ok(Some(StreamEvent::Data(d))) => {
                    l_wr.write_all(&d).await?;
                }
                Ok(Some(StreamEvent::Fin)) => {
                    let _ = l_wr.shutdown().await;
                    return Ok(());
                }
                Ok(Some(StreamEvent::Rst)) | Ok(None) => {
                    // Primary carrier died cleanly before first byte — fail over!
                    if let Ok(mut backup) = pool.open_stream_excluding(host, port, mux.carrier_id()).await {
                        pool.record_hedged_failover();
                        if backup.send_data(first_slice).await.is_ok() {
                            mux = backup;
                        } else {
                            return Ok(());
                        }
                    } else {
                        return Ok(());
                    }
                }
                Err(_) => {
                    // Primary carrier stalled before ServerHello (likely blackhole)! Race a backup carrier.
                    if let Ok(mut backup) = pool.open_stream_excluding(host, port, mux.carrier_id()).await {
                        pool.record_hedged_failover();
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
                                    // Primary died/evicted while backup is in flight: promote backup!
                                    mux = backup;
                                    match mux.recv().await {
                                        Some(StreamEvent::Data(d)) => { l_wr.write_all(&d).await?; }
                                        Some(StreamEvent::Fin) => { let _ = l_wr.shutdown().await; return Ok(()); }
                                        _ => return Ok(()),
                                    }
                                }
                                Winner::Backup(Some(StreamEvent::Data(d))) => {
                                    mux.send_rst().await;
                                    mux = backup;
                                    l_wr.write_all(&d).await?;
                                }
                                Winner::Backup(Some(StreamEvent::Fin)) => {
                                    mux.send_rst().await;
                                    let _ = l_wr.shutdown().await;
                                    return Ok(());
                                }
                                Winner::Backup(_) => {
                                    // Backup failed; continue waiting on primary
                                    match mux.recv().await {
                                        Some(StreamEvent::Data(d)) => { l_wr.write_all(&d).await?; }
                                        Some(StreamEvent::Fin) => { let _ = l_wr.shutdown().await; return Ok(()); }
                                        _ => return Ok(()),
                                    }
                                }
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

async fn handle_control_http(mut stream: TcpStream, pool: Arc<CarrierPool>) -> Result<()> {
    let mut buf = [0u8; 1024];
    let n = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut buf)).await??;
    if n == 0 {
        return Ok(());
    }
    let req = String::from_utf8_lossy(&buf[..n]);
    let path = req
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("/");

    let (status, body) = match path {
        "/health" => ("200 OK", "{\"ok\":true}\n".to_string()),
        "/status" | "/metrics" | "/" => {
            let m = pool.metrics().await;
            ("200 OK", serde_json::to_string_pretty(&m)?)
        }
        _ => ("404 Not Found", "{\"error\":\"not found\"}\n".to_string()),
    };

    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(resp.as_bytes()).await?;
    Ok(())
}
