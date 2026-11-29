pub mod routes;
pub mod security;

use crate::auth::ProxyAuth;
use crate::control::routes::{handle_control_http, write_control_response};
use crate::lan_share::{detect_lan_ipv4_candidates, select_lan_ipv4_candidates};
use serde::Serialize;
use skymux_core::CarrierPool;
use skymux_proto::security::PerIpRateLimiter;
use skymux_proto::EgressPolicy;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use tracing::debug;

#[derive(Clone)]
pub(crate) struct ControlServerState {
    pub(crate) pool: Arc<CarrierPool>,
    pub(crate) bound_addr: SocketAddr,
    pub(crate) socks_proxy_port: u16,
    pub(crate) http_proxy_port: u16,
    pub(crate) accel_proxy_port: Option<u16>,
    pub(crate) socks_addr: String,
    pub(crate) accel_addr: Option<String>,
    pub(crate) proxy_bound_ips: Vec<IpAddr>,
    pub(crate) lan_share_enabled: bool,
    pub(crate) lan_share_ips_override: Option<Vec<Ipv4Addr>>,
    pub(crate) proxy_auth: Option<Arc<ProxyAuth>>,
    pub(crate) auth_token: Option<Arc<String>>,
    pub(crate) probe_egress_policy: Arc<EgressPolicy>,
    pub(crate) probe_semaphore: Arc<Semaphore>,
    pub(crate) probe_timeout: Duration,
    pub(crate) rate_limiter: Arc<PerIpRateLimiter>,
    pub(crate) header_timeout: Duration,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct LanShareStatus {
    pub(crate) enabled: bool,
    pub(crate) proxy_auth_enabled: bool,
    pub(crate) socks_port: u16,
    pub(crate) http_port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) accel_port: Option<u16>,
    pub(crate) lan_ips: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct StatusResponse {
    #[serde(flatten)]
    pub(crate) metrics: skymux_core::PoolMetrics,
    pub(crate) lan_share: LanShareStatus,
}

#[derive(Serialize)]
pub(crate) struct LanShareCredentialsResponse<'a> {
    pub(crate) enabled: bool,
    pub(crate) proxy_auth_enabled: bool,
    pub(crate) socks_port: u16,
    pub(crate) http_port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) accel_port: Option<u16>,
    pub(crate) lan_ips: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) username: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) password: Option<&'a str>,
}

pub(crate) fn resolve_lan_share_ips(state: &ControlServerState) -> Vec<String> {
    if !state.lan_share_enabled {
        return Vec::new();
    }
    match &state.lan_share_ips_override {
        Some(override_ips) => select_lan_ipv4_candidates(&[], override_ips, &[]),
        None => detect_lan_ipv4_candidates(&state.proxy_bound_ips),
    }
}

pub(crate) fn spawn_control_server(
    ctrl_listener: TcpListener,
    ctrl_state: Arc<ControlServerState>,
    ctrl_tls_acceptor: Option<TlsAcceptor>,
    max_concurrent_connections: usize,
) -> JoinHandle<()> {
    let ctrl_conn_sem = Arc::new(Semaphore::new(max_concurrent_connections));
    let ctrl_reject_sem = Arc::new(Semaphore::new(16));

    tokio::spawn(async move {
        loop {
            match ctrl_listener.accept().await {
                Ok((mut stream, peer_addr)) => {
                    let _ = stream.set_nodelay(true);
                    match ctrl_conn_sem.clone().try_acquire_owned() {
                        Ok(permit) => {
                            let state = ctrl_state.clone();
                            let acceptor = ctrl_tls_acceptor.clone();
                            tokio::spawn(async move {
                                let _permit = permit;
                                if let Some(acceptor) = acceptor {
                                    // Avoid spending TLS handshake CPU on peers already over rate limit.
                                    if state.rate_limiter.is_currently_limited(peer_addr.ip()) {
                                        debug!(peer = %peer_addr, "dropping rate-limited control TLS peer before handshake");
                                        return;
                                    }
                                    match tokio::time::timeout(
                                        Duration::from_secs(5),
                                        acceptor.accept(stream),
                                    )
                                    .await
                                    {
                                        Ok(Ok(tls_stream)) => {
                                            let _ = handle_control_http(
                                                tls_stream,
                                                peer_addr.ip(),
                                                state,
                                            )
                                            .await;
                                        }
                                        Ok(Err(e)) => {
                                            debug!(error = %e, "control TLS handshake failed");
                                        }
                                        Err(_) => {
                                            debug!("control TLS handshake timed out");
                                        }
                                    }
                                } else {
                                    let _ =
                                        handle_control_http(stream, peer_addr.ip(), state).await;
                                }
                            });
                        }
                        Err(_) => {
                            if ctrl_tls_acceptor.is_none() {
                                if let Ok(rpermit) = ctrl_reject_sem.clone().try_acquire_owned() {
                                    tokio::spawn(async move {
                                        let _permit = rpermit;
                                        let _ = tokio::time::timeout(
                                            Duration::from_millis(250),
                                            write_control_response(
                                                &mut stream,
                                                "503 Service Unavailable",
                                                "application/json",
                                                &[("Retry-After", "1")],
                                                "{\"error\":\"too many concurrent connections\"}\n",
                                            ),
                                        )
                                        .await;
                                    });
                                } else {
                                    drop(stream);
                                }
                            } else {
                                drop(stream);
                            }
                        }
                    }
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
    })
}
