//! The relay's WebSocket port: tunnels, pairing, health checks, and whatever its [`App`] adds.

use crate::app::{Admission, App, Guest};
use crate::auth::IpAuthRateLimiter;
use crate::carrier::{accept_carrier, handle_carrier, report_congestion_control, Client};
use crate::config::{validate_auth_token, RelayConfig};
use crate::device_token::DeviceTokens;
use crate::dns::{build_edge_tls_config, DnsCache};
use crate::express::Owner;
use crate::http::{HttpRequest, HttpResponse};
use crate::origin::EdgeUpstream;
use crate::pairing::PairingCodeStore;
use crate::stream::InteractiveRegistry;
use crate::trusted_proxy::forwarded_for;
use crate::ws_io::WsIo;
use anyhow::Result;
use serde_json::json;
use skymux_net::{constant_time_eq, tune_tcp_stream};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Once};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tracing::{debug, info, warn};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(12);

/// Tell the operator once that every user behind their proxy shares one set of limits.
fn warn_untrusted_proxy() {
    static WARNED: Once = Once::new();
    WARNED.call_once(|| {
        warn!(
            "ignoring X-Forwarded-For from a proxy that is not trusted; if the relay runs behind \
             one, list it in SKYMUX_TRUSTED_PROXIES so its users stop sharing one attempt limit. \
             GET /debug/proxy with the operator token suggests the value"
        );
    });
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

/// The bearer token in a raw request head, if it carries one.
fn bearer_in_head(head: &str) -> Option<&str> {
    head.split("\r\n")
        .skip(1)
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("authorization"))
        .and_then(|(_, value)| value.trim().split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, token)| token.trim())
}

struct WsRelay {
    config: Arc<RelayConfig>,
    app: Arc<dyn App>,
    auth_token: String,
    device_tokens: DeviceTokens,
    auth_limiter: IpAuthRateLimiter,
    /// Separate, so a client retrying a wrong token does not stop others from pairing.
    claim_limiter: IpAuthRateLimiter,
    pair_store: PairingCodeStore,
    edge_tls: Arc<EdgeUpstream>,
    dns_cache: Arc<DnsCache>,
    interactive: InteractiveRegistry,
    congestion_control: serde_json::Value,
}

/// Run a relay for WebSocket tunnels, behind a front end that adds HTTPS, such as Caddy, Replit or
/// Cloudflare. Tunnels need the operator token, a paired device's token, or the `app`'s consent.
pub async fn run_ws_relay(
    config: RelayConfig,
    auth_token: String,
    app: Arc<dyn App>,
) -> Result<()> {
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
    let max_connections = config.effective_max_connections();
    let conn_sem = Arc::new(Semaphore::new(max_connections));
    info!(
        listen = %config.listen_addr,
        zero_knowledge = config.zero_knowledge,
        "SkyMux WebSocket relay listening"
    );
    let relay = Arc::new(WsRelay {
        app,
        device_tokens: DeviceTokens::from_env(&auth_token),
        auth_token,
        auth_limiter: IpAuthRateLimiter::from_config(&config),
        claim_limiter: IpAuthRateLimiter::from_config(&config),
        pair_store: PairingCodeStore::new(),
        edge_tls,
        dns_cache: Arc::new(DnsCache::new(
            dns_ttl,
            config.effective_dns_cache_max_entries(),
        )),
        interactive: InteractiveRegistry::default(),
        congestion_control: serde_json::to_value(report_congestion_control(true))?,
        config: Arc::new(config),
    });

    loop {
        let (tcp, peer) = accept_carrier(&listener).await;
        let Ok(conn_permit) = conn_sem.clone().try_acquire_owned() else {
            if !relay.config.zero_knowledge {
                warn!(
                    %peer,
                    max_connections,
                    "ws carrier rejected: connection cap reached"
                );
            }
            continue;
        };
        let relay = relay.clone();
        tokio::spawn(async move {
            let _conn_permit = conn_permit;
            relay.serve(tcp, peer).await;
        });
    }
}

