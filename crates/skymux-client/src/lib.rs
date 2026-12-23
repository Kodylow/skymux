pub mod app_stream;
pub mod app_traffic;
pub mod auth;
pub mod cache;
pub mod config;
pub mod control;
pub mod direct;
pub mod lan_share;
pub mod pac;
pub mod probe;
pub mod proxy;

pub use app_stream::AppStream;
pub use app_traffic::AppTraffic;
pub use auth::ProxyAuth;
pub use config::{
    ClientListenConfig, DEFAULT_CONTROL_HEADER_TIMEOUT, DEFAULT_CONTROL_MAX_CONCURRENT_CONNS,
    DEFAULT_CONTROL_RATE_LIMIT_MAX_REQUESTS, DEFAULT_CONTROL_RATE_LIMIT_WINDOW,
    DEFAULT_MAX_CONCURRENT_PROBES, DEFAULT_PROBE_TIMEOUT, DEFAULT_PROBE_URL, MAX_PROBE_REDIRECTS,
    MAX_PROBE_RESPONSE_BYTES, MAX_PROBE_ROUNDS,
};
pub use lan_share::detect_lan_ipv4_candidates;
pub use probe::{
    build_pinned_edge_url, compare_with_direct, parse_probe_url, probe_http_via_edge_pinned,
    probe_http_via_socks_with_policy, resolve_and_validate_probe_target,
    resolve_and_validate_probe_target_with_deadline, run_ab_probe, run_ab_probe_with_policy,
    run_ab_probe_with_policy_and_deadline, validate_egress_addrs, ParsedProbeUrl, ProbeError,
};

use anyhow::{anyhow, Result};
use cache::EdgeCache;
use config::is_loopback_ip;
use control::{spawn_control_server, ControlServerState};
use proxy::edge::handle_accel_edge;
use proxy::http_connect::handle_http;
use proxy::socks5::handle_socks5;
use skymux_core::CarrierPool;
use skymux_net::PerIpRateLimiter;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio_rustls::TlsAcceptor;
use tracing::{debug, info, warn};

