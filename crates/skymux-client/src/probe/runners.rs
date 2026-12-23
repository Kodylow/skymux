use crate::auth::ProxyAuth;
use crate::config::{
    DEFAULT_PROBE_TIMEOUT, MAX_PROBE_REDIRECTS, MAX_PROBE_RESPONSE_BYTES, MAX_PROBE_ROUNDS,
};
use crate::probe::url::{
    parse_probe_url, resolve_and_validate_probe_target_with_deadline, ParsedProbeUrl,
};
use crate::probe::{build_pinned_edge_url, remaining_timeout, ProbeError};
use anyhow::{anyhow, Result};
use skymux_core::{scrub_endpoint_identifiers, AbProbeModeStats, AbProbeRun, CarrierPool};
use skymux_proto::EgressPolicy;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use zeroize::Zeroize;

struct ProbeResponse {
    bytes: usize,
    status: Option<u16>,
    location: Option<String>,
    relay_policy_blocked: bool,
    complete: bool,
}

impl ProbeResponse {
    /// Bytes received, but only for a whole 200 response. A relay that refuses a destination
    /// just closes the stream, which would otherwise look like a very fast page.
    fn require_success(&self) -> std::result::Result<usize, ProbeError> {
        match self.status {
            None if self.bytes == 0 => Err(ProbeError::Internal(
                "connection closed without a response".to_string(),
            )),
            None => Err(ProbeError::Internal("malformed response".to_string())),
            Some(200) if self.complete => Ok(self.bytes),
            Some(200) => Err(ProbeError::Internal(
                "response ended before it was complete".to_string(),
            )),
            Some(code) => Err(ProbeError::Internal(format!(
                "unexpected HTTP status {code}"
            ))),
        }
    }
}

/// Whether a response that ended with the connection holds all it promised. `head` is the start
/// of the response, `tail` its last bytes and `total` its full size.
fn is_complete_response(head: &[u8], tail: &[u8], total: usize) -> bool {
    let Some(header_end) = head.windows(4).position(|w| w == b"\r\n\r\n") else {
        return false;
    };
    let body_len = total - (header_end + 4);
    let text = String::from_utf8_lossy(&head[..header_end]);
    let header = |name: &str| {
        text.lines()
            .skip(1)
            .filter_map(|l| l.split_once(':'))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case(name))
            .map(|(_, v)| v.trim())
    };
    if header("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().ends_with("chunked")) {
        return tail.ends_with(b"0\r\n\r\n");
    }
    match header("content-length") {
        Some(v) => v.parse() == Ok(body_len),
        None => true,
    }
}

fn parse_http_status_and_location(head: &[u8]) -> (Option<u16>, Option<String>, bool) {
    let header_end = head
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(head.len());
    let text = String::from_utf8_lossy(&head[..header_end]);
    let mut lines = text.lines();
    let status = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok());
    let mut location = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("location") {
                location = Some(v.trim().to_string());
                break;
            }
        }
    }
    let body_preview = if header_end + 4 <= head.len() {
        String::from_utf8_lossy(&head[header_end + 4..])
    } else {
        std::borrow::Cow::Borrowed("")
    };
    let relay_policy_blocked =
        status == Some(403) && body_preview.contains("blocked by relay SSRF egress policy");
    (status, location, relay_policy_blocked)
}

