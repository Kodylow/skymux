//! Pure-Rust Replit runner and allowlisted Flight Deck Preview gateway.
//!
//! Modes (selected via `SKYMUX_MODE`):
//! - `geo-demo` (default): 600 ms GEO satellite simulator with 8 mTLS carriers,
//!   live E2E-TLS + 1-RTT Zstd Edge traffic, and periodic carrier blackholes so
//!   Flight Deck shows live satellite RTT, race wins, and automatic recovery.
//! - `demo`: fast local mTLS 1.3 relay + client (4 carriers, loopback-only proxy
//!   ports, Edge mode disabled).
//! - `relay-ws`: production WebSocket relay (`skymux relay-ws`) on `0.0.0.0:$PORT`
//!   using `SKYMUX_AUTH_TOKEN` (auto-selected when `REPLIT_DEPLOYMENT=1` and
//!   `SKYMUX_AUTH_TOKEN` is set).

use crate::geo_sim::{GeoLinkSimulator, LinkProfile};
use crate::origin_fixtures::{generate_test_pki, OriginCluster};
use crate::{current_exe_path, free_port, wait_port, TempDir};
use anyhow::{anyhow, Context, Result};
use skymux_proto::generate_mtls_pki;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};
use tokio::sync::watch;

/// Non-sensitive landing and health paths safe to serve in any internet-reachable deployment.
const PUBLIC_READ_PATHS: &[&str] = &["/", "/index.html", "/health"];
/// Telemetry paths restricted to loopback peers or Bearer-authenticated callers in dev preview,
/// and completely disabled in internet-reachable deployments.
const RESTRICTED_DIAGNOSTIC_PATHS: &[&str] = &["/metrics", "/diagnostics/bundle"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewExposure {
    /// Internet-reachable deployment (`REPLIT_DEPLOYMENT=1`): only non-sensitive landing/health
    /// content is exposed.
    PublicDeployment,
    /// Local development preview behind Replit dev access controls.
    DevPreview,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunMode {
    GeoDemo,
    Demo,
    RelayWs,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteDecision {
    Favicon,
    Forward { method: &'static str, path: String },
    Unauthorized,
    Forbidden,
}

fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn extract_bearer_token(req: &str) -> Option<&str> {
    let header_block = req.split("\r\n\r\n").next().unwrap_or(req);
    for line in header_block.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':') {
            let key = name.trim();
            if key.eq_ignore_ascii_case("authorization") {
                let val = value.trim();
                let mut parts = val.splitn(2, char::is_whitespace);
                let scheme = parts.next().unwrap_or("");
                let token = parts.next().unwrap_or("").trim();
                if scheme.eq_ignore_ascii_case("bearer") && !token.is_empty() {
                    return Some(token);
                }
            } else if key.eq_ignore_ascii_case("x-skymux-token") {
                let token = value.trim();
                if !token.is_empty() {
                    return Some(token);
                }
            }
        }
    }
    None
}

pub fn resolve_mode(
    mode_env: Option<&str>,
    is_deployment: bool,
    has_auth_token: bool,
) -> Result<RunMode> {
    if let Some(raw) = mode_env.map(str::trim).filter(|s| !s.is_empty()) {
        return match raw.to_ascii_lowercase().as_str() {
            "geo-demo" => Ok(RunMode::GeoDemo),
            "demo" => Ok(RunMode::Demo),
            "relay-ws" => Ok(RunMode::RelayWs),
            other => Err(anyhow!(
                "unknown SKYMUX_MODE={other:?}; expected 'geo-demo', 'demo', or 'relay-ws'"
            )),
        };
    }
    if is_deployment && has_auth_token {
        Ok(RunMode::RelayWs)
    } else {
        Ok(RunMode::GeoDemo)
    }
}

/// Safe-by-default preview route classification for internet-reachable deployments.
pub fn classify_preview_request(method: &str, raw_target: &str) -> RouteDecision {
    classify_preview_request_for(
        method,
        raw_target,
        PreviewExposure::PublicDeployment,
        IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
        None,
        None,
    )
}

pub fn classify_preview_request_for(
    method: &str,
    raw_target: &str,
    exposure: PreviewExposure,
    peer_ip: IpAddr,
    auth_token: Option<&str>,
    provided_bearer: Option<&str>,
) -> RouteDecision {
    // Reject absolute-form URLs or protocol-relative targets.
    if !raw_target.starts_with('/') || raw_target.starts_with("//") {
        return RouteDecision::Forbidden;
    }
    let (path, query) = match raw_target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (raw_target, None),
    };
    if method == "GET" && path == "/favicon.ico" && query.is_none() {
        return RouteDecision::Favicon;
    }
    if method == "GET" && query.is_none() && PUBLIC_READ_PATHS.contains(&path) {
        return RouteDecision::Forward {
            method: "GET",
            path: path.to_string(),
        };
    }

    // In internet-reachable deployments, never expose telemetry, metrics, or diagnostics.
    if exposure == PreviewExposure::PublicDeployment {
        return RouteDecision::Forbidden;
    }

    let token_configured = auth_token.filter(|t| !t.is_empty());
    let bearer_ok = token_configured.is_some_and(|expected| {
        provided_bearer.is_some_and(|p| constant_time_eq(p.as_bytes(), expected.as_bytes()))
    });

    if method == "POST"
        && path == "/diagnostics/probe"
        && matches!(query, None | Some("") | Some("rounds=3"))
    {
        if token_configured.is_some() && !bearer_ok {
            return RouteDecision::Unauthorized;
        }
        return RouteDecision::Forward {
            method: "POST",
            path: "/diagnostics/probe?rounds=3".to_string(),
        };
    }

    if method == "GET" && query.is_none() && path == "/status" {
        if token_configured.is_some() && !bearer_ok {
            return RouteDecision::Unauthorized;
        }
        return RouteDecision::Forward {
            method: "GET",
            path: path.to_string(),
        };
    }

    if method == "GET" && query.is_none() && RESTRICTED_DIAGNOSTIC_PATHS.contains(&path) {
        if token_configured.is_some() {
            return if bearer_ok {
                RouteDecision::Forward {
                    method: "GET",
                    path: path.to_string(),
                }
            } else {
                RouteDecision::Unauthorized
            };
        }
        if is_loopback_ip(peer_ip) {
            return RouteDecision::Forward {
                method: "GET",
                path: path.to_string(),
            };
        }
        return RouteDecision::Forbidden;
    }

    RouteDecision::Forbidden
}

pub async fn run_preview_gateway(
    listen_addr: &str,
    control_port: u16,
    exposure: PreviewExposure,
    control_auth_token: Option<String>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let listener = TcpListener::bind(listen_addr)
        .await
        .with_context(|| format!("failed to bind Preview gateway on {listen_addr}"))?;
    let auth_token = control_auth_token
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .map(Arc::new);
    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let (stream, peer_addr) = accepted?;
                let auth = auth_token.clone();
                tokio::spawn(async move {
                    let _ = handle_preview_conn(stream, peer_addr, control_port, exposure, auth).await;
                });
            }
        }
    }
    Ok(())
}

