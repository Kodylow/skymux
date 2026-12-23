//! HTTP gateway listener, request parsing, security header enforcement, and control forwarding.

use super::policy::{
    classify_preview_request_for, extract_bearer_token_from_headers, is_preview_csrf_safe,
    is_sensitive_preview_route, validate_preview_host, PreviewExposure, PreviewGatewayConfig,
    RouteDecision, HTML_CSP, MAX_PREVIEW_HEADER_BYTES, MAX_RATE_LIMIT_TRACKED_IPS,
    MAX_UPSTREAM_RESPONSE_BYTES, NON_HTML_CSP,
};
use anyhow::{anyhow, Context, Result};
use skymux_net::{Head, PerIpRateLimiter};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Semaphore};

struct PreviewGatewayState {
    control_port: u16,
    exposure: PreviewExposure,
    auth_token: Option<Arc<String>>,
    config: PreviewGatewayConfig,
    rate_limiter: PerIpRateLimiter,
    billing: Arc<skymux_service::billing::BillingService>,
}

pub async fn run_preview_gateway(
    listen_addr: impl Into<String>,
    control_port: u16,
    exposure: PreviewExposure,
    control_auth_token: Option<String>,
    shutdown: watch::Receiver<bool>,
) -> Result<()> {
    run_preview_gateway_with_config(
        listen_addr,
        control_port,
        exposure,
        control_auth_token,
        PreviewGatewayConfig::from_env(),
        shutdown,
    )
    .await
}