pub async fn run_client_listeners(pool: Arc<CarrierPool>, cfg: ClientListenConfig) -> Result<()> {
    if cfg.max_concurrent_probes == 0 {
        return Err(anyhow!("max_concurrent_probes must be at least 1"));
    }
    if cfg.probe_timeout.is_zero() {
        return Err(anyhow!("probe_timeout must be greater than zero"));
    }
    if cfg.control_max_concurrent_connections == 0 {
        return Err(anyhow!(
            "control_max_concurrent_connections must be at least 1"
        ));
    }
    if cfg.control_rate_limit_max_requests == 0 {
        return Err(anyhow!(
            "control_rate_limit_max_requests must be at least 1"
        ));
    }
    if cfg.control_rate_limit_window.is_zero() {
        return Err(anyhow!(
            "control_rate_limit_window must be greater than zero"
        ));
    }
    if cfg.control_header_timeout.is_zero() {
        return Err(anyhow!("control_header_timeout must be greater than zero"));
    }
    let proxy_auth = match cfg.proxy_auth {
        Some(auth) => {
            auth.validate()?;
            Some(Arc::new(auth))
        }
        None => None,
    };
    let auth_token = match cfg.control_auth_token {
        Some(tok) => {
            if tok.trim().is_empty() {
                return Err(anyhow!("control_auth_token must not be empty"));
            }
            Some(Arc::new(tok))
        }
        None => None,
    };

    // Validate control listener security before binding proxy ports so misconfigured
    // public control binds fail fast without opening any sockets.
    let ctrl_tls_enabled = cfg.control_tls.is_some();
    let ctrl_tls_acceptor = cfg.control_tls.map(TlsAcceptor::from);
    let ctrl_listener = if let Some(ref ctrl_addr) = cfg.control_listen {
        let listener = TcpListener::bind(ctrl_addr).await?;
        let bound_addr = listener.local_addr()?;
        if !is_loopback_ip(bound_addr.ip()) {
            if auth_token.is_none() {
                return Err(anyhow!(
                    "refusing to bind control server on non-loopback address {bound_addr} without control_auth_token"
                ));
            }
            if !ctrl_tls_enabled {
                if !cfg.allow_insecure_control_http {
                    return Err(anyhow!(
                        "refusing to bind plaintext HTTP control server on non-loopback address {bound_addr} without control_tls (configure --control-tls-cert/--control-tls-key, or pass --allow-insecure-control-http when behind a TLS reverse proxy)"
                    ));
                }
                warn!(
                    control = %bound_addr,
                    "binding plaintext HTTP control server on non-loopback address with allow_insecure_control_http=true; ensure a TLS reverse proxy protects Bearer tokens in transit"
                );
            }
        }
        Some((listener, bound_addr))
    } else {
        None
    };
    let socks_listener = TcpListener::bind(&cfg.socks_listen).await?;
    let socks_bound = socks_listener.local_addr()?;
    if !is_loopback_ip(socks_bound.ip()) && proxy_auth.is_none() {
        return Err(anyhow!(
            "refusing to bind SOCKS5 proxy on non-loopback address {socks_bound} without proxy_auth"
        ));
    }
    let http_listener = TcpListener::bind(&cfg.http_listen).await?;
    let http_bound = http_listener.local_addr()?;
    if !is_loopback_ip(http_bound.ip()) && proxy_auth.is_none() {
        return Err(anyhow!(
            "refusing to bind HTTP CONNECT proxy on non-loopback address {http_bound} without proxy_auth"
        ));
    }
    let accel_listener = if let Some(ref accel_addr) = cfg.accel_listen {
        let listener = TcpListener::bind(accel_addr).await?;
        let bound = listener.local_addr()?;
        if !is_loopback_ip(bound.ip()) && proxy_auth.is_none() {
            return Err(anyhow!(
                "refusing to bind 1-RTT Edge proxy on non-loopback address {bound} without proxy_auth"
            ));
        }
        Some((listener, bound))
    } else {
        None
    };

    let socks_bound_addr = socks_bound.to_string();
    let socks_proxy_port = socks_bound.port();
    let http_proxy_port = http_bound.port();
    let accel_bound_ip = accel_listener.as_ref().map(|(_, b)| b.ip());
    let accel_proxy_port = accel_listener.as_ref().map(|(_, b)| b.port());
    let mut proxy_bound_ips = vec![socks_bound.ip(), http_bound.ip()];
    if let Some(ip) = accel_bound_ip {
        proxy_bound_ips.push(ip);
    }
    let lan_share_enabled = cfg.lan_share
        || !is_loopback_ip(socks_bound.ip())
        || !is_loopback_ip(http_bound.ip())
        || accel_bound_ip.is_some_and(|ip| !is_loopback_ip(ip));
    let edge_cache = Arc::new(EdgeCache::new(4096));

    info!(
        socks = %cfg.socks_listen,
        http = %cfg.http_listen,
        accel = ?cfg.accel_listen,
        control = ?cfg.control_listen,
        proxy_auth = proxy_auth.is_some(),
        control_auth = auth_token.is_some(),
        control_tls = ctrl_tls_enabled,
        "skymux client listeners ready"
    );

    let p_socks = pool.clone();
    let auth_socks = proxy_auth.clone();
    let socks_task = tokio::spawn(async move {
        loop {
            match socks_listener.accept().await {
                Ok((stream, _)) => {
                    let _ = stream.set_nodelay(true);
                    let p = p_socks.clone();
                    let a = auth_socks.clone();
                    tokio::spawn(async move {
                        if let Err(e) = handle_socks5(stream, p, a).await {
                            debug!(error = %e, "socks5 session ended");
                        }
                    });
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
    });

    let p_http = pool.clone();
    let auth_http = proxy_auth.clone();
    let http_task = tokio::spawn(async move {
        loop {
            match http_listener.accept().await {
                Ok((stream, _)) => {
                    let _ = stream.set_nodelay(true);
                    let p = p_http.clone();
                    let a = auth_http.clone();
                    tokio::spawn(async move {
                        if let Err(e) = handle_http(stream, p, a).await {
                            debug!(error = %e, "http proxy session ended");
                        }
                    });
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
    });

    let (accel_bound_addr, _accel_task) = if let Some((accel_listener, bound)) = accel_listener {
        let p_accel = pool.clone();
        let c_accel = edge_cache.clone();
        let auth_accel = proxy_auth.clone();
        let task = tokio::spawn(async move {
            loop {
                match accel_listener.accept().await {
                    Ok((stream, _)) => {
                        let _ = stream.set_nodelay(true);
                        let p = p_accel.clone();
                        let c = c_accel.clone();
                        let a = auth_accel.clone();
                        tokio::spawn(async move {
                            if let Err(e) = handle_accel_edge(stream, p, c, a).await {
                                debug!(error = %e, "1-RTT edge session ended");
                            }
                        });
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                }
            }
        });
        (Some(bound.to_string()), Some(task))
    } else {
        (None, None)
    };

    let control_task = if let Some((ctrl_listener, ctrl_bound_addr)) = ctrl_listener {
        let ctrl_rate_limiter = Arc::new(PerIpRateLimiter::with_default_cap(
            cfg.control_rate_limit_max_requests,
            cfg.control_rate_limit_window,
        ));
        let ctrl_state = Arc::new(ControlServerState {
            pool: pool.clone(),
            bound_addr: ctrl_bound_addr,
            socks_proxy_port,
            http_proxy_port,
            accel_proxy_port,
            socks_addr: socks_bound_addr,
            accel_addr: accel_bound_addr,
            proxy_bound_ips,
            lan_share_enabled,
            lan_share_ips_override: cfg.lan_share_ips_override,
            proxy_auth: proxy_auth.clone(),
            auth_token,
            probe_egress_policy: Arc::new(cfg.probe_egress_policy),
            probe_semaphore: Arc::new(Semaphore::new(cfg.max_concurrent_probes)),
            probe_timeout: cfg.probe_timeout,
            rate_limiter: ctrl_rate_limiter,
            header_timeout: cfg.control_header_timeout,
        });
        Some(spawn_control_server(
            ctrl_listener,
            ctrl_state,
            ctrl_tls_acceptor,
            cfg.control_max_concurrent_connections,
        ))
    } else {
        None
    };

    if let Some(ct) = control_task {
        tokio::select! {
            _ = socks_task => {},
            _ = http_task => {},
            _ = ct => {},
        }
    } else {
        tokio::select! {
            _ = socks_task => {},
            _ = http_task => {},
        }
    }
    Ok(())
}
