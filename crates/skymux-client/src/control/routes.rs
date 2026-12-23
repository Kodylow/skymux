use crate::control::security::{
    is_control_authorized, is_control_csrf_safe, is_sensitive_control_path, sanitize_pac_host,
    scrub_diagnostic_bundle, validate_control_host,
};
use crate::control::{
    resolve_lan_share_ips, ControlServerState, LanShareCredentialsResponse, LanShareStatus,
    StatusResponse,
};
use crate::probe::runners::run_ab_probe_with_policy_deadline_and_auth;
use crate::probe::url::{
    parse_probe_query, parse_probe_url, resolve_and_validate_probe_target_with_deadline,
};
use crate::probe::ProbeError;
use anyhow::{anyhow, Result};
use skymux_core::scrub_endpoint_identifiers;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use zeroize::Zeroize;

const FLIGHT_DECK_HTML: &str = include_str!("../flight_deck.html");
const MAX_CONTROL_HEADER_BYTES: usize = 8192;

async fn read_control_http_request<S>(
    stream: &mut S,
    header_timeout: Duration,
) -> Result<Option<(String, String, Vec<(String, String)>)>>
where
    S: AsyncRead + Unpin,
{
    let deadline = Instant::now() + header_timeout;
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(anyhow!("control request header read timed out"));
        }
        let n = tokio::time::timeout(remaining, stream.read(&mut chunk)).await??;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() >= MAX_CONTROL_HEADER_BYTES {
            break;
        }
    }
    if buf.is_empty() {
        return Ok(None);
    }
    let header_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(buf.len());
    let req_head = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = req_head.lines();
    let Some(req_line) = lines.next() else {
        return Ok(None);
    };
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let raw_target = parts.next().unwrap_or("/").to_string();
    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    Ok(Some((method, raw_target, headers)))
}

pub(crate) async fn write_control_response<S>(
    stream: &mut S,
    status: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &str,
) -> Result<()>
where
    S: AsyncWrite + Unpin,
{
    let csp = if content_type.starts_with("text/html") {
        "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"
    } else {
        "default-src 'none'; frame-ancestors 'none'"
    };
    let mut resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: {csp}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        resp.push_str(k);
        resp.push_str(": ");
        resp.push_str(v);
        resp.push_str("\r\n");
    }
    resp.push_str("\r\n");
    resp.push_str(body);
    tokio::time::timeout(Duration::from_secs(5), async {
        stream.write_all(resp.as_bytes()).await?;
        stream.flush().await?;
        let _ = stream.shutdown().await;
        Ok::<(), std::io::Error>(())
    })
    .await??;
    Ok(())
}