async fn read_http_probe_response(
    s: &mut TcpStream,
    deadline: Instant,
) -> std::result::Result<ProbeResponse, ProbeError> {
    let mut buf = vec![0u8; 32 * 1024];
    let mut tail = Vec::new();
    let mut head_capture = Vec::with_capacity(4096);
    let mut total = 0usize;
    loop {
        let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
        let n = tokio::time::timeout(wait, s.read(&mut buf))
            .await
            .map_err(|_| ProbeError::Timeout("probe read timed out".to_string()))?
            .map_err(|e| ProbeError::Internal(format!("probe read failed: {e}")))?;
        if n == 0 {
            break;
        }
        if head_capture.len() < 16 * 1024 {
            let take = (16 * 1024 - head_capture.len()).min(n);
            head_capture.extend_from_slice(&buf[..take]);
        }
        tail.extend_from_slice(&buf[n.saturating_sub(5)..n]);
        tail.drain(..tail.len().saturating_sub(5));
        total = total.saturating_add(n);
        if total > MAX_PROBE_RESPONSE_BYTES {
            return Err(ProbeError::Internal(format!(
                "probe response exceeded limit ({MAX_PROBE_RESPONSE_BYTES} bytes)"
            )));
        }
    }
    let (status, location, relay_policy_blocked) = parse_http_status_and_location(&head_capture);
    Ok(ProbeResponse {
        bytes: total,
        status,
        location,
        relay_policy_blocked,
        complete: is_complete_response(&head_capture, &tail, total),
    })
}

fn is_redirect_status(status: Option<u16>) -> bool {
    matches!(status, Some(301 | 302 | 303 | 307 | 308))
}

pub(crate) async fn probe_http_direct_with_policy(
    initial: &ParsedProbeUrl,
    policy: &EgressPolicy,
    deadline: Instant,
) -> std::result::Result<usize, ProbeError> {
    let mut current = initial.clone();
    for hop in 0..=MAX_PROBE_REDIRECTS {
        let addrs =
            resolve_and_validate_probe_target_with_deadline(&current, policy, deadline).await?;
        let target_addr = addrs[0];
        let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
        let mut s = tokio::time::timeout(wait, TcpStream::connect(target_addr))
            .await
            .map_err(|_| ProbeError::Timeout("direct probe connect timed out".to_string()))?
            .map_err(|e| ProbeError::Internal(format!("direct probe connect failed: {e}")))?;
        let _ = s.set_nodelay(true);
        let req = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            current.path,
            current.host_header()
        );
        let write_wait = remaining_timeout(deadline, Duration::from_secs(8))?;
        tokio::time::timeout(write_wait, s.write_all(req.as_bytes()))
            .await
            .map_err(|_| ProbeError::Timeout("direct probe write timed out".to_string()))?
            .map_err(|e| ProbeError::Internal(format!("direct probe write failed: {e}")))?;
        let resp = read_http_probe_response(&mut s, deadline).await?;
        if is_redirect_status(resp.status) {
            if let Some(loc) = &resp.location {
                if hop == MAX_PROBE_REDIRECTS {
                    return Err(ProbeError::Blocked(format!(
                        "too many redirects (max {MAX_PROBE_REDIRECTS})"
                    )));
                }
                current = current.resolve_redirect(loc)?;
                continue;
            }
        }
        return resp.require_success();
    }
    Err(ProbeError::Blocked(format!(
        "too many redirects (max {MAX_PROBE_REDIRECTS})"
    )))
}

/// Normalize a local listener bind address into a connectable loopback target
/// for internal A/B probes.
///
/// Wildcard bind addresses (`0.0.0.0:<port>` and `[::]:<port>`, including
/// expanded unspecified IPv6 forms such as `[0:0:0:0:0:0:0:0]:<port>`) are
/// rewritten to their corresponding loopback addresses (`127.0.0.1:<port>`
/// and `[::1]:<port>`).
pub(crate) fn normalize_local_probe_addr(listen_addr: &str) -> String {
    if let Ok(sock) = listen_addr.parse::<SocketAddr>() {
        return match sock {
            SocketAddr::V4(v4) if v4.ip().is_unspecified() => {
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), v4.port()).to_string()
            }
            SocketAddr::V6(v6) if v6.ip().is_unspecified() => {
                SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), v6.port()).to_string()
            }
            _ => listen_addr.to_string(),
        };
    }
    if let Some(rest) = listen_addr.strip_prefix("0.0.0.0:") {
        format!("127.0.0.1:{rest}")
    } else if let Some(rest) = listen_addr.strip_prefix("[::]:") {
        format!("[::1]:{rest}")
    } else {
        listen_addr.to_string()
    }
}

