//! The relay's WebSocket port: tunnels, pairing, health checks, and whatever its [`App`] adds.

use crate::app::{Admission, App, Guest};
use crate::auth::{Handshakes, IpAuthRateLimiter};
use crate::carrier::{accept_carrier, handle_carrier, listen, report_congestion_control};
use crate::config::{validate_auth_token, RelayConfig};
use crate::device_token::DeviceTokens;
use crate::dns::{build_edge_tls_config, DnsCache};
use crate::edge::OriginFetcher;
use crate::http::{HttpRequest, HttpResponse, LargeRequests};
use crate::origin::EdgeUpstream;
use crate::owner::Owner;
use crate::pairing::PairingCodeStore;
use crate::session::Sessions;
use crate::sisters::Sisters;
use crate::trusted_proxy::forwarded_for;
use crate::visitors::Visitors;
use crate::ws_io::WsIo;
use anyhow::{bail, Result};
use futures_util::future::BoxFuture;
use serde::Serialize;
use skymux_net::{
    constant_time_eq, tune_tcp_stream, CrowdStream, CrowdWatch, Head, HostCongestionControl,
};
use skymux_proto::api::{
    parse_tunnel_authorization, ClaimCode, ClaimRefused, Health, PairedDevice, CLAIM_CODE_PATH,
    EARLY_HEADER, FROM_SISTER_HEADER, HEALTH_PATH, ISSUE_CODE_PATH, PORTS_HEADER, RELAY_SERVICE,
    SEALED_HEADER, SISTERS_HEADER, TUNNEL_PATH,
};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Once};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::Semaphore;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::{HeaderValue, StatusCode};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::WebSocketStream;
use tracing::{debug, info, warn};

const MAX_HEAD_BYTES: usize = 32 * 1024;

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

