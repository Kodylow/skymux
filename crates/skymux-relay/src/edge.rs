use crate::config::RelayConfig;
use crate::dns::DnsCache;
use crate::origin::{EdgeUpstream, OriginRequest, Way, READ_TIMEOUT};
use crate::owner::Owner;
use crate::places::Place;
use anyhow::{anyhow, Result};
use bytes::Bytes;
use skymux_net::{EgressPolicy, Head};
use skymux_proto::{EdgeRequest, Frame, FrameType};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// On web text, level 9 output is 8 to 11% smaller than level 3 for about 1 ms more CPU per 100 KB.
/// The satellite hop is thousands of times slower than that, so the bytes are worth it.
const ZSTD_LEVEL: i32 = 9;
/// Larger responses are compressed off the async workers, so they cannot delay other streams.
const INLINE_COMPRESS_MAX_BYTES: usize = 64 * 1024;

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

pub(crate) fn build_edge_http_request(req: &EdgeRequest) -> Result<OriginRequest> {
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
        "{} {} HTTP/1.1\r\nHost: {}\r\n",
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
    let mut bytes = raw_req.into_bytes();
    bytes.extend_from_slice(&req.body);
    Ok(OriginRequest {
        https,
        host,
        port,
        host_header: origin_host_header,
        bytes,
        is_head: req.method == "HEAD",
        replayable: req.body.is_empty()
            && matches!(req.method.as_str(), "GET" | "HEAD" | "OPTIONS"),
        authenticated: req
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("authorization")),
        read_timeout: READ_TIMEOUT,
        place: None,
    })
}

/// Every resolved IP address for a target host must satisfy the egress policy.
pub(crate) fn check_allowed_addrs(addrs: &[SocketAddr], policy: &EgressPolicy) -> Result<()> {
    if addrs.is_empty() {
        return Err(anyhow!("no resolved addresses"));
    }
    for addr in addrs {
        policy.check_addr(*addr)?;
    }
    Ok(())
}

/// Loads things from websites. Every request goes through the egress policy.
#[derive(Clone)]
pub(crate) struct OriginFetcher {
    pub(crate) config: Arc<RelayConfig>,
    pub(crate) dns_cache: Arc<DnsCache>,
    pub(crate) upstream: Arc<EdgeUpstream>,
    /// Who asked, if this relay knows.
    pub(crate) owner: Option<Owner>,
}

impl OriginFetcher {
    /// The complete response to `req`, or the HTTP status and message that explain the failure.
    pub(crate) async fn fetch(
        &self,
        req: &EdgeRequest,
        max_bytes: usize,
    ) -> Result<Bytes, (u16, String)> {
        let origin_req = build_edge_http_request(req).map_err(|e| (400, e.to_string()))?;
        self.send(origin_req, max_bytes).await
    }

    /// The same for a caller that unpacks gzip. The `place`, if any, hears when the answer begins.
    pub(crate) async fn fetch_gzip(
        &self,
        req: &EdgeRequest,
        max_bytes: usize,
        place: Option<Arc<Place>>,
    ) -> Result<Bytes, (u16, String)> {
        let mut origin_req = build_edge_http_request(req).map_err(|e| (400, e.to_string()))?;
        origin_req.place = place;
        self.send(origin_req.accepting_gzip(), max_bytes).await
    }

    async fn send(
        &self,
        origin_req: OriginRequest,
        max_bytes: usize,
    ) -> Result<Bytes, (u16, String)> {
        let max_bytes = max_bytes.min(self.config.effective_max_edge_response_bytes());
        #[cfg(target_os = "linux")]
        if self.config.in_enclave {
            let way = Way::Bridge(&origin_req.host, origin_req.port);
            let answer = self.upstream.fetch(&origin_req, way, max_bytes);
            return answer
                .await
                .map(Bytes::from)
                .map_err(|e| (502, e.to_string()));
        }
        let (host, port) = (&origin_req.host, origin_req.port);
        let resolve = self.dns_cache.resolve_for(self.owner.as_ref(), host, port);
        let addrs = tokio::time::timeout(Duration::from_secs(6), resolve)
            .await
            .map_err(|_| (504, "DNS lookup timed out".to_string()))?
            .map_err(|e| (502, format!("DNS failed: {e}")))?;
        // Checked on every request, cached answer or not, before any address or idle connection
        // is used.
        check_allowed_addrs(&addrs, &self.config.egress_policy)
            .map_err(|_| (403, "blocked by relay SSRF egress policy".to_string()))?;
        self.upstream
            .fetch(&origin_req, Way::Direct(&addrs), max_bytes)
            .await
            .map(Bytes::from)
            .map_err(|e| (502, e.to_string()))
    }
}