pub async fn probe_http_via_socks_with_policy(
    socks_addr: &str,
    initial: &ParsedProbeUrl,
    policy: &EgressPolicy,
    deadline: Instant,
) -> std::result::Result<usize, ProbeError> {
    probe_http_via_socks_with_policy_and_auth(socks_addr, initial, policy, deadline, None).await
}

async fn probe_http_via_socks_with_policy_and_auth(
    socks_addr: &str,
    initial: &ParsedProbeUrl,
    policy: &EgressPolicy,
    deadline: Instant,
    proxy_auth: Option<&ProxyAuth>,
) -> std::result::Result<usize, ProbeError> {
    let connect_addr = normalize_local_probe_addr(socks_addr);
    let mut current = initial.clone();
    for hop in 0..=MAX_PROBE_REDIRECTS {
        let addrs =
            resolve_and_validate_probe_target_with_deadline(&current, policy, deadline).await?;
        let target_addr = addrs[0];

        let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
        let mut s = tokio::time::timeout(wait, TcpStream::connect(&connect_addr))
            .await
            .map_err(|_| ProbeError::Timeout("socks5 connect timed out".to_string()))?
            .map_err(|e| ProbeError::Internal(format!("socks5 connect failed: {e}")))?;
        let _ = s.set_nodelay(true);

        if let Some(auth) = proxy_auth {
            let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
            tokio::time::timeout(wait, s.write_all(&[0x05, 0x01, 0x02]))
                .await
                .map_err(|_| ProbeError::Timeout("socks5 greeting write timed out".to_string()))?
                .map_err(|e| ProbeError::Internal(format!("socks5 greeting write failed: {e}")))?;

            let mut rep = [0u8; 2];
            let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
            tokio::time::timeout(wait, s.read_exact(&mut rep))
                .await
                .map_err(|_| ProbeError::Timeout("socks5 greeting read timed out".to_string()))?
                .map_err(|e| ProbeError::Internal(format!("socks5 greeting read failed: {e}")))?;
            if rep != [0x05, 0x02] {
                return Err(ProbeError::Internal(
                    "socks5 auth method rejected".to_string(),
                ));
            }

            let ubytes = auth.username.as_bytes();
            let pbytes = auth.password.as_bytes();
            let mut auth_req = Vec::with_capacity(3 + ubytes.len() + pbytes.len());
            auth_req.push(0x01);
            auth_req.push(ubytes.len() as u8);
            auth_req.extend_from_slice(ubytes);
            auth_req.push(pbytes.len() as u8);
            auth_req.extend_from_slice(pbytes);
            let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
            tokio::time::timeout(wait, s.write_all(&auth_req))
                .await
                .map_err(|_| ProbeError::Timeout("socks5 auth write timed out".to_string()))?
                .map_err(|e| ProbeError::Internal(format!("socks5 auth write failed: {e}")))?;
            auth_req.zeroize();

            let mut auth_rep = [0u8; 2];
            let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
            tokio::time::timeout(wait, s.read_exact(&mut auth_rep))
                .await
                .map_err(|_| ProbeError::Timeout("socks5 auth read timed out".to_string()))?
                .map_err(|e| ProbeError::Internal(format!("socks5 auth read failed: {e}")))?;
            if auth_rep != [0x01, 0x00] {
                return Err(ProbeError::Internal(
                    "socks5 authentication rejected".to_string(),
                ));
            }
        } else {
            let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
            tokio::time::timeout(wait, s.write_all(&[0x05, 0x01, 0x00]))
                .await
                .map_err(|_| ProbeError::Timeout("socks5 greeting write timed out".to_string()))?
                .map_err(|e| ProbeError::Internal(format!("socks5 greeting write failed: {e}")))?;

            let mut rep = [0u8; 2];
            let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
            tokio::time::timeout(wait, s.read_exact(&mut rep))
                .await
                .map_err(|_| ProbeError::Timeout("socks5 greeting read timed out".to_string()))?
                .map_err(|e| ProbeError::Internal(format!("socks5 greeting read failed: {e}")))?;
            if rep != [0x05, 0x00] {
                return Err(ProbeError::Internal("socks5 greeting rejected".to_string()));
            }
        }

        // Send the validated IP address over SOCKS5 to prevent DNS rebinding TOCTOU.
        let mut req = Vec::with_capacity(22);
        match target_addr {
            SocketAddr::V4(v4) => {
                req.extend_from_slice(&[0x05, 0x01, 0x00, 0x01]);
                req.extend_from_slice(&v4.ip().octets());
                req.extend_from_slice(&v4.port().to_be_bytes());
            }
            SocketAddr::V6(v6) => {
                req.extend_from_slice(&[0x05, 0x01, 0x00, 0x04]);
                req.extend_from_slice(&v6.ip().octets());
                req.extend_from_slice(&v6.port().to_be_bytes());
            }
        }
        let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
        tokio::time::timeout(wait, s.write_all(&req))
            .await
            .map_err(|_| ProbeError::Timeout("socks5 request write timed out".to_string()))?
            .map_err(|e| ProbeError::Internal(format!("socks5 request write failed: {e}")))?;

        let mut hdr = [0u8; 4];
        let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
        tokio::time::timeout(wait, s.read_exact(&mut hdr))
            .await
            .map_err(|_| ProbeError::Timeout("socks5 reply read timed out".to_string()))?
            .map_err(|e| ProbeError::Internal(format!("socks5 reply read failed: {e}")))?;
        if hdr[1] != 0x00 {
            return Err(ProbeError::Internal(format!(
                "socks5 connect err {}",
                hdr[1]
            )));
        }
        match hdr[3] {
            0x01 => {
                let mut skip = [0u8; 6];
                let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
                tokio::time::timeout(wait, s.read_exact(&mut skip))
                    .await
                    .map_err(|_| ProbeError::Timeout("socks5 bind read timed out".to_string()))?
                    .map_err(|e| ProbeError::Internal(format!("socks5 bind read failed: {e}")))?;
            }
            0x03 => {
                let mut l = [0u8; 1];
                let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
                tokio::time::timeout(wait, s.read_exact(&mut l))
                    .await
                    .map_err(|_| ProbeError::Timeout("socks5 bind read timed out".to_string()))?
                    .map_err(|e| ProbeError::Internal(format!("socks5 bind read failed: {e}")))?;
                let mut skip = vec![0u8; l[0] as usize + 2];
                let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
                tokio::time::timeout(wait, s.read_exact(&mut skip))
                    .await
                    .map_err(|_| ProbeError::Timeout("socks5 bind read timed out".to_string()))?
                    .map_err(|e| ProbeError::Internal(format!("socks5 bind read failed: {e}")))?;
            }
            0x04 => {
                let mut skip = [0u8; 18];
                let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
                tokio::time::timeout(wait, s.read_exact(&mut skip))
                    .await
                    .map_err(|_| ProbeError::Timeout("socks5 bind read timed out".to_string()))?
                    .map_err(|e| ProbeError::Internal(format!("socks5 bind read failed: {e}")))?;
            }
            _ => return Err(ProbeError::Internal("bad socks5 atyp".to_string())),
        }

        let http_req = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            current.path,
            current.host_header()
        );
        let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
        tokio::time::timeout(wait, s.write_all(http_req.as_bytes()))
            .await
            .map_err(|_| ProbeError::Timeout("socks5 http write timed out".to_string()))?
            .map_err(|e| ProbeError::Internal(format!("socks5 http write failed: {e}")))?;
        let resp = read_http_probe_response(&mut s, deadline).await?;
        if is_redirect_status(resp.status) {
            if let Some(loc) = &resp.location {
                if hop == MAX_PROBE_REDIRECTS {
                    return Err(ProbeError::Blocked(format!(
                        "too many redirects (max {MAX_PROBE_REDIRECTS})"
                    )));
                }
                current = current.resolve_redirect(loc)?;
                continue;
            }
        }
        return resp.require_success();
    }
    Err(ProbeError::Blocked(format!(
        "too many redirects (max {MAX_PROBE_REDIRECTS})"
    )))
}

