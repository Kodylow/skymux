//! Accepts connections to the control address.

use super::routes::{handle_control_http, write_control_response};
use super::state::ControlServerState;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio_rustls::TlsAcceptor;
use tracing::debug;

/// Answer the dashboard and the apps until dropped.
pub(crate) async fn run_control_server(
    ctrl_listener: TcpListener,
    ctrl_state: Arc<ControlServerState>,
    ctrl_tls_acceptor: Option<TlsAcceptor>,
    max_concurrent_connections: usize,
) {
    let ctrl_conn_sem = Arc::new(Semaphore::new(max_concurrent_connections));
    let ctrl_reject_sem = Arc::new(Semaphore::new(16));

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
                                        let _ =
                                            handle_control_http(tls_stream, peer_addr.ip(), state)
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
                                let _ = handle_control_http(stream, peer_addr.ip(), state).await;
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
}