impl WsRelay {
    async fn serve(&self, mut tcp: TcpStream, peer: SocketAddr) {
        let _ = tune_tcp_stream(&tcp, self.config.mss);
        let Some(head) = peek_http_head(&tcp, Duration::from_secs(5)).await else {
            return;
        };
        let text = String::from_utf8_lossy(&head);
        let forwarded = forwarded_for(&text);
        if !forwarded.is_empty() && !self.config.trusted_proxies.trusts(peer.ip()) {
            warn_untrusted_proxy();
        }
        let peer_ip = self.config.trusted_proxies.client_ip(peer.ip(), &forwarded);
        let tunnel_token = text
            .to_ascii_lowercase()
            .contains("upgrade: websocket")
            .then(|| bearer_in_head(&text).unwrap_or_default().to_string());
        drop(text);
        // Tunnels stay open for hours, so don't keep the request around.
        drop(head);
        if let Some(token) = tunnel_token {
            self.serve_tunnel(tcp, peer, peer_ip, token).await;
            return;
        }
        let (is_head, answer) = match HttpRequest::read(&mut tcp, peer_ip).await {
            Some(request) => (
                request.method == "HEAD",
                self.answer(&request, peer.ip()).await,
            ),
            None => (
                false,
                HttpResponse::error("400 Bad Request", "Malformed HTTP request"),
            ),
        };
        answer.write(&mut tcp, is_head).await;
    }

    fn is_operator(&self, authorization: &str) -> bool {
        authorization
            .strip_prefix("Bearer ")
            .is_some_and(|t| constant_time_eq(t.as_bytes(), self.auth_token.as_bytes()))
    }

    /// Whether a tunnel may open without asking the app.
    fn is_ours(&self, authorization: &str) -> bool {
        self.is_operator(authorization)
            || authorization
                .strip_prefix("Bearer ")
                .is_some_and(|token| self.device_tokens.is_valid(token))
    }

