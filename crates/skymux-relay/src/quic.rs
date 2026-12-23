//! Experimental QUIC listener. Serves the same carrier protocol as [`crate::run_relay`], with
//! every QUIC stream handled as a small carrier that holds one mux stream.

use crate::auth::IpAuthRateLimiter;
use crate::carrier::handle_carrier;
use crate::config::RelayConfig;
use crate::dns::{build_edge_tls_config, DnsCache};
use crate::origin::EdgeUpstream;
use anyhow::{Context, Result};
use rustls::ServerConfig;
use skymux_quic::quinn::{Connection, Endpoint, Incoming};
use skymux_quic::{PrioritySend, QuicTuning, SendQueue};
use std::net::SocketAddr;
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

struct Shared {
    config: Arc<RelayConfig>,
    edge_tls: Arc<EdgeUpstream>,
    dns_cache: Arc<DnsCache>,
    active_interactive: Arc<AtomicUsize>,
}

/// Accept QUIC carriers on `config.listen_addr` (UDP) with the relay's mTLS configuration.
///
/// The connection cap is counted separately from the TCP listener's.
pub async fn run_quic_relay(
    config: RelayConfig,
    tls_config: Arc<ServerConfig>,
    tuning: QuicTuning,
) -> Result<()> {
    let addr: SocketAddr = config
        .listen_addr
        .parse()
        .context("QUIC listen address must be ip:port")?;
    let server = skymux_quic::server_config(&tls_config, &tuning)?;
    let endpoint =
        Endpoint::server(server, addr).with_context(|| format!("listen for QUIC on UDP {addr}"))?;

    let max_connections = config.effective_max_connections();
    let conn_sem = Arc::new(Semaphore::new(max_connections));
    let auth_limiter = IpAuthRateLimiter::from_config(&config);
    let edge_ca = config
        .edge_ca_cert
        .as_ref()
        .filter(|_| !config.zero_knowledge);
    let dns_ttl = if config.zero_knowledge {
        0
    } else {
        config.dns_cache_ttl_secs
    };
    let shared = Arc::new(Shared {
        edge_tls: build_edge_tls_config(edge_ca)?,
        dns_cache: Arc::new(DnsCache::new(
            dns_ttl,
            config.effective_dns_cache_max_entries(),
        )),
        active_interactive: Arc::new(AtomicUsize::new(0)),
        config: Arc::new(RelayConfig {
            // Keepalives travel on their own QUIC stream, so a quiet stream is not a dead one.
            // QUIC's idle timeout covers the connection instead.
            carrier_idle_timeout: Duration::ZERO,
            ..config
        }),
    });
    info!(listen = %addr, cc = tuning.congestion_control.name(), "skymux QUIC relay listening");

    while let Some(incoming) = endpoint.accept().await {
        let peer = incoming.remote_address();
        if auth_limiter.check(peer.ip()).await.is_err() {
            incoming.refuse();
            continue;
        }
        // Under load, make clients prove their address before they can hold a slot.
        if conn_sem.available_permits() <= max_connections / 2
            && !incoming.remote_address_validated()
        {
            let _ = incoming.retry();
            continue;
        }
        let Ok(permit) = conn_sem.clone().try_acquire_owned() else {
            incoming.refuse();
            continue;
        };
        let shared = shared.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let zero_knowledge = shared.config.zero_knowledge;
            match accept(incoming).await {
                Ok(conn) => serve_connection(conn, shared).await,
                // Failures are not fed to the per-IP limiter: UDP source addresses can be
                // forged, so that would let anyone lock a real client out.
                Err(e) if !zero_knowledge => warn!(%peer, error = %e, "QUIC handshake rejected"),
                Err(_) => {}
            }
        });
    }
    Ok(())
}

async fn accept(incoming: Incoming) -> Result<Connection> {
    Ok(tokio::time::timeout(Duration::from_secs(12), incoming).await??)
}

async fn serve_connection(conn: Connection, shared: Arc<Shared>) {
    let mut streams = JoinSet::new();
    let send_queue = SendQueue::default();
    while let Ok((send, recv)) = conn.accept_bi().await {
        while streams.try_join_next().is_some() {}
        let shared = shared.clone();
        let send = PrioritySend::new(send, send_queue.clone());
        streams.spawn(async move {
            let res = handle_carrier(
                tokio::io::join(recv, send),
                shared.edge_tls.clone(),
                shared.config.clone(),
                shared.dns_cache.clone(),
                shared.active_interactive.clone(),
            )
            .await;
            if let Err(e) = res {
                if !shared.config.zero_knowledge {
                    debug!(error = %e, "QUIC stream ended");
                }
            }
        });
    }
}
