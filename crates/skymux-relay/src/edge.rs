use crate::config::RelayConfig;
use crate::dns::DnsCache;
use anyhow::{anyhow, Result};
use bytes::Bytes;
use rustls::ClientConfig;
use skymux_proto::{parse_server_name, EdgeRequest, EgressPolicy, Frame, FrameType};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_rustls::TlsConnector;

pub(crate) fn edge_error_frame(sid: u32, status: u16, msg: &str) -> Frame {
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
pub(crate) fn select_allowed_addr(
    addrs: &[SocketAddr],
    policy: &EgressPolicy,
) -> Result<SocketAddr> {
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

pub(crate) async fn run_edge_request(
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

    let max_resp = config.effective_max_edge_response_bytes();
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dns::build_edge_tls_config;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    #[test]
    fn edge_request_rejects_crlf_and_control_chars_and_strips_framing_headers() {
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

        let bad_method = EdgeRequest {
            method: "GET /admin HTTP/1.1\r\nX-Injected: 1".to_string(),
            url: "http://example.com/".to_string(),
            headers: vec![],
            body: vec![],
        };
        assert!(build_edge_http_request(&bad_method).is_err());

        let bad_path = EdgeRequest {
            method: "GET".to_string(),
            url: "http://example.com/ok\r\nX-Smuggle: yes".to_string(),
            headers: vec![],
            body: vec![],
        };
        assert!(build_edge_http_request(&bad_path).is_err());

        let bad_host = EdgeRequest {
            method: "GET".to_string(),
            url: "http://example.com\r\nX-Host: bad/path".to_string(),
            headers: vec![],
            body: vec![],
        };
        assert!(build_edge_http_request(&bad_host).is_err());

        let bad_hdr_name = EdgeRequest {
            method: "GET".to_string(),
            url: "http://example.com/".to_string(),
            headers: vec![("X-Bad\r\nInjected".to_string(), "v".to_string())],
            body: vec![],
        };
        assert!(build_edge_http_request(&bad_hdr_name).is_err());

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

        let public = vec![
            "93.184.216.34:443".parse().unwrap(),
            "1.1.1.1:443".parse().unwrap(),
        ];
        assert_eq!(
            select_allowed_addr(&public, &policy).unwrap(),
            "93.184.216.34:443".parse().unwrap()
        );

        let mixed_loopback = vec![
            "93.184.216.34:443".parse().unwrap(),
            "127.0.0.1:443".parse().unwrap(),
        ];
        assert!(select_allowed_addr(&mixed_loopback, &policy).is_err());

        let mixed_metadata = vec![
            "1.1.1.1:80".parse().unwrap(),
            "169.254.169.254:80".parse().unwrap(),
        ];
        assert!(select_allowed_addr(&mixed_metadata, &policy).is_err());

        let mixed_nat64 = vec![
            "1.1.1.1:443".parse().unwrap(),
            "[64:ff9b::10.0.0.1]:443".parse().unwrap(),
        ];
        assert!(select_allowed_addr(&mixed_nat64, &policy).is_err());

        let mixed_bench = vec![
            "1.1.1.1:443".parse().unwrap(),
            "198.18.0.1:443".parse().unwrap(),
        ];
        assert!(select_allowed_addr(&mixed_bench, &policy).is_err());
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
}