pub async fn probe_http_via_edge_pinned(
    accel_addr: &str,
    target_addr: SocketAddr,
    current: &ParsedProbeUrl,
    deadline: Instant,
) -> std::result::Result<(usize, Option<u16>, Option<String>), ProbeError> {
    probe_http_via_edge_pinned_with_auth(accel_addr, target_addr, current, deadline, None)
        .await
        .map(|r| (r.bytes, r.status, r.location))
}

async fn probe_http_via_edge_pinned_with_auth(
    accel_addr: &str,
    target_addr: SocketAddr,
    current: &ParsedProbeUrl,
    deadline: Instant,
    proxy_auth: Option<&ProxyAuth>,
) -> std::result::Result<ProbeResponse, ProbeError> {
    let connect_addr = normalize_local_probe_addr(accel_addr);
    let pinned_url = build_pinned_edge_url(target_addr, &current.path);

    let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
    let mut s = tokio::time::timeout(wait, TcpStream::connect(&connect_addr))
        .await
        .map_err(|_| ProbeError::Timeout("edge connect timed out".to_string()))?
        .map_err(|e| ProbeError::Internal(format!("edge connect failed: {e}")))?;
    let _ = s.set_nodelay(true);
    let auth_header = proxy_auth
        .map(|a| format!("Proxy-Authorization: {}\r\n", a.basic_auth_header_value()))
        .unwrap_or_default();
    let http_req = format!(
        "GET /fetch?url={pinned_url} HTTP/1.1\r\nHost: {connect_addr}\r\n{auth_header}X-SkyMux-Origin-Host: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        current.host_header()
    );
    let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
    tokio::time::timeout(wait, s.write_all(http_req.as_bytes()))
        .await
        .map_err(|_| ProbeError::Timeout("edge write timed out".to_string()))?
        .map_err(|e| ProbeError::Internal(format!("edge write failed: {e}")))?;
    let resp = read_http_probe_response(&mut s, deadline).await?;
    if resp.relay_policy_blocked {
        return Err(ProbeError::Blocked(
            "blocked by relay SSRF egress policy".to_string(),
        ));
    }
    if resp.status == Some(407) {
        return Err(ProbeError::Internal(
            "edge proxy authentication rejected (407)".to_string(),
        ));
    }
    Ok(resp)
}

