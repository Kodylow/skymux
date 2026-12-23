use crate::auth::{IpAuthRateLimiter, WindowCounter};
use crate::billing;
use crate::carrier::handle_carrier;
use crate::config::{validate_auth_token, RelayConfig};
use crate::debug_reports::{log_label, scrub_debug_json, DebugReportStore};
use crate::device_token::DeviceTokens;
use crate::dns::{build_edge_tls_config, DnsCache};
use crate::pairing::PairingCodeStore;
use crate::pass_auth::{pass_in_head, PassGate, PassRefusal};
use crate::stream::AbortOnDrop;
use crate::trusted_proxy::forwarded_for;
use anyhow::Result;
use futures_util::{SinkExt, StreamExt};
use skymux_proto::security::constant_time_eq;
use skymux_proto::tune_tcp_stream;
use std::net::IpAddr;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Once};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

const MAX_PAIR_HTTP_REQUEST_BYTES: usize = 128 * 1024;
/// Total time a client gets to send one plain HTTP request. The per-read timeout alone would
/// let an unauthenticated peer hold a connection slot for hours by sending a byte at a time.
const HTTP_REQUEST_DEADLINE: Duration = Duration::from_secs(30);

/// Tell the operator once that every user behind their proxy shares one set of limits.
fn warn_untrusted_proxy() {
    static WARNED: Once = Once::new();
    WARNED.call_once(|| {
        warn!(
            "ignoring X-Forwarded-For from a proxy that is not trusted; if the relay runs behind \
             one, list it in SKYMUX_TRUSTED_PROXIES so its users stop sharing one attempt limit"
        );
    });
}

async fn write_http_json(tcp: &mut TcpStream, status: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = tcp.write_all(resp.as_bytes()).await;
}

async fn write_http_bytes(tcp: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) {
    let csp = if content_type.starts_with("text/html") {
        "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"
    } else {
        "default-src 'none'; frame-ancestors 'none'"
    };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: {csp}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = tcp.write_all(head.as_bytes()).await;
    if !body.is_empty() {
        let _ = tcp.write_all(body).await;
    }
}

/// Loop-peek until `\r\n\r\n` arrives (or buffer full / timeout) so fragmented TCP upgrade headers
/// over small-MSS airplane Wi-Fi links are never misclassified or truncated before `Authorization`.
async fn peek_http_head(tcp: &TcpStream, timeout: Duration) -> Option<Vec<u8>> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut buf = vec![0u8; 4096];
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let n = tokio::time::timeout(remaining, tcp.peek(&mut buf))
            .await
            .ok()?
            .ok()?;
        if n == 0 {
            return None;
        }
        if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") || n >= buf.len() {
            buf.truncate(n);
            return Some(buf);
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn read_bounded_http_request(
    tcp: &mut TcpStream,
) -> Option<(String, String, String, Vec<(String, String)>, Vec<u8>)> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    let header_end = loop {
        let Ok(Ok(n)) = tokio::time::timeout(Duration::from_secs(5), tcp.read(&mut tmp)).await
        else {
            return None;
        };
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > MAX_PAIR_HTTP_REQUEST_BYTES {
            return None;
        }
    };

    let head_str = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = head_str.split("\r\n");
    let req_line = lines.next()?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_ascii_uppercase();
    let raw_target = parts.next()?;
    let (path, query) = match raw_target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (raw_target.to_string(), String::new()),
    };

    let mut headers = Vec::new();
    let mut content_len: usize = 0;
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                content_len = val.parse::<usize>().ok()?;
                if content_len > MAX_PAIR_HTTP_REQUEST_BYTES {
                    return None;
                }
            }
            headers.push((key, val));
        }
    }

    while buf.len() < header_end + content_len {
        let Ok(Ok(n)) = tokio::time::timeout(Duration::from_secs(5), tcp.read(&mut tmp)).await
        else {
            return None;
        };
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > header_end + MAX_PAIR_HTTP_REQUEST_BYTES {
            return None;
        }
    }
    let body_end = (header_end + content_len).min(buf.len());
    Some((
        method,
        path,
        query,
        headers,
        buf[header_end..body_end].to_vec(),
    ))
}

async fn write_too_many_attempts(tcp: &mut TcpStream) {
    write_http_json(
        tcp,
        "429 Too Many Requests",
        "{\"ok\":false,\"error\":\"Too many attempts; wait a minute and try again\"}\n",
    )
    .await;
}