/// Waits for the whole request head without consuming it, because the tunnel handshake reads it
/// again. On small packets it can arrive in many pieces. `None` when it is too slow or too long.
async fn peek_http_head(tcp: &TcpStream, timeout: Duration) -> Option<Head> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut buf = vec![0u8; 4096];
    loop {
        let n = tokio::time::timeout_at(deadline, tcp.peek(&mut buf))
            .await
            .ok()?
            .ok()?;
        if n == 0 {
            return None;
        }
        if let Some(head) = Head::parse(&buf[..n]) {
            return Some(head);
        }
        if n == buf.len() {
            if n >= MAX_HEAD_BYTES {
                return None;
            }
            buf.resize(n * 2, 0);
            continue;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// The token in a request for a tunnel, if it carries one, and the first bytes of that tunnel.
fn tunnel_authorization(head: &Head) -> Option<(&str, Vec<u8>)> {
    parse_tunnel_authorization(head.header("authorization")?)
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
    sessions: Arc<Sessions>,
    congestion_control: HostCongestionControl,
    ports_header: Option<HeaderValue>,
    /// Lets people read on the website, if the operator turned that on.
    visitors: Option<Visitors>,
    large_requests: LargeRequests,
}

/// A device's connection that was let in.
struct Tunnel {
    io: WsIo<WebSocketStream<CrowdStream>>,
    crowd: CrowdWatch,
    owner: Option<Owner>,
    /// See [`Guest::ended`].
    ended: Option<BoxFuture<'static, ()>>,
}

/// Run a relay for WebSocket tunnels, behind a front end that adds HTTPS, such as Caddy, Replit or
/// Cloudflare. Tunnels need the operator token, a paired device's token, or the `app`'s consent.
pub async fn run_ws_relay(
    config: RelayConfig,
    auth_token: String,
    app: Arc<dyn App>,
) -> Result<()> {
    validate_auth_token(&auth_token)?;
    let listeners = listen(&config).await?;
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
    let max_connections = config.connection_limit();
    let handshakes = Arc::new(Handshakes::new(Arc::new(Semaphore::new(max_connections))));
    info!(
        listen = %config.listen_addr,
        zero_knowledge = config.zero_knowledge,
        "SkyMux WebSocket relay listening"
    );
    let mut sessions = Sessions::new(&config, Some(app.clone())).await?;
    sessions.sisters = match &config.sister_key {
        Some(key) => Some(Sisters::start(&config, key)?),
        None if config.sisters.is_empty() => None,
        None => bail!("relays in other places need a key that all of them share"),
    };
    let sessions = Arc::new(sessions);
    let teaching = sessions.clone();
    tokio::spawn(async move { teaching.teach_all().await });
    let config = Arc::new(config);
    let dns_cache = Arc::new(DnsCache::new(
        dns_ttl,
        config.effective_dns_cache_max_entries(),
    ));
    let visitors = Visitors::new(&OriginFetcher {
        config: config.clone(),
        dns_cache: dns_cache.clone(),
        upstream: edge_tls.clone(),
        owner: None,
    })?;
    let relay = Arc::new(WsRelay {
        app,
        visitors,
        large_requests: LargeRequests::default(),
        device_tokens: DeviceTokens::from_env(&auth_token),
        auth_token,
        auth_limiter: IpAuthRateLimiter::from_config(&config),
        claim_limiter: IpAuthRateLimiter::from_config(&config),
        pair_store: PairingCodeStore::new(),
        edge_tls,
        dns_cache,
        sessions,
        congestion_control: report_congestion_control(true),
        ports_header: match config.public_ports.as_slice() {
            [] => None,
            ports => {
                let ports: Vec<String> = ports.iter().map(u16::to_string).collect();
                Some(HeaderValue::from_str(&ports.join(","))?)
            }
        },
        config,
    });

    loop {
        let (tcp, peer) = accept_carrier(&listeners).await;
        let Some(mut handshake) = handshakes.begin(peer.ip()) else {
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
            // Whoever only looks at the website never gets further, and makes room for devices.
            let tunnel = tokio::select! {
                tunnel = relay.serve(tcp, peer) => tunnel,
                () = handshake.evicted() => return,
            };
            let Some((tunnel, _conn_permit)) = tunnel.zip(handshake.finish()) else {
                return;
            };
            relay.carry(tunnel, peer).await;
        });
    }
}

impl WsRelay {
    /// Answers a request, or returns the tunnel that it opened.
    async fn serve(&self, mut tcp: TcpStream, peer: SocketAddr) -> Option<Tunnel> {
        let _ = tune_tcp_stream(&tcp);
        let head = peek_http_head(&tcp, Duration::from_secs(5)).await?;
        let forwarded = forwarded_for(&head);
        if !forwarded.is_empty() && !self.config.trusted_proxies.trusts(peer.ip()) {
            warn_untrusted_proxy();
        }
        let peer_ip = self.config.trusted_proxies.client_ip(peer.ip(), &forwarded);
        let tunnel_token = head
            .header("upgrade")
            .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
            .then(|| {
                let (token, early) = tunnel_authorization(&head).unwrap_or_default();
                (token.to_string(), early)
            });
        // Tunnels stay open for hours, so don't keep the request around.
        drop(head);
        if let Some((token, early)) = tunnel_token {
            return self.open_tunnel(tcp, peer, peer_ip, token, early).await;
        }
        let request = HttpRequest::read(&mut tcp, peer_ip, &self.large_requests).await;
        let (request, place) = request.unzip();
        if let (Some(request), Some(visitors)) = (&request, &self.visitors) {
            if Visitors::is_for_us(&request.path) {
                if let Err(e) = visitors.serve(&mut tcp, request).await {
                    // Without the address, which is the visitor's business.
                    debug!(error = %e, "a visitor's page broke off");
                }
                return None;
            }
        }
        let (is_head, answer) = match request {
            Some(request) => (
                request.method == "HEAD",
                self.answer(&request, peer.ip()).await,
            ),
            None => (
                false,
                HttpResponse::error("400 Bad Request", "Malformed HTTP request"),
            ),
        };
        drop(place);
        answer.write(&mut tcp, is_head).await;
        None
    }

    /// A relay with the sister key connected from `peer_ip`, and says where it can be reached.
    fn meet_sister(&self, address: &str, peer_ip: IpAddr) {
        let sisters = self.sessions.sisters.as_ref();
        if let Some(sisters) = sisters.filter(|_| !address.is_empty()) {
            if let Err(error) = sisters.add(address, &peer_ip.to_string()) {
                warn!(%error, %peer_ip, "can't connect back to a sister relay");
            }
        }
    }

    fn is_sister(&self, token: &str) -> bool {
        let key = self.config.sister_key.as_ref();
        key.is_some_and(|key| constant_time_eq(token.as_bytes(), key.as_str().as_bytes()))
    }

    fn sister_names(&self) -> Option<HeaderValue> {
        let names = self.sessions.sisters.as_ref()?.names()?;
        HeaderValue::from_str(&names).ok()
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
                .is_some_and(|token| self.device_tokens.device_id(token).is_some())
    }

    /// Opens the tunnel that `token` asks for. `early` holds its first bytes, if they came along.
    async fn open_tunnel(
        &self,
        tcp: TcpStream,
        peer: SocketAddr,
        peer_ip: IpAddr,
        token: String,
        early: Vec<u8>,
    ) -> Option<Tunnel> {
        let (tcp, crowd) = CrowdStream::new(tcp);
        let is_ours = self.is_ours(&format!("Bearer {token}"));
        let from_sister = self.is_sister(&token);
        let (guest, refusal) = if is_ours || from_sister || token.is_empty() {
            (None, StatusCode::UNAUTHORIZED)
        } else {
            match self.app.admit(peer_ip, &token).await {
                Admission::Admitted(guest) => (Some(guest), StatusCode::UNAUTHORIZED),
                Admission::Refused => (None, StatusCode::UNAUTHORIZED),
                Admission::Throttled => (None, StatusCode::TOO_MANY_REQUESTS),
                Admission::Unavailable => (None, StatusCode::SERVICE_UNAVAILABLE),
            }
        };
        let device = self.device_tokens.device_id(&token);
        let device = device.map(|id| Owner::Device(id.to_string()));
        drop(token);
        let is_guest = guest.is_some();
        let has_early = !early.is_empty();
        #[allow(clippy::result_large_err)]
        let authorize = |req: &Request, mut resp: Response| -> Result<Response, ErrorResponse> {
            if is_guest || from_sister || is_ours {
                if self.config.sealed_express.is_some() {
                    resp.headers_mut()
                        .insert(SEALED_HEADER, HeaderValue::from_static("1"));
                }
                if has_early {
                    resp.headers_mut()
                        .insert(EARLY_HEADER, HeaderValue::from_static("1"));
                }
                if from_sister {
                    let address = req.headers().get(FROM_SISTER_HEADER);
                    let address = address.and_then(|a| a.to_str().ok());
                    self.meet_sister(address.unwrap_or_default(), peer_ip);
                }
                // A pass is only known here, so its holder has to stay.
                if let Some(named) = self.sister_names().filter(|_| !is_guest) {
                    resp.headers_mut().insert(SISTERS_HEADER, named);
                }
                if let Some(ports) = self.ports_header.clone() {
                    resp.headers_mut().insert(PORTS_HEADER, ports);
                }
                return Ok(resp);
            }
            let mut err = ErrorResponse::new(None);
            *err.status_mut() = refusal;
            if has_early {
                // Then the device knows that the refusal is the relay's own.
                err.headers_mut()
                    .insert(EARLY_HEADER, HeaderValue::from_static("1"));
            }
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
                return None;
            }
            Err(_) => {
                if !quiet {
                    warn!(%peer, "ws handshake timed out");
                }
                return None;
            }
        };
        let device = if from_sister {
            Some(Owner::Sister)
        } else {
            device
        };
        let (guest_id, ended) = guest.map(|Guest { id, ended }| (id, ended)).unzip();
        Some(Tunnel {
            io: WsIo::new(ws, early, self.config.max_pings_per_sec),
            crowd,
            owner: guest_id.map(Owner::Pass).or(device),
            ended,
        })
    }

    async fn carry(&self, tunnel: Tunnel, peer: SocketAddr) {
        let carrier = handle_carrier(
            tunnel.io,
            Some(tunnel.crowd),
            self.edge_tls.clone(),
            self.config.clone(),
            self.dns_cache.clone(),
            self.sessions.clone(),
            tunnel.owner,
        );
        let result = match tunnel.ended {
            Some(ended) => tokio::select! {
                result = carrier => result,
                () = ended => Ok(()),
            },
            None => carrier.await,
        };
        if let Err(e) = result {
            if !self.config.zero_knowledge {
                debug!(%peer, error = %e, "ws carrier ended");
            }
        }
    }

    async fn answer(&self, request: &HttpRequest, socket_ip: IpAddr) -> HttpResponse {
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", ISSUE_CODE_PATH) => match self.check_operator(request).await {
                Ok(()) => self.issue_code().await,
                Err(refusal) => refusal,
            },
            ("POST", CLAIM_CODE_PATH) => self.claim_code(request).await,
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
            ("GET" | "HEAD", HEALTH_PATH) => self.health(),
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
        #[derive(Serialize)]
        struct Answer<'a> {
            #[serde(flatten)]
            health: Health,
            congestion_control: &'a HostCongestionControl,
        }
        HttpResponse::json(
            "200 OK",
            &Answer {
                health: Health {
                    ok: true,
                    service: RELAY_SERVICE.into(),
                    zero_knowledge: self.config.zero_knowledge,
                    express_pages: self.config.express_pages
                        || self.config.sealed_express.is_some(),
                },
                congestion_control: &self.congestion_control,
            },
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
            Ok(issued) => HttpResponse::json("200 OK", &issued),
            Err(_) => {
                HttpResponse::error("500 Internal Server Error", "Failed to issue pairing code")
            }
        }
    }

    async fn claim_code(&self, request: &HttpRequest) -> HttpResponse {
        if self.claim_limiter.check(request.peer).await.is_err() {
            return too_many_attempts();
        }
        let Ok(ClaimCode { code }) = serde_json::from_slice(&request.body) else {
            self.claim_limiter.record_failure(request.peer).await;
            return HttpResponse::error("400 Bad Request", "Invalid JSON body");
        };
        if let Err(reason) = self.pair_store.claim(&code).await {
            self.claim_limiter.record_failure(request.peer).await;
            return HttpResponse::json(
                "401 Unauthorized",
                &ClaimRefused {
                    ok: false,
                    error: reason.to_string(),
                    reason,
                },
            );
        }
        self.claim_limiter.record_success(request.peer).await;
        let Ok((device_id, auth_token)) = self.device_tokens.issue() else {
            return HttpResponse::error(
                "500 Internal Server Error",
                "Failed to issue device token",
            );
        };
        // The id is what an operator needs to revoke this device; it is not a secret.
        info!(device_id = %device_id, "paired a new device");
        HttpResponse::json(
            "200 OK",
            &PairedDevice {
                ok: true,
                device_id,
                auth_token,
                ws_path: TUNNEL_PATH.into(),
            },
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
        let head = |h: &str| {
            Head::parse(
                format!("GET /mux HTTP/1.1\r\n{h}\r\n\r\nAuthorization: Bearer no").as_bytes(),
            )
            .unwrap()
        };
        assert_eq!(
            tunnel_authorization(&head("authorization: bearer a-pass")),
            Some(("a-pass", Vec::new()))
        );
        assert_eq!(
            tunnel_authorization(&head("Authorization: Basic abc")),
            None
        );
        assert_eq!(tunnel_authorization(&head("Host: relay")), None);
    }
}