async fn probe_http_via_edge_with_policy(
    accel_addr: &str,
    initial: &ParsedProbeUrl,
    policy: &EgressPolicy,
    deadline: Instant,
    proxy_auth: Option<&ProxyAuth>,
) -> std::result::Result<usize, ProbeError> {
    let mut current = initial.clone();
    for hop in 0..=MAX_PROBE_REDIRECTS {
        let addrs =
            resolve_and_validate_probe_target_with_deadline(&current, policy, deadline).await?;
        let target_addr = addrs[0];
        let resp = probe_http_via_edge_pinned_with_auth(
            accel_addr,
            target_addr,
            &current,
            deadline,
            proxy_auth,
        )
        .await?;
        if is_redirect_status(resp.status) {
            if let Some(loc) = &resp.location {
                if hop == MAX_PROBE_REDIRECTS {
                    return Err(ProbeError::Blocked(format!(
                        "too many redirects (max {MAX_PROBE_REDIRECTS})"
                    )));
                }
                current = current.resolve_redirect(loc)?;
                continue;
            }
        }
        return resp.require_success();
    }
    Err(ProbeError::Blocked(format!(
        "too many redirects (max {MAX_PROBE_REDIRECTS})"
    )))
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
    run_ab_probe_with_policy(
        pool,
        socks_addr,
        accel_addr,
        target_url,
        rounds,
        &EgressPolicy::default(),
    )
    .await
    .map_err(|e| anyhow!("{e}"))
}