/// Answer a request whose operator token did not match. Only wrong tokens ever reach the
/// limiter, so the operator is never locked out by someone else at the same address.
async fn refuse_operator_request(
    tcp: &mut TcpStream,
    auth_limiter: &IpAuthRateLimiter,
    peer_ip: IpAddr,
) {
    if auth_limiter.check(peer_ip).await.is_err() {
        write_too_many_attempts(tcp).await;
        return;
    }
    auth_limiter.record_failure(peer_ip).await;
    write_http_json(
        tcp,
        "401 Unauthorized",
        "{\"ok\":false,\"error\":\"Unauthorized\"}\n",
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn handle_ws_relay_http(
    tcp: &mut TcpStream,
    peer_ip: IpAddr,
    config: &RelayConfig,
    auth_token: &str,
    device_tokens: &DeviceTokens,
    auth_limiter: &IpAuthRateLimiter,
    claim_limiter: &IpAuthRateLimiter,
    pair_store: &PairingCodeStore,
    debug_store: &DebugReportStore,
    billing: &billing::BillingService,
) {
    let request = tokio::time::timeout(HTTP_REQUEST_DEADLINE, read_bounded_http_request(tcp)).await;
    let Ok(Some((method, path, query, headers, body))) = request else {
        write_http_json(
            tcp,
            "400 Bad Request",
            "{\"ok\":false,\"error\":\"Malformed HTTP request\"}\n",
        )
        .await;
        return;
    };

    if billing::is_billing_path(&path) {
        let (status, content_type, resp_body) = billing::handle_billing_request(
            billing, peer_ip, &method, &path, &query, &headers, &body,
        )
        .await;
        write_http_bytes(tcp, status, content_type, &resp_body).await;
        return;
    }

    if (method == "GET" || method == "HEAD") && path == "/" {
        let accepts_html = headers
            .iter()
            .find(|(k, _)| k == "accept")
            .map(|(_, v)| v.to_ascii_lowercase().contains("text/html"))
            .unwrap_or(false);
        if accepts_html {
            let (status, content_type, resp_body) = billing::handle_billing_request(
                billing,
                peer_ip,
                &method,
                "/landing",
                &query,
                &headers,
                &[],
            )
            .await;
            write_http_bytes(tcp, status, content_type, &resp_body).await;
            return;
        }
    }

    if method == "POST" && path == "/debug/report" {
        let mut parsed: serde_json::Value = match serde_json::from_slice::<serde_json::Value>(&body)
        {
            Ok(v) if v.is_object() => v,
            _ => {
                write_http_json(
                    tcp,
                    "400 Bad Request",
                    "{\"ok\":false,\"error\":\"Invalid JSON report body\"}\n",
                )
                .await;
                return;
            }
        };
        scrub_debug_json(&mut parsed);
        let Some(report_id) = debug_store.submit(peer_ip, parsed.clone()).await else {
            write_http_json(
                tcp,
                "429 Too Many Requests",
                "{\"ok\":false,\"error\":\"Too many bug reports; try again shortly\"}\n",
            )
            .await;
            return;
        };
        let app_ver = log_label(parsed.get("app_version"));
        let mode = log_label(parsed.get("mode"));
        info!(
            report_id = %report_id,
            app_version = %app_ver,
            mode = %mode,
            "received anonymized debug report"
        );
        let resp = serde_json::json!({
            "ok": true,
            "report_id": report_id,
            "stored": true,
        })
        .to_string();
        write_http_json(tcp, "200 OK", &format!("{resp}\n")).await;
        return;
    }

    if method == "GET" && (path == "/debug/reports" || path == "/debug/latest") {
        let expected = format!("Bearer {auth_token}");
        let provided = headers
            .iter()
            .find(|(k, _)| k == "authorization")
            .map(|(_, v)| v.as_str())
            .unwrap_or("");
        if !constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
            refuse_operator_request(tcp, auth_limiter, peer_ip).await;
            return;
        }
        auth_limiter.record_success(peer_ip).await;
        let payload = if path == "/debug/latest" {
            let latest = debug_store.latest().await.map(|r| r.to_json());
            serde_json::json!({ "ok": true, "report": latest }).to_string()
        } else {
            let reports: Vec<serde_json::Value> = debug_store
                .list()
                .await
                .into_iter()
                .map(|r| r.to_json())
                .collect();
            serde_json::json!({ "ok": true, "count": reports.len(), "reports": reports })
                .to_string()
        };
        write_http_json(tcp, "200 OK", &format!("{payload}\n")).await;
        return;
    }

    if method == "POST" && path == "/pair/issue" {
        let expected = format!("Bearer {auth_token}");
        let provided = headers
            .iter()
            .find(|(k, _)| k == "authorization")
            .map(|(_, v)| v.as_str())
            .unwrap_or("");
        if !constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
            refuse_operator_request(tcp, auth_limiter, peer_ip).await;
            return;
        }
        auth_limiter.record_success(peer_ip).await;
        match pair_store.issue().await {
            Ok((raw_code, formatted, expires_in_secs)) => {
                let payload = serde_json::json!({
                    "ok": true,
                    "code": formatted,
                    "raw_code": raw_code,
                    "expires_in_secs": expires_in_secs,
                    "ws_path": "/mux",
                })
                .to_string();
                write_http_json(tcp, "200 OK", &format!("{payload}\n")).await;
            }
            Err(_) => {
                write_http_json(
                    tcp,
                    "500 Internal Server Error",
                    "{\"ok\":false,\"error\":\"Failed to issue pairing code\"}\n",
                )
                .await;
            }
        }
        return;
    }

    if method == "POST" && path == "/pair/claim" {
        if claim_limiter.check(peer_ip).await.is_err() {
            write_too_many_attempts(tcp).await;
            return;
        }
        let parsed: serde_json::Value = match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(_) => {
                claim_limiter.record_failure(peer_ip).await;
                write_http_json(
                    tcp,
                    "400 Bad Request",
                    "{\"ok\":false,\"error\":\"Invalid JSON body\"}\n",
                )
                .await;
                return;
            }
        };
        let code = parsed.get("code").and_then(|v| v.as_str()).unwrap_or("");
        if !pair_store.claim(code).await {
            claim_limiter.record_failure(peer_ip).await;
            write_http_json(
                tcp,
                "401 Unauthorized",
                "{\"ok\":false,\"error\":\"Invalid or expired pairing code\"}\n",
            )
            .await;
            return;
        }
        claim_limiter.record_success(peer_ip).await;
        let (device_id, device_token) = match device_tokens.issue() {
            Ok(issued) => issued,
            Err(_) => {
                write_http_json(
                    tcp,
                    "500 Internal Server Error",
                    "{\"ok\":false,\"error\":\"Failed to issue device token\"}\n",
                )
                .await;
                return;
            }
        };
        // The id is what an operator needs to revoke this device; it is not a secret.
        info!(device_id = %device_id, "paired a new device");
        let payload = serde_json::json!({
            "ok": true,
            "ws_path": "/mux",
            "device_id": device_id,
            "auth_token": device_token,
            "carriers": 8,
        })
        .to_string();
        write_http_json(tcp, "200 OK", &format!("{payload}\n")).await;
        return;
    }

    let body = format!(
        "{{\"ok\":true,\"service\":\"skymux-ws-relay\",\"ws_path\":\"/mux\",\"zero_knowledge\":{}}}\n",
        config.zero_knowledge
    );
    write_http_json(tcp, "200 OK", &body).await;
}