pub(crate) async fn run_edge_request(
    sid: u32,
    payload: Bytes,
    origin: OriginFetcher,
    hi_tx: mpsc::Sender<Frame>,
) {
    let deadline = Duration::from_secs(origin.config.edge_request_timeout_secs.max(1));
    let answer = async {
        let result = match serde_json::from_slice::<EdgeRequest>(&payload) {
            Ok(req) => origin.fetch(&req, usize::MAX).await,
            Err(e) => Err((400, format!("bad edge request: {e}"))),
        };
        let frame = match result {
            Ok(resp) => compress_response(sid, resp).await,
            Err((status, msg)) => edge_error_frame(sid, status, &msg),
        };
        let _ = hi_tx.send(frame).await;
    };
    if tokio::time::timeout(deadline, answer).await.is_err() {
        let _ = hi_tx.try_send(edge_error_frame(sid, 504, "edge request timed out"));
    }
}

/// Media, fonts and archives that zstd cannot shrink further, or a body the origin encoded itself.
fn is_already_compressed(resp: &[u8]) -> bool {
    Head::parse(resp).is_some_and(|head| {
        head.headers().any(|(name, value)| {
            let value = value.to_ascii_lowercase();
            match name.to_ascii_lowercase().as_str() {
                "content-encoding" => value != "identity",
                "content-type" => {
                    let raw_image = ["image/svg", "image/bmp", "image/x-icon", "image/vnd"];
                    (value.starts_with("image/") && !raw_image.iter().any(|t| value.starts_with(t)))
                        || [
                            "video/",
                            "audio/",
                            "font/woff",
                            "application/font-woff",
                            "application/zip",
                            "application/gzip",
                        ]
                        .iter()
                        .any(|t| value.starts_with(t))
                }
                _ => false,
            }
        })
    })
}

async fn compress_response(sid: u32, resp: Bytes) -> Frame {
    if resp.len() < 256 || is_already_compressed(&resp) {
        return Frame::new(FrameType::EdgeResp, sid, resp);
    }
    let compressed = if resp.len() <= INLINE_COMPRESS_MAX_BYTES {
        zstd::bulk::compress(&resp, ZSTD_LEVEL).ok()
    } else {
        let raw = resp.clone();
        tokio::task::spawn_blocking(move || zstd::bulk::compress(&raw, ZSTD_LEVEL).ok())
            .await
            .ok()
            .flatten()
    };
    match compressed {
        Some(c) if c.len() + 16 < resp.len() => {
            Frame::new(FrameType::EdgeRespZstd, sid, Bytes::from(c))
        }
        _ => Frame::new(FrameType::EdgeResp, sid, resp),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dns::build_edge_tls_config;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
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
        let built = build_edge_http_request(&valid).unwrap();
        assert!(!built.https && !built.replayable);
        assert_eq!(built.host, "example.com");
        assert_eq!(built.port, 80);
        let raw_str = String::from_utf8(built.bytes).unwrap();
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
    fn one_forbidden_address_refuses_them_all() {
        let policy = EgressPolicy::default();

        let public = vec![
            "93.184.216.34:443".parse().unwrap(),
            "1.1.1.1:443".parse().unwrap(),
        ];
        assert!(check_allowed_addrs(&public, &policy).is_ok());

        let mixed_loopback = vec![
            "93.184.216.34:443".parse().unwrap(),
            "127.0.0.1:443".parse().unwrap(),
        ];
        assert!(check_allowed_addrs(&mixed_loopback, &policy).is_err());

        let mixed_metadata = vec![
            "1.1.1.1:80".parse().unwrap(),
            "169.254.169.254:80".parse().unwrap(),
        ];
        assert!(check_allowed_addrs(&mixed_metadata, &policy).is_err());

        let mixed_nat64 = vec![
            "1.1.1.1:443".parse().unwrap(),
            "[64:ff9b::10.0.0.1]:443".parse().unwrap(),
        ];
        assert!(check_allowed_addrs(&mixed_nat64, &policy).is_err());

        let mixed_bench = vec![
            "1.1.1.1:443".parse().unwrap(),
            "198.18.0.1:443".parse().unwrap(),
        ];
        assert!(check_allowed_addrs(&mixed_bench, &policy).is_err());
    }

    #[tokio::test]
    async fn compresses_text_but_leaves_encoded_media_alone() {
        let resp = |ctype: &str| {
            let mut raw = format!("HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\n\r\n").into_bytes();
            raw.extend(std::iter::repeat_n(b'a', 100 * 1024));
            Bytes::from(raw)
        };
        for text in ["text/html; charset=utf-8", "image/svg+xml"] {
            let raw = resp(text);
            let frame = compress_response(7, raw.clone()).await;
            assert_eq!(frame.frame_type, FrameType::EdgeRespZstd, "{text}");
            assert_eq!(
                zstd::bulk::decompress(&frame.payload, raw.len()).unwrap(),
                raw
            );
        }
        for media in ["image/webp", "font/woff2"] {
            let frame = compress_response(7, resp(media)).await;
            assert_eq!(frame.frame_type, FrameType::EdgeResp, "{media}");
        }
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
            OriginFetcher {
                config: cfg.clone(),
                dns_cache: dns.clone(),
                upstream: edge_tls.clone(),
                owner: None,
            },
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
            OriginFetcher {
                config: cfg,
                dns_cache: dns,
                upstream: edge_tls,
                owner: None,
            },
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