async fn handle_preview_conn(
    mut client: TcpStream,
    peer_addr: SocketAddr,
    control_port: u16,
    exposure: PreviewExposure,
    control_auth_token: Option<Arc<String>>,
) -> Result<()> {
    let mut buf = [0u8; 4096];
    let n = tokio::time::timeout(Duration::from_secs(5), client.read(&mut buf)).await??;
    if n == 0 {
        return Ok(());
    }
    let req_head = String::from_utf8_lossy(&buf[..n]);
    let mut parts = req_head.lines().next().unwrap_or("").split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_target = parts.next().unwrap_or("");
    let provided_bearer = extract_bearer_token(&req_head);

    match classify_preview_request_for(
        method,
        raw_target,
        exposure,
        peer_addr.ip(),
        control_auth_token.as_deref().map(String::as_str),
        provided_bearer,
    ) {
        RouteDecision::Favicon => {
            client
                .write_all(
                    b"HTTP/1.1 204 No Content\r\nCache-Control: public, max-age=86400\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await?;
        }
        RouteDecision::Unauthorized => {
            let body = "Authentication required for telemetry endpoints\n";
            let resp = format!(
                "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Bearer realm=\"skymux-preview\"\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            client.write_all(resp.as_bytes()).await?;
        }
        RouteDecision::Forbidden => {
            let body = "Only allowed dashboard endpoints are exposed in Preview\n";
            let resp = format!(
                "HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            client.write_all(resp.as_bytes()).await?;
        }
        RouteDecision::Forward { method, path } => {
            let upstream_token =
                provided_bearer.or_else(|| control_auth_token.as_deref().map(String::as_str));
            match forward_to_control(control_port, method, &path, upstream_token).await {
                Ok(raw_resp) => {
                    client.write_all(&raw_resp).await?;
                }
                Err(_) => {
                    let body = "SkyMux control service is unavailable\n";
                    let resp = format!(
                        "HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    client.write_all(resp.as_bytes()).await?;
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
) -> Result<Vec<u8>> {
    let mut upstream = tokio::time::timeout(
        Duration::from_secs(5),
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
    upstream.write_all(req.as_bytes()).await?;
    let mut resp = Vec::new();
    tokio::time::timeout(Duration::from_secs(60), upstream.read_to_end(&mut resp)).await??;
    if resp.is_empty() {
        return Err(anyhow!("empty upstream response"));
    }
    Ok(resp)
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

struct ChildGuard(Vec<Child>);

impl ChildGuard {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn push(&mut self, child: Child) {
        self.0.push(child);
    }

    fn any_exited(&mut self) -> bool {
        self.0
            .iter_mut()
            .any(|c| matches!(c.try_wait(), Ok(Some(_))))
    }

    async fn terminate_all(&mut self) {
        for child in self.0.iter_mut().rev() {
            let _ = child.start_kill();
        }
        for child in self.0.iter_mut() {
            let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
        }
        self.0.clear();
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        for child in self.0.iter_mut().rev() {
            let _ = child.start_kill();
        }
    }
}

fn build_relay_ws_args(port: u16, token: &str, allow_edge_tls: bool) -> Vec<String> {
    let mut args = vec![
        "relay-ws".to_string(),
        "--listen".to_string(),
        format!("0.0.0.0:{port}"),
        "--auth-token".to_string(),
        token.to_string(),
    ];
    if allow_edge_tls {
        args.push("--allow-edge-tls".to_string());
    } else {
        args.push("--zero-knowledge".to_string());
    }
    args
}

pub async fn run_replit_supervisor(port: u16, mode_override: Option<String>) -> Result<()> {
    let mode_env = mode_override.or_else(|| std::env::var("SKYMUX_MODE").ok());
    let is_deployment = std::env::var("REPLIT_DEPLOYMENT")
        .map(|v| v == "1")
        .unwrap_or(false);
    let auth_token = std::env::var("SKYMUX_AUTH_TOKEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let control_auth_token = std::env::var("SKYMUX_CONTROL_TOKEN")
        .ok()
        .or_else(|| std::env::var("SKYMUX_CONTROL_AUTH_TOKEN").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let exposure = if is_deployment {
        PreviewExposure::PublicDeployment
    } else {
        PreviewExposure::DevPreview
    };

    let mode = resolve_mode(mode_env.as_deref(), is_deployment, auth_token.is_some())?;
    let exe = current_exe_path()?;

    match mode {
        RunMode::RelayWs => {
            let token = auth_token.ok_or_else(|| {
                anyhow!("SKYMUX_MODE=relay-ws requires SKYMUX_AUTH_TOKEN in Replit Secrets")
            })?;
            skymux_relay::validate_auth_token(&token)?;
            let allow_edge_tls = std::env::var("SKYMUX_ALLOW_EDGE_TLS")
                .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
                .unwrap_or(false);
            let args = build_relay_ws_args(port, &token, allow_edge_tls);
            if allow_edge_tls {
                println!(
                    "SkyMux WebSocket relay listening on 0.0.0.0:{port} (Edge TLS opt-in enabled)"
                );
            } else {
                println!(
                    "SkyMux WebSocket relay listening on 0.0.0.0:{port} (zero-knowledge mode)"
                );
            }
            let status = Command::new(&exe).args(&args).status().await?;
            if !status.success() {
                return Err(anyhow!("skymux relay-ws exited with {status}"));
            }
            Ok(())
        }
        RunMode::Demo => run_local_demo(&exe, port, exposure, control_auth_token).await,
        RunMode::GeoDemo => run_geo_demo(&exe, port, exposure, control_auth_token).await,
    }
}

async fn run_local_demo(
    exe: &PathBuf,
    port: u16,
    exposure: PreviewExposure,
    control_auth_token: Option<String>,
) -> Result<()> {
    let cache_dir = PathBuf::from(".cache");
    let pki_dir = TempDir::new("skymux-pki-", Some(&cache_dir))?;
    let sans = vec!["localhost".to_string(), "127.0.0.1".to_string()];
    generate_mtls_pki(pki_dir.path(), &sans)?;

    let ca = pki_dir.path().join("ca.crt");
    let r_crt = pki_dir.path().join("relay.crt");
    let r_key = pki_dir.path().join("relay.key");
    let c_crt = pki_dir.path().join("client.crt");
    let c_key = pki_dir.path().join("client.key");

    let mut children = ChildGuard::new();
    let relay = Command::new(exe)
        .args([
            "relay",
            "--listen",
            "127.0.0.1:8444",
            "--ca-cert",
            &ca.to_string_lossy(),
            "--cert",
            &r_crt.to_string_lossy(),
            "--key",
            &r_key.to_string_lossy(),
        ])
        .spawn()
        .context("failed to spawn skymux relay")?;
    children.push(relay);
    if !wait_port(8444, Duration::from_secs(20)).await {
        children.terminate_all().await;
        return Err(anyhow!("skymux relay did not open port 8444"));
    }

    let control_port = 19840;
    let client = Command::new(exe)
        .args([
            "client",
            "--relay",
            "127.0.0.1:8444",
            "--server-name",
            "localhost",
            "--ca-cert",
            &ca.to_string_lossy(),
            "--cert",
            &c_crt.to_string_lossy(),
            "--key",
            &c_key.to_string_lossy(),
            "--carriers",
            "4",
            "--socks-listen",
            "127.0.0.1:1080",
            "--http-listen",
            "127.0.0.1:8080",
            "--control-listen",
            &format!("127.0.0.1:{control_port}"),
        ])
        .spawn()
        .context("failed to spawn skymux client")?;
    children.push(client);
    if !wait_port(control_port, Duration::from_secs(20)).await {
        children.terminate_all().await;
        return Err(anyhow!("skymux client did not open port {control_port}"));
    }

    let (tx, rx) = watch::channel(false);
    let listen_addr = format!("0.0.0.0:{port}");
    let gw_task = tokio::spawn(run_preview_gateway(
        Box::leak(listen_addr.into_boxed_str()),
        control_port,
        exposure,
        control_auth_token,
        rx,
    ));

    println!(
        "SkyMux Preview :{port} — LOCAL demo (pure Rust). Proxy ports remain loopback-only; Edge mode is disabled."
    );

    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tokio::pin!(let sig = shutdown_signal(););
    let mut exit_err: Option<anyhow::Error> = None;
    loop {
        tokio::select! {
            _ = &mut sig => break,
            _ = tick.tick() => {
                if children.any_exited() || gw_task.is_finished() {
                    exit_err = Some(anyhow!("a SkyMux service stopped unexpectedly"));
                    break;
                }
            }
        }
    }

    let _ = tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(3), gw_task).await;
    children.terminate_all().await;
    if let Some(err) = exit_err {
        return Err(err);
    }
    Ok(())
}

async fn run_geo_demo(
    exe: &PathBuf,
    port: u16,
    exposure: PreviewExposure,
    control_auth_token: Option<String>,
) -> Result<()> {
    let cache_dir = PathBuf::from(".cache");
    let work_dir = TempDir::new("skymux-geo-", Some(&cache_dir))?;
    let pki_path = work_dir.path().join("pki");
    let origin_pki_path = work_dir.path().join("origin");
    let sans = vec!["localhost".to_string(), "127.0.0.1".to_string()];
    generate_mtls_pki(&pki_path, &sans)?;
    let origin_pki = generate_test_pki(&origin_pki_path)?;

    let cluster = OriginCluster::start(&origin_pki.srv_crt, &origin_pki.srv_key, 4).await?;
    let origin_ports: Arc<Vec<u16>> = Arc::new(cluster.ports().to_vec());

    let relay_port = free_port()?;
    let sim = Arc::new(
        GeoLinkSimulator::start(
            "127.0.0.1",
            0,
            "127.0.0.1",
            relay_port,
            LinkProfile {
                one_way_ms: 300.0,
                jitter_ms: 20.0,
                bandwidth_mbps: 3.0,
                ..LinkProfile::default()
            },
        )
        .await?,
    );
    let sim_port = sim.port();
    let socks_port = free_port()?;
    let http_port = free_port()?;
    let accel_port = free_port()?;
    let control_port = free_port()?;

    let ca = pki_path.join("ca.crt");
    let r_crt = pki_path.join("relay.crt");
    let r_key = pki_path.join("relay.key");
    let c_crt = pki_path.join("client.crt");
    let c_key = pki_path.join("client.key");

    let mut children = ChildGuard::new();
    let relay = Command::new(exe)
        .args([
            "relay",
            "--listen",
            &format!("127.0.0.1:{relay_port}"),
            "--ca-cert",
            &ca.to_string_lossy(),
            "--cert",
            &r_crt.to_string_lossy(),
            "--key",
            &r_key.to_string_lossy(),
            "--allow-loopback",
            "--allow-edge-tls",
            "--edge-ca-cert",
            &origin_pki.ca_crt.to_string_lossy(),
        ])
        .spawn()
        .context("failed to spawn skymux relay")?;
    children.push(relay);
    if !wait_port(relay_port, Duration::from_secs(20)).await {
        children.terminate_all().await;
        return Err(anyhow!("skymux relay did not open port {relay_port}"));
    }

    let client = Command::new(exe)
        .args([
            "client",
            "--relay",
            &format!("127.0.0.1:{sim_port}"),
            "--server-name",
            "localhost",
            "--ca-cert",
            &ca.to_string_lossy(),
            "--cert",
            &c_crt.to_string_lossy(),
            "--key",
            &c_key.to_string_lossy(),
            "--carriers",
            "8",
            "--socks-listen",
            &format!("127.0.0.1:{socks_port}"),
            "--http-listen",
            &format!("127.0.0.1:{http_port}"),
            "--accel-listen",
            &format!("127.0.0.1:{accel_port}"),
            "--control-listen",
            &format!("127.0.0.1:{control_port}"),
        ])
        .spawn()
        .context("failed to spawn skymux client")?;
    children.push(client);
    if !wait_port(control_port, Duration::from_secs(20)).await {
        children.terminate_all().await;
        return Err(anyhow!("skymux client did not open port {control_port}"));
    }

    let (tx, rx) = watch::channel(false);
    let listen_addr = format!("0.0.0.0:{port}");
    let gw_task = tokio::spawn(run_preview_gateway(
        Box::leak(listen_addr.into_boxed_str()),
        control_port,
        exposure,
        control_auth_token,
        rx.clone(),
    ));

    // Continuous simulated E2E-TLS + 1-RTT Zstd Edge traffic + periodic blackhole injection
    let traffic_sim = sim.clone();
    let traffic_ca = origin_pki.ca_crt.clone();
    let mut traffic_rx = rx.clone();
    let traffic_task = tokio::spawn(async move {
        tokio::select! {
            _ = traffic_rx.changed() => return,
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
        let mut step: usize = 0;
        while !*traffic_rx.borrow() {
            step += 1;
            let oport = origin_ports[step % origin_ports.len()];
            let url_e2e = format!("https://127.0.0.1:{oport}/api");
            let edge_path = if step % 3 == 0 { "/repo" } else { "/html" };
            let url_edge = format!(
                "http://127.0.0.1:{accel_port}/fetch?url=https://127.0.0.1:{oport}{edge_path}"
            );

            let f1 = curl_bg(
                url_e2e,
                Some(traffic_ca.clone()),
                Some(format!("socks5h://127.0.0.1:{socks_port}")),
            );
            let f2 = curl_bg(url_edge, None, None);
            tokio::select! {
                _ = traffic_rx.changed() => break,
                _ = async { tokio::join!(f1, f2) } => {}
            }

            if step % 6 == 0 {
                let _ = traffic_sim.blackhole_busiest(4).await;
            }
            tokio::select! {
                _ = traffic_rx.changed() => break,
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
        }
    });

    println!(
        "SkyMux Preview :{port} — 600 ms GEO satellite simulator demo (pure Rust, 8 carriers, live blackholes + race recovery)."
    );

    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tokio::pin!(let sig = shutdown_signal(););
    let mut exit_err: Option<anyhow::Error> = None;
    loop {
        tokio::select! {
            _ = &mut sig => break,
            _ = tick.tick() => {
                if children.any_exited() || gw_task.is_finished() {
                    exit_err = Some(anyhow!("a SkyMux service stopped unexpectedly"));
                    break;
                }
            }
        }
    }

    let _ = tx.send(true);
    traffic_task.abort();
    let _ = tokio::time::timeout(Duration::from_secs(3), traffic_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(3), gw_task).await;
    children.terminate_all().await;
    cluster.stop();
    if let Ok(sim_owned) = Arc::try_unwrap(sim) {
        sim_owned.stop();
    }
    if let Some(err) = exit_err {
        return Err(err);
    }
    Ok(())
}

async fn curl_bg(url: String, ca_crt: Option<PathBuf>, proxy: Option<String>) {
    let mut cmd = Command::new("curl");
    cmd.args(["-sS", "-o", "/dev/null", "--max-time", "8"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if let Some(ca) = ca_crt {
        cmd.arg("--cacert").arg(ca);
    }
    if let Some(p) = proxy {
        cmd.args(["--noproxy", "", "--proxy", &p]);
    }
    cmd.arg(url);
    if let Ok(mut child) = cmd.spawn() {
        let _ = child.wait().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_allowlist_and_favicon_rules() {
        let lan = IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 20));
        let loopback = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

        // PublicDeployment exposes only landing and health endpoints.
        assert_eq!(
            classify_preview_request("GET", "/"),
            RouteDecision::Forward {
                method: "GET",
                path: "/".to_string()
            }
        );
        assert_eq!(
            classify_preview_request("GET", "/health"),
            RouteDecision::Forward {
                method: "GET",
                path: "/health".to_string()
            }
        );
        assert_eq!(
            classify_preview_request("GET", "/favicon.ico"),
            RouteDecision::Favicon
        );
        for blocked in ["/status", "/metrics", "/diagnostics/bundle", "/proxy.pac"] {
            assert_eq!(
                classify_preview_request("GET", blocked),
                RouteDecision::Forbidden,
                "PublicDeployment must block {blocked}"
            );
        }
        assert_eq!(
            classify_preview_request("POST", "/diagnostics/probe?rounds=3"),
            RouteDecision::Forbidden
        );
        assert_eq!(
            classify_preview_request("GET", "http://example.com/"),
            RouteDecision::Forbidden
        );

        // DevPreview allows /status and fixed-target probe, but restricts /metrics and
        // /diagnostics/bundle to loopback or Bearer-authenticated callers.
        assert_eq!(
            classify_preview_request_for(
                "GET",
                "/status",
                PreviewExposure::DevPreview,
                lan,
                None,
                None
            ),
            RouteDecision::Forward {
                method: "GET",
                path: "/status".to_string()
            }
        );
        assert_eq!(
            classify_preview_request_for(
                "POST",
                "/diagnostics/probe?rounds=3",
                PreviewExposure::DevPreview,
                lan,
                None,
                None
            ),
            RouteDecision::Forward {
                method: "POST",
                path: "/diagnostics/probe?rounds=3".to_string()
            }
        );
        assert_eq!(
            classify_preview_request_for(
                "POST",
                "/diagnostics/probe?url=http://127.0.0.1",
                PreviewExposure::DevPreview,
                lan,
                None,
                None
            ),
            RouteDecision::Forbidden
        );
        assert_eq!(
            classify_preview_request_for(
                "GET",
                "/diagnostics/bundle",
                PreviewExposure::DevPreview,
                lan,
                None,
                None
            ),
            RouteDecision::Forbidden
        );
        assert_eq!(
            classify_preview_request_for(
                "GET",
                "/metrics",
                PreviewExposure::DevPreview,
                lan,
                None,
                None
            ),
            RouteDecision::Forbidden
        );
        assert_eq!(
            classify_preview_request_for(
                "GET",
                "/diagnostics/bundle",
                PreviewExposure::DevPreview,
                loopback,
                None,
                None
            ),
            RouteDecision::Forward {
                method: "GET",
                path: "/diagnostics/bundle".to_string()
            }
        );
        assert_eq!(
            classify_preview_request_for(
                "GET",
                "/diagnostics/bundle",
                PreviewExposure::DevPreview,
                lan,
                Some("preview-secret"),
                None
            ),
            RouteDecision::Unauthorized
        );
        assert_eq!(
            classify_preview_request_for(
                "GET",
                "/diagnostics/bundle",
                PreviewExposure::DevPreview,
                lan,
                Some("preview-secret"),
                Some("preview-secret")
            ),
            RouteDecision::Forward {
                method: "GET",
                path: "/diagnostics/bundle".to_string()
            }
        );
    }

    #[test]
    fn mode_resolution_defaults_and_overrides() {
        assert_eq!(resolve_mode(None, false, false).unwrap(), RunMode::GeoDemo);
        assert_eq!(
            resolve_mode(Some("demo"), false, false).unwrap(),
            RunMode::Demo
        );
        assert_eq!(resolve_mode(None, true, true).unwrap(), RunMode::RelayWs);
        assert!(resolve_mode(Some("invalid"), false, false).is_err());
    }

    #[test]
    fn relay_ws_args_default_to_zero_knowledge_and_require_opt_in_for_edge() {
        let tok = "9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e";
        let default_args = build_relay_ws_args(8080, tok, false);
        assert!(default_args.contains(&"--zero-knowledge".to_string()));
        assert!(!default_args.contains(&"--allow-edge-tls".to_string()));

        let opt_in_args = build_relay_ws_args(8080, tok, true);
        assert!(opt_in_args.contains(&"--allow-edge-tls".to_string()));
        assert!(!opt_in_args.contains(&"--zero-knowledge".to_string()));
    }

    #[tokio::test]
    async fn preview_gateway_enforces_routes_and_shuts_down_cleanly() {
        let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_port = up_listener.local_addr().unwrap().port();
        let up_task = tokio::spawn(async move {
            while let Ok((mut s, _)) = up_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = s.read(&mut buf).await;
                    let _ = s
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}")
                        .await;
                });
            }
        });

        let gw_port = free_port().unwrap();
        let (tx, rx) = watch::channel(false);
        let addr = format!("127.0.0.1:{gw_port}");
        let gw_task = tokio::spawn(async move {
            run_preview_gateway(&addr, up_port, PreviewExposure::PublicDeployment, None, rx).await
        });
        assert!(wait_port(gw_port, Duration::from_secs(5)).await);

        async fn send_req(port: u16, req: &str) -> String {
            let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            s.write_all(req.as_bytes()).await.unwrap();
            let mut out = String::new();
            s.read_to_string(&mut out).await.unwrap();
            out
        }

        let r_health = send_req(gw_port, "GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert!(r_health.starts_with("HTTP/1.1 200 OK"));

        let r_fav = send_req(
            gw_port,
            "GET /favicon.ico HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert!(r_fav.starts_with("HTTP/1.1 204 No Content"));

        let r_status = send_req(gw_port, "GET /status HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert!(r_status.starts_with("HTTP/1.1 403 Forbidden"));

        let r_bundle = send_req(
            gw_port,
            "GET /diagnostics/bundle HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert!(r_bundle.starts_with("HTTP/1.1 403 Forbidden"));

        let r_pac = send_req(
            gw_port,
            "GET /proxy.pac HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert!(r_pac.starts_with("HTTP/1.1 403 Forbidden"));

        let r_custom = send_req(
            gw_port,
            "POST /diagnostics/probe?url=http://127.0.0.1 HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert!(r_custom.starts_with("HTTP/1.1 403 Forbidden"));

        let _ = tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(3), gw_task)
            .await
            .unwrap();
        up_task.abort();
    }

    #[tokio::test]
    async fn preview_gateway_enforces_and_forwards_control_token_auth() {
        let expected_token = "supervised-secret-token";
        let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_port = up_listener.local_addr().unwrap().port();
        let up_task = tokio::spawn(async move {
            while let Ok((mut s, _)) = up_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let has_auth = req.lines().any(|l| {
                        l.eq_ignore_ascii_case(&format!("authorization: bearer {expected_token}"))
                    });
                    let resp = if has_auth || req.starts_with("GET /health ") {
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}"
                    } else {
                        "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: 25\r\nConnection: close\r\n\r\n{\"error\":\"unauthorized\"}\n"
                    };
                    let _ = s.write_all(resp.as_bytes()).await;
                });
            }
        });

        let gw_port = free_port().unwrap();
        let (tx, rx) = watch::channel(false);
        let addr = format!("127.0.0.1:{gw_port}");
        let gw_task = tokio::spawn(async move {
            run_preview_gateway(
                &addr,
                up_port,
                PreviewExposure::DevPreview,
                Some(expected_token.to_string()),
                rx,
            )
            .await
        });
        assert!(wait_port(gw_port, Duration::from_secs(5)).await);

        async fn send_req(port: u16, req: &str) -> String {
            let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            s.write_all(req.as_bytes()).await.unwrap();
            let mut out = String::new();
            s.read_to_string(&mut out).await.unwrap();
            out
        }

        let r_health = send_req(gw_port, "GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert!(r_health.starts_with("HTTP/1.1 200 OK"));

        for path in ["/status", "/metrics", "/diagnostics/bundle"] {
            let unauth = send_req(
                gw_port,
                &format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n"),
            )
            .await;
            assert!(
                unauth.starts_with("HTTP/1.1 401 Unauthorized"),
                "{path} without token must return 401, got: {unauth}"
            );

            let wrong = send_req(
                gw_port,
                &format!(
                    "GET {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer wrong\r\n\r\n"
                ),
            )
            .await;
            assert!(
                wrong.starts_with("HTTP/1.1 401 Unauthorized"),
                "{path} with wrong token must return 401, got: {wrong}"
            );

            let authed = send_req(
                gw_port,
                &format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {expected_token}\r\n\r\n"),
            )
            .await;
            assert!(
                authed.starts_with("HTTP/1.1 200 OK"),
                "{path} with valid token must forward and return 200, got: {authed}"
            );
        }

        let _ = tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(3), gw_task)
            .await
            .unwrap();
        up_task.abort();
    }
}