/// Run a WebSocket (`ws://` behind TLS edge proxy like Replit Reserved VM or Cloudflare) relay.
/// Plain HTTP `GET /health` or `GET /` returns 200 OK JSON for deployment health checks;
/// `POST /pair/issue` (authenticated) and `POST /pair/claim` handle 6-digit one-time device pairing;
/// WebSocket upgrades require the operator token, a paired device token or an active pass.
pub async fn run_ws_relay(config: RelayConfig, auth_token: String) -> Result<()> {
    validate_auth_token(&auth_token)?;
    let listener = TcpListener::bind(&config.listen_addr).await?;
    let edge_tls = build_edge_tls_config(if config.zero_knowledge {
        None
    } else {
        config.edge_ca_cert.as_ref()
    })?;
    let dns_ttl = if config.zero_knowledge {
        0
    } else {
        config.dns_cache_ttl_secs
    };
    let dns_cache = Arc::new(DnsCache::new(
        dns_ttl,
        config.effective_dns_cache_max_entries(),
    ));
    let max_connections = config.effective_max_connections();
    let conn_sem = Arc::new(Semaphore::new(max_connections));
    let auth_limiter = Arc::new(IpAuthRateLimiter::from_config(&config));
    // Separate, so a client retrying a wrong token does not stop others from pairing.
    let claim_limiter = Arc::new(IpAuthRateLimiter::from_config(&config));
    let pass_gate = Arc::new(PassGate::default());
    let pair_store = Arc::new(PairingCodeStore::new());
    let debug_store = Arc::new(DebugReportStore::new());
    let billing = billing::BillingService::new_from_env();
    if let Err(e) = billing.ensure_schema().await {
        warn!(error = %e, "billing database is not ready; checkout stays closed until it answers");
    }
    let config = Arc::new(config);
    let device_tokens = Arc::new(DeviceTokens::from_env(&auth_token));
    let auth_token = Arc::new(auth_token);
    let active_interactive = Arc::new(AtomicUsize::new(0));
    info!(
        listen = %config.listen_addr,
        zero_knowledge = config.zero_knowledge,
        "SkyMux WebSocket relay listening"
    );

    loop {
        let (mut tcp, peer) = listener.accept().await?;
        let socket_ip = peer.ip();
        let Ok(conn_permit) = conn_sem.clone().try_acquire_owned() else {
            if !config.zero_knowledge {
                warn!(
                    %peer,
                    max_connections,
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
        let device_tokens = device_tokens.clone();
        let auth_limiter = auth_limiter.clone();
        let claim_limiter = claim_limiter.clone();
        let pass_gate = pass_gate.clone();
        let pair_store = pair_store.clone();
        let debug_store = debug_store.clone();
        let billing = billing.clone();
        let active_interactive = active_interactive.clone();

        tokio::spawn(async move {
            let _conn_permit = conn_permit;
            let _ = tune_tcp_stream(&tcp, config.mss);
            let Some(peek_buf) = peek_http_head(&tcp, Duration::from_secs(5)).await else {
                return;
            };
            let head_raw = String::from_utf8_lossy(&peek_buf);
            let forwarded = forwarded_for(&head_raw);
            if !forwarded.is_empty() && !config.trusted_proxies.contains(socket_ip) {
                warn_untrusted_proxy();
            }
            let peer_ip = config.trusted_proxies.client_ip(socket_ip, &forwarded);
            let head = head_raw.to_ascii_lowercase();
            if !head.contains("upgrade: websocket") {
                handle_ws_relay_http(
                    &mut tcp,
                    peer_ip,
                    &config,
                    &auth_token,
                    &device_tokens,
                    &auth_limiter,
                    &claim_limiter,
                    &pair_store,
                    &debug_store,
                    &billing,
                )
                .await;
                return;
            }

            let (pass_lease, throttled) = match pass_in_head(&head_raw) {
                Some(code) => match pass_gate.decide(&billing, peer_ip, code).await {
                    Ok(lease) => (Some(lease), false),
                    Err(refusal) => (None, refusal == PassRefusal::Throttled),
                },
                None => (None, false),
            };

            let anon_paid_ok = pass_lease.is_some();
            let expected = format!("Bearer {}", auth_token);
            #[allow(clippy::result_large_err)]
            let auth_cb = move |req: &Request,
                                resp: Response|
                  -> std::result::Result<Response, ErrorResponse> {
                if anon_paid_ok {
                    return Ok(resp);
                }
                let provided = req
                    .headers()
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                let is_device = provided
                    .strip_prefix("Bearer ")
                    .is_some_and(|token| device_tokens.is_valid(token));
                if is_device || constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
                    Ok(resp)
                } else {
                    if throttled {
                        let mut err = ErrorResponse::new(None);
                        *err.status_mut() = StatusCode::TOO_MANY_REQUESTS;
                        return Err(err);
                    }
                    let mut err = ErrorResponse::new(Some(
                        "Unauthorized — provide operator token or active SKYMUX anonymous plan code (/pricing)".to_string(),
                    ));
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
                    let max_ctrl_per_sec = config.max_pings_per_sec;
                    let _pump_out = AbortOnDrop(tokio::spawn(async move {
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
                    }));
                    let _pump_in = AbortOnDrop(tokio::spawn(async move {
                        let mut ctrl_limiter = WindowCounter::new(max_ctrl_per_sec);
                        while let Some(Ok(msg)) = ws_rx.next().await {
                            match msg {
                                Message::Binary(data) => {
                                    if b_wr.write_all(&data).await.is_err() {
                                        break;
                                    }
                                }
                                Message::Close(_) => break,
                                Message::Ping(_) | Message::Pong(_) => {
                                    if !ctrl_limiter.check_and_increment() {
                                        break;
                                    }
                                }
                                _ => {
                                    // Reject unexpected Text/Frame messages to prevent WS control floods.
                                    break;
                                }
                            }
                        }
                        let _ = b_wr.shutdown().await;
                    }));

                    let carrier = handle_carrier(
                        relay_io,
                        edge_tls,
                        config.clone(),
                        dns_cache,
                        active_interactive,
                    );
                    let result = match &pass_lease {
                        // A connection opened on a pass closes when the pass does.
                        Some(lease) => tokio::select! {
                            result = carrier => result,
                            () = lease.ended() => Ok(()),
                        },
                        None => carrier.await,
                    };
                    if let Err(e) = result {
                        if !config.zero_knowledge {
                            debug!(%peer, error = %e, "ws carrier ended");
                        }
                    }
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