pub(crate) async fn handle_control_http<S>(
    mut stream: S,
    peer_ip: IpAddr,
    state: Arc<ControlServerState>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let Some((method, raw_target, headers)) =
        read_control_http_request(&mut stream, state.header_timeout).await?
    else {
        return Ok(());
    };
    if let Err(retry_after) = state.rate_limiter.check_and_record(peer_ip) {
        let retry_str = retry_after.to_string();
        return write_control_response(
            &mut stream,
            "429 Too Many Requests",
            "application/json",
            &[("Retry-After", &retry_str)],
            "{\"error\":\"rate limit exceeded\"}\n",
        )
        .await;
    }
    let (path, query) = match raw_target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (raw_target.as_str(), None),
    };
    let allow_lan_host = path == "/proxy.pac" && method.eq_ignore_ascii_case("GET");
    let Some(validated_host) = validate_control_host(&headers, state.bound_addr, allow_lan_host)
    else {
        return write_control_response(
            &mut stream,
            "403 Forbidden",
            "application/json",
            &[],
            "{\"error\":\"untrusted host header\"}\n",
        )
        .await;
    };
    let is_sensitive = is_sensitive_control_path(path);
    let requires_csrf_check = is_sensitive
        || (!method.eq_ignore_ascii_case("GET") && !method.eq_ignore_ascii_case("HEAD"));
    if requires_csrf_check && !is_control_csrf_safe(&headers, &validated_host) {
        return write_control_response(
            &mut stream,
            "403 Forbidden",
            "application/json",
            &[],
            "{\"error\":\"cross-site request blocked\"}\n",
        )
        .await;
    }
    if is_sensitive
        && !is_control_authorized(&headers, state.auth_token.as_deref().map(String::as_str))
    {
        return write_control_response(
            &mut stream,
            "401 Unauthorized",
            "application/json",
            &[("WWW-Authenticate", "Bearer realm=\"skymux-control\"")],
            "{\"error\":\"unauthorized\"}\n",
        )
        .await;
    }
    let host_header = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("host"))
        .map(|(_, v)| sanitize_pac_host(v))
        .unwrap_or_else(|| "127.0.0.1".to_string());

    match path {
        "/" | "/index.html" => {
            if !method.eq_ignore_ascii_case("GET") && !method.eq_ignore_ascii_case("HEAD") {
                return write_control_response(
                    &mut stream,
                    "405 Method Not Allowed",
                    "application/json",
                    &[("Allow", "GET, HEAD")],
                    "{\"error\":\"method not allowed\"}\n",
                )
                .await;
            }
            write_control_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                &[],
                FLIGHT_DECK_HTML,
            )
            .await
        }
        "/health" => {
            write_control_response(
                &mut stream,
                "200 OK",
                "application/json",
                &[],
                "{\"ok\":true}\n",
            )
            .await
        }
        "/status" => {
            let m = state.pool.metrics().await;
            let lan_ips = resolve_lan_share_ips(&state);
            let resp = StatusResponse {
                metrics: m,
                lan_share: LanShareStatus {
                    enabled: state.lan_share_enabled,
                    proxy_auth_enabled: state.proxy_auth.is_some(),
                    socks_port: state.socks_proxy_port,
                    http_port: state.http_proxy_port,
                    accel_port: state.accel_proxy_port,
                    lan_ips,
                },
            };
            let body = serde_json::to_string_pretty(&resp)?;
            write_control_response(&mut stream, "200 OK", "application/json", &[], &body).await
        }
        "/metrics" => {
            let m = state.pool.metrics().await;
            let body = serde_json::to_string_pretty(&m)?;
            write_control_response(&mut stream, "200 OK", "application/json", &[], &body).await
        }
        "/lan-share/credentials" => {
            if !method.eq_ignore_ascii_case("GET") {
                return write_control_response(
                    &mut stream,
                    "405 Method Not Allowed",
                    "application/json",
                    &[("Allow", "GET")],
                    "{\"error\":\"method not allowed; use GET\"}\n",
                )
                .await;
            }
            if !state.lan_share_enabled {
                return write_control_response(
                    &mut stream,
                    "404 Not Found",
                    "application/json",
                    &[],
                    "{\"error\":\"lan sharing is not enabled\"}\n",
                )
                .await;
            }
            let lan_ips = resolve_lan_share_ips(&state);
            let resp = LanShareCredentialsResponse {
                enabled: state.lan_share_enabled,
                proxy_auth_enabled: state.proxy_auth.is_some(),
                socks_port: state.socks_proxy_port,
                http_port: state.http_proxy_port,
                accel_port: state.accel_proxy_port,
                lan_ips,
                username: state.proxy_auth.as_deref().map(|a| a.username.as_str()),
                password: state.proxy_auth.as_deref().map(|a| a.password.as_str()),
            };
            let mut body = serde_json::to_string_pretty(&resp)?;
            let res =
                write_control_response(&mut stream, "200 OK", "application/json", &[], &body).await;
            body.zeroize();
            res
        }
        "/diagnostics/bundle" => {
            let mut bundle = state.pool.diagnostic_bundle().await;
            scrub_diagnostic_bundle(
                &mut bundle,
                state.proxy_auth.as_deref(),
                state.auth_token.as_deref().map(String::as_str),
            );
            let body = serde_json::to_string_pretty(&bundle)?;
            write_control_response(&mut stream, "200 OK", "application/json", &[], &body).await
        }
        "/diagnostics/probe" => handle_diagnostics_probe(&mut stream, &method, query, &state).await,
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
  return "PROXY {host_header}:{}; DIRECT";
}}
"#,
                state.http_proxy_port
            );
            write_control_response(
                &mut stream,
                "200 OK",
                "application/x-ns-proxy-autoconfig",
                &[],
                &pac,
            )
            .await
        }
        _ => {
            write_control_response(
                &mut stream,
                "404 Not Found",
                "application/json",
                &[],
                "{\"error\":\"not found\"}\n",
            )
            .await
        }
    }
}