    async fn serve_tunnel(&self, tcp: TcpStream, peer: SocketAddr, peer_ip: IpAddr, token: String) {
        let is_ours = self.is_ours(&format!("Bearer {token}"));
        let (guest, refusal) = if is_ours || token.is_empty() {
            (None, StatusCode::UNAUTHORIZED)
        } else {
            match self.app.admit(peer_ip, &token).await {
                Admission::Admitted(guest) => (Some(guest), StatusCode::UNAUTHORIZED),
                Admission::Refused => (None, StatusCode::UNAUTHORIZED),
                Admission::Throttled => (None, StatusCode::TOO_MANY_REQUESTS),
            }
        };
        drop(token);
        let is_guest = guest.is_some();
        #[allow(clippy::result_large_err)]
        let authorize = |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
            let authorization = req
                .headers()
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if is_guest || self.is_ours(authorization) {
                return Ok(resp);
            }
            let mut err = ErrorResponse::new(None);
            *err.status_mut() = refusal;
            Err(err)
        };
        // The carrier writer already batches, so tungstenite should not buffer on top of it.
        let ws_config = WebSocketConfig {
            write_buffer_size: 0,
            ..WebSocketConfig::default()
        };
        let handshake =
            tokio_tungstenite::accept_hdr_async_with_config(tcp, authorize, Some(ws_config));
        let quiet = self.config.zero_knowledge;
        let ws = match tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake).await {
            Ok(Ok(ws)) => ws,
            Ok(Err(e)) => {
                if !quiet {
                    warn!(%peer, error = %e, "ws carrier rejected");
                }
                return;
            }
            Err(_) => {
                if !quiet {
                    warn!(%peer, "ws handshake timed out");
                }
                return;
            }
        };
        let (guest_id, ended) = guest.map(|Guest { id, ended }| (id, ended)).unzip();
        let carrier = handle_carrier(
            WsIo::new(ws, self.config.max_pings_per_sec),
            self.edge_tls.clone(),
            self.config.clone(),
            self.dns_cache.clone(),
            Client {
                active_interactive: self.interactive.for_client(peer_ip),
                owner: Owner::new(guest_id),
            },
        );
        let result = match ended {
            Some(ended) => tokio::select! {
                result = carrier => result,
                () = ended => Ok(()),
            },
            None => carrier.await,
        };
        if let Err(e) = result {
            if !quiet {
                debug!(%peer, error = %e, "ws carrier ended");
            }
        }
    }

    async fn answer(&self, request: &HttpRequest, socket_ip: IpAddr) -> HttpResponse {
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/pair/issue") => match self.check_operator(request).await {
                Ok(()) => self.issue_code().await,
                Err(refusal) => refusal,
            },
            ("POST", "/pair/claim") => self.claim_code(request).await,
            ("GET", "/debug/proxy") => match self.check_operator(request).await {
                // Only ever describes the operator's own request, so no visitor's address shows.
                Ok(()) => HttpResponse::json(
                    "200 OK",
                    &self.config.trusted_proxies.explain(
                        socket_ip,
                        &request
                            .headers
                            .iter()
                            .filter(|(k, _)| k == "x-forwarded-for")
                            .map(|(_, v)| v.as_str())
                            .collect::<Vec<_>>()
                            .join(","),
                    ),
                ),
                Err(refusal) => refusal,
            },
            ("GET" | "HEAD", "/health") => self.health(),
            _ => {
                if self.app.operator_only(request) {
                    if let Err(refusal) = self.check_operator(request).await {
                        return refusal;
                    }
                }
                match self.app.respond(request).await {
                    Some(answer) => answer,
                    None if request.is_read() && request.path == "/" => self.health(),
                    None => HttpResponse::error("404 Not Found", "Not found"),
                }
            }
        }
    }

    fn health(&self) -> HttpResponse {
        HttpResponse::json(
            "200 OK",
            &json!({
                "ok": true,
                "service": "skymux-ws-relay",
                "ws_path": "/mux",
                "zero_knowledge": self.config.zero_knowledge,
                "express_pages": self.config.express_pages,
                "congestion_control": self.congestion_control,
            }),
        )
    }

    /// Only wrong tokens ever reach the limiter, so the operator is never locked out by someone
    /// else at the same address.
    async fn check_operator(&self, request: &HttpRequest) -> Result<(), HttpResponse> {
        if self.is_operator(request.header("authorization")) {
            self.auth_limiter.record_success(request.peer).await;
            return Ok(());
        }
        if self.auth_limiter.check(request.peer).await.is_err() {
            return Err(too_many_attempts());
        }
        self.auth_limiter.record_failure(request.peer).await;
        Err(HttpResponse::error("401 Unauthorized", "Unauthorized"))
    }

    async fn issue_code(&self) -> HttpResponse {
        match self.pair_store.issue().await {
            Ok((raw_code, formatted, expires_in_secs)) => HttpResponse::json(
                "200 OK",
                &json!({
                    "ok": true,
                    "code": formatted,
                    "raw_code": raw_code,
                    "expires_in_secs": expires_in_secs,
                    "ws_path": "/mux",
                }),
            ),
            Err(_) => {
                HttpResponse::error("500 Internal Server Error", "Failed to issue pairing code")
            }
        }
    }

    async fn claim_code(&self, request: &HttpRequest) -> HttpResponse {
        if self.claim_limiter.check(request.peer).await.is_err() {
            return too_many_attempts();
        }
        let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(&request.body) else {
            self.claim_limiter.record_failure(request.peer).await;
            return HttpResponse::error("400 Bad Request", "Invalid JSON body");
        };
        let code = parsed.get("code").and_then(|v| v.as_str()).unwrap_or("");
        if let Err(refused) = self.pair_store.claim(code).await {
            self.claim_limiter.record_failure(request.peer).await;
            return HttpResponse::json(
                "401 Unauthorized",
                &json!({
                    "ok": false,
                    "error": refused.message(),
                    "reason": refused.reason(),
                }),
            );
        }
        self.claim_limiter.record_success(request.peer).await;
        let Ok((device_id, device_token)) = self.device_tokens.issue() else {
            return HttpResponse::error(
                "500 Internal Server Error",
                "Failed to issue device token",
            );
        };
        // The id is what an operator needs to revoke this device; it is not a secret.
        info!(device_id = %device_id, "paired a new device");
        HttpResponse::json(
            "200 OK",
            &json!({
                "ok": true,
                "ws_path": "/mux",
                "device_id": device_id,
                "auth_token": device_token,
                "carriers": 8,
            }),
        )
    }
}

fn too_many_attempts() -> HttpResponse {
    HttpResponse::error(
        "429 Too Many Requests",
        "Too many attempts; wait a minute and try again",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_bearer_token_and_ignores_the_body() {
        let head = |h: &str| format!("GET /mux HTTP/1.1\r\n{h}\r\n\r\nAuthorization: Bearer no");
        assert_eq!(
            bearer_in_head(&head("authorization: bearer a-pass")),
            Some("a-pass")
        );
        assert_eq!(bearer_in_head(&head("Authorization: Basic abc")), None);
        assert_eq!(bearer_in_head(&head("Host: relay")), None);
    }
}
