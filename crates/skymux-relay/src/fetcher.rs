use crate::config::RelayConfig;
use crate::dns::DnsCache;
use crate::origin::{OriginRequest, Upstream, READ_TIMEOUT};
use crate::owner::Owner;
use crate::places::Place;
use anyhow::{anyhow, Result};
use bytes::Bytes;
use skymux_net::EgressPolicy;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

/// The largest answer kept from a website, whatever the caller allows.
const MAX_ANSWER_BYTES: usize = 4 * 1024 * 1024;

/// What to ask a website for.
pub(crate) struct WebRequest {
    pub(crate) method: String,
    pub(crate) url: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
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

fn parse_url(url: &str) -> Result<(bool, String, u16, String)> {
    if url.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(anyhow!(
            "invalid control or whitespace character in web address"
        ));
    }
    let (https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(anyhow!("unsupported URL scheme in web request"));
    };
    let (hostport, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_string()),
        None => (rest, "/".to_string()),
    };
    if hostport.is_empty() || hostport.contains('@') {
        return Err(anyhow!("invalid host authority in web address"));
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
                    .map_err(|_| anyhow!("invalid port in web address"))?;
                (h.to_string(), port)
            } else {
                return Err(anyhow!("malformed IPv6 host authority in web address"));
            }
        } else {
            return Err(anyhow!("unterminated IPv6 literal in web address"));
        }
    } else if let Some((h, p)) = hostport.rsplit_once(':') {
        let port = p
            .parse::<u16>()
            .map_err(|_| anyhow!("invalid port in web address"))?;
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
        return Err(anyhow!("invalid host in web address"));
    }
    if !path.starts_with('/') || path.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(anyhow!("invalid path in web address"));
    }
    Ok((https, host, port, path))
}

pub(crate) fn build_http_request(req: &WebRequest) -> Result<OriginRequest> {
    if req.method.len() > 32 || !is_http_token(&req.method) {
        return Err(anyhow!("invalid HTTP method in web request"));
    }
    let (https, host, port, path) = parse_url(&req.url)?;
    let host_header = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.clone()
    };
    let mut raw_req = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\n",
        req.method, path, host_header
    );
    for (k, v) in &req.headers {
        if !is_http_token(k) {
            return Err(anyhow!("invalid HTTP header name in web request"));
        }
        if !is_valid_header_value(v) {
            return Err(anyhow!("invalid HTTP header value in web request"));
        }
        let lk = k.to_ascii_lowercase();
        if matches!(
            lk.as_str(),
            "host"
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
        host_header,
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
    pub(crate) upstream: Arc<Upstream>,
    /// Who asked, if this relay knows.
    pub(crate) owner: Option<Owner>,
}

impl OriginFetcher {
    /// The complete response to `req`, which may be gzip, or the HTTP status and message that
    /// explain the failure. The `place`, if any, hears when the answer begins.
    pub(crate) async fn fetch_gzip(
        &self,
        req: &WebRequest,
        max_bytes: usize,
        place: Option<Arc<Place>>,
    ) -> Result<Bytes, (u16, String)> {
        let mut origin_req = build_http_request(req).map_err(|e| (400, e.to_string()))?;
        origin_req.place = place;
        let origin_req = origin_req.accepting_gzip();
        let max_bytes = max_bytes.min(MAX_ANSWER_BYTES);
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
            .fetch(&origin_req, &addrs, max_bytes)
            .await
            .map(Bytes::from)
            .map_err(|e| (502, e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dns::web_upstream;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn requests_reject_crlf_and_control_chars_and_strips_framing_headers() {
        let valid = WebRequest {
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
        let built = build_http_request(&valid).unwrap();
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

        let bad_method = WebRequest {
            method: "GET /admin HTTP/1.1\r\nX-Injected: 1".to_string(),
            url: "http://example.com/".to_string(),
            headers: vec![],
            body: vec![],
        };
        assert!(build_http_request(&bad_method).is_err());

        let bad_path = WebRequest {
            method: "GET".to_string(),
            url: "http://example.com/ok\r\nX-Smuggle: yes".to_string(),
            headers: vec![],
            body: vec![],
        };
        assert!(build_http_request(&bad_path).is_err());

        let bad_host = WebRequest {
            method: "GET".to_string(),
            url: "http://example.com\r\nX-Host: bad/path".to_string(),
            headers: vec![],
            body: vec![],
        };
        assert!(build_http_request(&bad_host).is_err());

        let bad_hdr_name = WebRequest {
            method: "GET".to_string(),
            url: "http://example.com/".to_string(),
            headers: vec![("X-Bad\r\nInjected".to_string(), "v".to_string())],
            body: vec![],
        };
        assert!(build_http_request(&bad_hdr_name).is_err());

        let bad_hdr_val = WebRequest {
            method: "GET".to_string(),
            url: "http://example.com/".to_string(),
            headers: vec![(
                "X-Test".to_string(),
                "ok\r\nTransfer-Encoding: chunked".to_string(),
            )],
            body: vec![],
        };
        assert!(build_http_request(&bad_hdr_val).is_err());

        let nul_hdr_val = WebRequest {
            method: "GET".to_string(),
            url: "http://example.com/".to_string(),
            headers: vec![("X-Test".to_string(), "ok\0bad".to_string())],
            body: vec![],
        };
        assert!(build_http_request(&nul_hdr_val).is_err());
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
    async fn too_large_answers_and_smuggled_headers_are_refused() {
        let site = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = site.local_addr().unwrap();
        let visits = Arc::new(AtomicUsize::new(0));
        let counted = visits.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = site.accept().await {
                counted.fetch_add(1, Ordering::Relaxed);
                let _ = sock.read(&mut [0; 1024]).await;
                let head = "HTTP/1.1 200 OK\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n";
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&[b'A'; 4096]).await;
            }
        });
        let fetcher = OriginFetcher {
            config: Arc::new(RelayConfig {
                egress_policy: EgressPolicy {
                    allow_loopback: true,
                    ..EgressPolicy::default()
                },
                ..RelayConfig::default()
            }),
            dns_cache: Arc::new(DnsCache::new(60, 16)),
            upstream: web_upstream().unwrap(),
            owner: None,
        };
        let ask = |value: &str| WebRequest {
            method: "GET".to_string(),
            url: format!("http://{address}/big"),
            headers: vec![("X-Test".to_string(), value.to_string())],
            body: vec![],
        };
        let smuggled = ask("1\r\nX-Injected: 2");
        let refused = fetcher.fetch_gzip(&smuggled, 8192, None).await;
        assert_eq!(refused.unwrap_err().0, 400);
        assert_eq!(visits.load(Ordering::Relaxed), 0);
        assert!(fetcher.fetch_gzip(&ask("1"), 8192, None).await.is_ok());
        let (status, why) = fetcher.fetch_gzip(&ask("1"), 512, None).await.unwrap_err();
        assert_eq!(status, 502);
        assert!(why.contains("exceeded maximum allowed size"), "{why}");
    }
}