pub async fn run_ab_probe_with_policy(
    pool: &CarrierPool,
    socks_addr: &str,
    accel_addr: Option<&str>,
    target_url: &str,
    rounds: usize,
    policy: &EgressPolicy,
) -> std::result::Result<AbProbeRun, ProbeError> {
    run_ab_probe_with_policy_and_deadline(
        pool,
        socks_addr,
        accel_addr,
        target_url,
        rounds,
        policy,
        Instant::now() + DEFAULT_PROBE_TIMEOUT,
    )
    .await
}

pub async fn run_ab_probe_with_policy_and_deadline(
    pool: &CarrierPool,
    socks_addr: &str,
    accel_addr: Option<&str>,
    target_url: &str,
    rounds: usize,
    policy: &EgressPolicy,
    deadline: Instant,
) -> std::result::Result<AbProbeRun, ProbeError> {
    run_ab_probe_with_policy_deadline_and_auth(
        pool, socks_addr, accel_addr, target_url, rounds, policy, deadline, None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_ab_probe_with_policy_deadline_and_auth(
    pool: &CarrierPool,
    socks_addr: &str,
    accel_addr: Option<&str>,
    target_url: &str,
    rounds: usize,
    policy: &EgressPolicy,
    deadline: Instant,
    proxy_auth: Option<&ProxyAuth>,
) -> std::result::Result<AbProbeRun, ProbeError> {
    if rounds == 0 || rounds > MAX_PROBE_ROUNDS {
        return Err(ProbeError::BadRequest(format!(
            "rounds must be between 1 and {MAX_PROBE_ROUNDS}"
        )));
    }
    let parsed = parse_probe_url(target_url)?;
    // Validate initial destination (including DNS-resolved addresses) before any trial starts.
    resolve_and_validate_probe_target_with_deadline(&parsed, policy, deadline).await?;
    let canonical_target = parsed.canonical_url();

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
        match probe_http_direct_with_policy(&parsed, policy, deadline).await {
            Ok(n) => {
                direct_ms.push((t0.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0);
                direct_bytes += n;
            }
            Err(e @ ProbeError::Blocked(_))
            | Err(e @ ProbeError::BadRequest(_))
            | Err(e @ ProbeError::Timeout(_)) => return Err(e),
            Err(e) => direct_err = Some(scrub_endpoint_identifiers(&e.to_string())),
        }

        let t1 = Instant::now();
        match probe_http_via_socks_with_policy_and_auth(
            socks_addr, &parsed, policy, deadline, proxy_auth,
        )
        .await
        {
            Ok(n) => {
                socks_ms.push((t1.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0);
                socks_bytes += n;
            }
            Err(e @ ProbeError::Blocked(_))
            | Err(e @ ProbeError::BadRequest(_))
            | Err(e @ ProbeError::Timeout(_)) => return Err(e),
            Err(e) => socks_err = Some(scrub_endpoint_identifiers(&e.to_string())),
        }

        if let Some(a_addr) = accel_addr {
            let t2 = Instant::now();
            match probe_http_via_edge_with_policy(a_addr, &parsed, policy, deadline, proxy_auth)
                .await
            {
                Ok(n) => {
                    edge_ms.push((t2.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0);
                    edge_bytes += n;
                }
                Err(e @ ProbeError::Blocked(_))
                | Err(e @ ProbeError::BadRequest(_))
                | Err(e @ ProbeError::Timeout(_)) => {
                    return Err(e);
                }
                Err(e) => edge_err = Some(scrub_endpoint_identifiers(&e.to_string())),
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
        target_url: canonical_target,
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