pub async fn run_preview_gateway_with_config(
    listen_addr: impl Into<String>,
    control_port: u16,
    exposure: PreviewExposure,
    control_auth_token: Option<String>,
    config: PreviewGatewayConfig,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let listen_addr = listen_addr.into();
    let listener = TcpListener::bind(listen_addr.as_str())
        .await
        .with_context(|| format!("failed to bind Preview gateway on {listen_addr}"))?;
    let auth_token = control_auth_token
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .map(Arc::new);
    let max_conns = config.max_concurrent_connections.max(1);
    let conn_sem = Arc::new(Semaphore::new(max_conns));
    let reject_sem = Arc::new(Semaphore::new(16));
    let rate_limiter = PerIpRateLimiter::new(
        config.rate_limit_max_requests,
        config.rate_limit_window,
        MAX_RATE_LIMIT_TRACKED_IPS,
    );
    let billing = skymux_service::billing::BillingService::new_from_env();
    let _ = billing.ensure_schema().await;
    let state = Arc::new(PreviewGatewayState {
        control_port,
        exposure,
        auth_token,
        config,
        rate_limiter,
        billing,
    });
    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let (mut stream, peer_addr) = accepted?;
                match conn_sem.clone().try_acquire_owned() {
                    Ok(permit) => {
                        let st = state.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            let _ = handle_preview_conn(stream, peer_addr, st).await;
                        });
                    }
                    Err(_) => {
                        if let Ok(rpermit) = reject_sem.clone().try_acquire_owned() {
                            tokio::spawn(async move {
                                let _permit = rpermit;
                                let _ = write_preview_response(
                                    &mut stream,
                                    "503 Service Unavailable",
                                    "text/plain; charset=utf-8",
                                    &[("Retry-After", "1")],
                                    "Too many concurrent connections\n",
                                    Duration::from_millis(250),
                                )
                                .await;
                                let _ = stream.shutdown().await;
                            });
                        } else {
                            drop(stream);
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

async fn read_preview_http_request(
    client: &mut TcpStream,
    timeout: Duration,
) -> Result<Option<(String, String, Vec<(String, String)>, Vec<u8>)>> {
    let deadline = Instant::now() + timeout;
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let mut head = None;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(anyhow!("preview request header read timed out"));
        }
        let n = tokio::time::timeout(remaining, client.read(&mut chunk)).await??;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        head = Head::parse(&buf);
        if head.is_some() || buf.len() >= MAX_PREVIEW_HEADER_BYTES {
            break;
        }
    }
    if buf.is_empty() {
        return Ok(None);
    }
    let head = head.ok_or_else(|| anyhow!("preview request headers are incomplete or too long"))?;
    let (method, target) = head
        .request()
        .ok_or_else(|| anyhow!("malformed preview request"))?;
    let (method, raw_target) = (method.to_string(), target.to_string());
    let headers = head
        .headers()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let content_len = head
        .header("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0)
        .min(64 * 1024);
    let body_start = head.body_start();
    while buf.len() < body_start + content_len {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let n = tokio::time::timeout(remaining, client.read(&mut chunk)).await??;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body_end = (body_start + content_len).min(buf.len());
    let body = buf[body_start..body_end].to_vec();
    Ok(Some((method, raw_target, headers, body)))
}

async fn write_preview_response(
    client: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: impl AsRef<[u8]>,
    write_timeout: Duration,
) -> Result<()> {
    let body = body.as_ref();
    let csp = if content_type.starts_with("text/html") {
        HTML_CSP
    } else {
        NON_HTML_CSP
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
    tokio::time::timeout(write_timeout, async {
        client.write_all(resp.as_bytes()).await?;
        client.write_all(body).await
    })
    .await??;
    Ok(())
}

fn ensure_preview_security_headers(raw_resp: Vec<u8>) -> Vec<u8> {
    let Some(sep_idx) = raw_resp.windows(4).position(|w| w == b"\r\n\r\n") else {
        return raw_resp;
    };
    let head = String::from_utf8_lossy(&raw_resp[..sep_idx]);
    let mut has_csp = false;
    let mut has_nosniff = false;
    let mut has_frame = false;
    let mut has_referrer = false;
    let mut has_cache = false;
    let mut is_html = false;

    for line in head.lines().skip(1) {
        if let Some((name, val)) = line.split_once(':') {
            let k = name.trim();
            if k.eq_ignore_ascii_case("content-security-policy") {
                has_csp = true;
            } else if k.eq_ignore_ascii_case("x-content-type-options") {
                has_nosniff = true;
            } else if k.eq_ignore_ascii_case("x-frame-options") {
                has_frame = true;
            } else if k.eq_ignore_ascii_case("referrer-policy") {
                has_referrer = true;
            } else if k.eq_ignore_ascii_case("cache-control") {
                has_cache = true;
            } else if k.eq_ignore_ascii_case("content-type")
                && val.trim().to_ascii_lowercase().starts_with("text/html")
            {
                is_html = true;
            }
        }
    }

    if has_csp && has_nosniff && has_frame && has_referrer && has_cache {
        return raw_resp;
    }

    let mut extra = String::new();
    if !has_cache {
        extra.push_str("\r\nCache-Control: no-store");
    }
    if !has_nosniff {
        extra.push_str("\r\nX-Content-Type-Options: nosniff");
    }
    if !has_frame {
        extra.push_str("\r\nX-Frame-Options: DENY");
    }
    if !has_referrer {
        extra.push_str("\r\nReferrer-Policy: no-referrer");
    }
    if !has_csp {
        extra.push_str("\r\nContent-Security-Policy: ");
        extra.push_str(if is_html { HTML_CSP } else { NON_HTML_CSP });
    }

    let mut out = Vec::with_capacity(raw_resp.len() + extra.len());
    out.extend_from_slice(&raw_resp[..sep_idx]);
    out.extend_from_slice(extra.as_bytes());
    out.extend_from_slice(&raw_resp[sep_idx..]);
    out
}

async fn handle_preview_conn(
    mut client: TcpStream,
    peer_addr: SocketAddr,
    state: Arc<PreviewGatewayState>,
) -> Result<()> {
    let write_timeout = state.config.write_timeout;

    let Some((method, raw_target, headers, body)) =
        read_preview_http_request(&mut client, state.config.read_timeout).await?
    else {
        return Ok(());
    };

    if let Err(retry_after) = state.rate_limiter.check_and_record(peer_addr.ip()) {
        let retry_str = retry_after.to_string();
        write_preview_response(
            &mut client,
            "429 Too Many Requests",
            "text/plain; charset=utf-8",
            &[("Retry-After", &retry_str)],
            "Rate limit exceeded\n",
            write_timeout,
        )
        .await?;
        let _ = client.shutdown().await;
        return Ok(());
    }

    let Some(validated_host) = validate_preview_host(&headers, &state.config.allowed_hosts) else {
        write_preview_response(
            &mut client,
            "403 Forbidden",
            "text/plain; charset=utf-8",
            &[],
            "Untrusted Host header\n",
            write_timeout,
        )
        .await?;
        let _ = client.shutdown().await;
        return Ok(());
    };

    let req_path = raw_target.split('?').next().unwrap_or_default();
    if method == "GET" || method == "HEAD" {
        if let Some(url) = skymux_service::preview_download(req_path) {
            return write_preview_response(
                &mut client,
                "302 Found",
                "text/plain",
                &[("Location", &url)],
                "",
                write_timeout,
            )
            .await;
        }
        if let Some((mime, data)) = skymux_service::artwork(req_path) {
            let body = if method == "HEAD" { &[][..] } else { data };
            return write_preview_response(&mut client, "200 OK", mime, &[], body, write_timeout)
                .await;
        }
    }
    let accepts_html = headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("accept") && v.to_ascii_lowercase().contains("text/html")
    });
    let is_browser_root_landing =
        req_path == "/" && accepts_html && method.eq_ignore_ascii_case("GET");
    if is_browser_root_landing || skymux_service::billing::is_billing_path(req_path) {
        let method_upper = method.to_ascii_uppercase();
        let billing_path = if is_browser_root_landing {
            "/landing"
        } else {
            req_path
        };
        // Enforce CSRF protection on browser-facing billing POSTs; Stripe webhooks are HMAC-verified.
        if method_upper == "POST"
            && billing_path != "/api/stripe/webhook"
            && !is_preview_csrf_safe(&headers, &validated_host)
        {
            write_preview_response(
                &mut client,
                "403 Forbidden",
                "application/json",
                &[],
                "{\"ok\":false,\"error\":\"Cross-site request blocked\"}\n",
                write_timeout,
            )
            .await?;
            let _ = client.shutdown().await;
            return Ok(());
        }
        let lower_headers: Vec<(String, String)> = headers
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
            .collect();
        let (status, content_type, resp_body) = skymux_service::billing::handle_billing_request(
            &state.billing,
            peer_addr.ip(),
            &method_upper,
            billing_path,
            &lower_headers,
            &body,
        )
        .await;
        write_preview_response(
            &mut client,
            status,
            content_type,
            &[],
            &resp_body,
            write_timeout,
        )
        .await?;
        let _ = client.shutdown().await;
        return Ok(());
    }

    if is_sensitive_preview_route(&method, &raw_target)
        && !is_preview_csrf_safe(&headers, &validated_host)
    {
        write_preview_response(
            &mut client,
            "403 Forbidden",
            "text/plain; charset=utf-8",
            &[],
            "Cross-site request blocked\n",
            write_timeout,
        )
        .await?;
        let _ = client.shutdown().await;
        return Ok(());
    }

    let provided_bearer = extract_bearer_token_from_headers(&headers);

    match classify_preview_request_for(
        &method,
        &raw_target,
        state.exposure,
        peer_addr.ip(),
        state.auth_token.as_deref().map(String::as_str),
        provided_bearer,
    ) {
        RouteDecision::Favicon => {
            write_preview_response(
                &mut client,
                "204 No Content",
                "image/x-icon",
                &[],
                "",
                write_timeout,
            )
            .await?;
        }
        RouteDecision::Unauthorized => {
            write_preview_response(
                &mut client,
                "401 Unauthorized",
                "text/plain; charset=utf-8",
                &[("WWW-Authenticate", "Bearer realm=\"skymux-preview\"")],
                "Authentication required for telemetry endpoints\n",
                write_timeout,
            )
            .await?;
        }
        RouteDecision::Forbidden => {
            write_preview_response(
                &mut client,
                "403 Forbidden",
                "text/plain; charset=utf-8",
                &[],
                "Only allowed dashboard endpoints are exposed in Preview\n",
                write_timeout,
            )
            .await?;
        }
        RouteDecision::Forward { method, path } => {
            let upstream_path = if path == "/flight-deck" {
                "/"
            } else {
                path.as_str()
            };
            let upstream_token =
                provided_bearer.or_else(|| state.auth_token.as_deref().map(String::as_str));
            match forward_to_control(
                state.control_port,
                method,
                upstream_path,
                upstream_token,
                state.config.upstream_connect_timeout,
                state.config.upstream_read_timeout,
            )
            .await
            {
                Ok(raw_resp) => {
                    let hardened = ensure_preview_security_headers(raw_resp);
                    tokio::time::timeout(write_timeout, client.write_all(&hardened)).await??;
                }
                Err(_) => {
                    write_preview_response(
                        &mut client,
                        "502 Bad Gateway",
                        "text/plain; charset=utf-8",
                        &[],
                        "SkyMux control service is unavailable\n",
                        write_timeout,
                    )
                    .await?;
                }
            }
        }
    }
    let _ = client.shutdown().await;
    Ok(())
}

async fn forward_to_control(
    control_port: u16,
    method: &str,
    path: &str,
    bearer_token: Option<&str>,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Result<Vec<u8>> {
    let mut upstream = tokio::time::timeout(
        connect_timeout,
        TcpStream::connect(("127.0.0.1", control_port)),
    )
    .await??;
    let auth_hdr = match bearer_token {
        Some(tok) if !tok.is_empty() => format!("Authorization: Bearer {tok}\r\n"),
        _ => String::new(),
    };
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{control_port}\r\n{auth_hdr}Connection: close\r\n\r\n"
    );
    tokio::time::timeout(connect_timeout, upstream.write_all(req.as_bytes())).await??;
    let mut resp = Vec::new();
    let deadline = Instant::now() + read_timeout;
    let mut chunk = [0u8; 8192];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(anyhow!("upstream control response timed out"));
        }
        let n = tokio::time::timeout(remaining, upstream.read(&mut chunk)).await??;
        if n == 0 {
            break;
        }
        if resp.len().saturating_add(n) > MAX_UPSTREAM_RESPONSE_BYTES {
            return Err(anyhow!("upstream control response exceeded size limit"));
        }
        resp.extend_from_slice(&chunk[..n]);
    }
    if resp.is_empty() {
        return Err(anyhow!("empty upstream response"));
    }
    Ok(resp)
}