async fn handle_diagnostics_probe<S>(
    stream: &mut S,
    method: &str,
    query: Option<&str>,
    state: &ControlServerState,
) -> Result<()>
where
    S: AsyncWrite + Unpin,
{
    if !method.eq_ignore_ascii_case("POST") {
        return write_control_response(
            stream,
            "405 Method Not Allowed",
            "application/json",
            &[("Allow", "POST")],
            "{\"error\":\"method not allowed; use POST\"}\n",
        )
        .await;
    }
    let (target_url, rounds) = match parse_probe_query(query) {
        Ok(v) => v,
        Err(e) => {
            let body = serde_json::json!({ "error": e.to_string() }).to_string();
            return write_control_response(
                stream,
                "400 Bad Request",
                "application/json",
                &[],
                &body,
            )
            .await;
        }
    };
    let parsed = match parse_probe_url(&target_url) {
        Ok(p) => p,
        Err(e) => {
            let body = serde_json::json!({ "error": e.to_string() }).to_string();
            return write_control_response(
                stream,
                "400 Bad Request",
                "application/json",
                &[],
                &body,
            )
            .await;
        }
    };
    let deadline = Instant::now() + state.probe_timeout;
    if let Err(e) = resolve_and_validate_probe_target_with_deadline(
        &parsed,
        &state.probe_egress_policy,
        deadline,
    )
    .await
    {
        let (status, body) = match e {
            ProbeError::Blocked(msg) => (
                "403 Forbidden",
                serde_json::json!({ "error": msg }).to_string(),
            ),
            ProbeError::BadRequest(msg) => (
                "400 Bad Request",
                serde_json::json!({ "error": msg }).to_string(),
            ),
            ProbeError::Busy(msg) => (
                "429 Too Many Requests",
                serde_json::json!({ "error": msg }).to_string(),
            ),
            ProbeError::Timeout(msg) => (
                "504 Gateway Timeout",
                serde_json::json!({ "error": msg }).to_string(),
            ),
            ProbeError::Internal(msg) => (
                "502 Bad Gateway",
                serde_json::json!({ "error": msg }).to_string(),
            ),
        };
        return write_control_response(stream, status, "application/json", &[], &body).await;
    }

    let Ok(permit) = state.probe_semaphore.clone().try_acquire_owned() else {
        return write_control_response(
            stream,
            "429 Too Many Requests",
            "application/json",
            &[("Retry-After", "5")],
            "{\"error\":\"too many concurrent probe requests\"}\n",
        )
        .await;
    };

    let probe_result = match tokio::time::timeout(
        deadline.saturating_duration_since(Instant::now()),
        run_ab_probe_with_policy_deadline_and_auth(
            &state.pool,
            &state.socks_addr,
            state.accel_addr.as_deref(),
            &target_url,
            rounds,
            &state.probe_egress_policy,
            deadline,
            state.proxy_auth.as_deref(),
        ),
    )
    .await
    {
        Ok(res) => res,
        Err(_) => Err(ProbeError::Timeout(
            "diagnostic probe exceeded total deadline".to_string(),
        )),
    };
    drop(permit);

    match probe_result {
        Ok(run) => {
            let body = serde_json::to_string_pretty(&run)?;
            write_control_response(stream, "200 OK", "application/json", &[], &body).await
        }
        Err(ProbeError::BadRequest(msg)) => {
            let body = serde_json::json!({ "error": msg }).to_string();
            write_control_response(stream, "400 Bad Request", "application/json", &[], &body).await
        }
        Err(ProbeError::Blocked(msg)) => {
            let body = serde_json::json!({ "error": msg }).to_string();
            write_control_response(stream, "403 Forbidden", "application/json", &[], &body).await
        }
        Err(ProbeError::Busy(msg)) => {
            let body = serde_json::json!({ "error": msg }).to_string();
            write_control_response(
                stream,
                "429 Too Many Requests",
                "application/json",
                &[("Retry-After", "5")],
                &body,
            )
            .await
        }
        Err(ProbeError::Timeout(msg)) => {
            let body = serde_json::json!({ "error": msg }).to_string();
            write_control_response(
                stream,
                "504 Gateway Timeout",
                "application/json",
                &[],
                &body,
            )
            .await
        }
        Err(ProbeError::Internal(msg)) => {
            let body = serde_json::json!({ "error": scrub_endpoint_identifiers(&msg) }).to_string();
            write_control_response(
                stream,
                "500 Internal Server Error",
                "application/json",
                &[],
                &body,
            )
            .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::{TcpListener, TcpStream};

    #[tokio::test]
    async fn control_response_sets_security_headers_and_flight_deck_avoids_inner_html() {
        assert!(
            !FLIGHT_DECK_HTML.contains("innerHTML"),
            "Flight Deck must render dynamic elements via safe DOM APIs, not innerHTML"
        );
        assert!(
            FLIGHT_DECK_HTML.contains("lanShareCard")
                && FLIGHT_DECK_HTML.contains("/lan-share/credentials")
                && FLIGHT_DECK_HTML.contains("lanDetectedIps")
                && FLIGHT_DECK_HTML.contains("onLanHostInput")
                && FLIGHT_DECK_HTML.contains("lanHostCandidates")
                && FLIGHT_DECK_HTML.contains("socks5h"),
            "Flight Deck must include the Cabin Wi-Fi LAN Proxy Sharing panel with IP auto-detection"
        );

        assert!(
            !FLIGHT_DECK_HTML.contains("src=\"http")
                && !FLIGHT_DECK_HTML.contains("href=\"http")
                && !FLIGHT_DECK_HTML.contains("@import"),
            "Flight Deck must load nothing from the network, so it works without internet"
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            write_control_response(&mut s, "200 OK", "text/html; charset=utf-8", &[], "ok")
                .await
                .unwrap();
        });
        let mut client = TcpStream::connect(addr).await.unwrap();
        let mut buf = Vec::new();
        client.read_to_end(&mut buf).await.unwrap();
        server.await.unwrap();
        let resp = String::from_utf8(buf).unwrap();
        assert!(resp.contains("X-Content-Type-Options: nosniff\r\n"));
        assert!(resp.contains("X-Frame-Options: DENY\r\n"));
        assert!(resp.contains("Referrer-Policy: no-referrer\r\n"));
        assert!(resp.contains("Content-Security-Policy: default-src 'none';"));
        assert!(resp.contains("frame-ancestors 'none'"));
    }
}
