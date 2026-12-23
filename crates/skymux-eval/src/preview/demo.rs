//! Local loopback demo and 600 ms GEO satellite simulator demo runners.

use super::gateway::run_preview_gateway;
use super::policy::PreviewExposure;
use super::supervisor::{shutdown_signal, ChildGuard};
use crate::curl::curl_bg;
use crate::geo_sim::{GeoLinkSimulator, LinkProfile};
use crate::origin_fixtures::{generate_test_pki, OriginCluster};
use crate::{free_port, wait_port, TempDir};
use anyhow::{anyhow, Context, Result};
use skymux_proto::generate_mtls_pki;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;
use tokio::sync::watch;

pub(crate) async fn run_local_demo(
    exe: &Path,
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
            "connect",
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
        .context("failed to spawn skymux connect")?;
    children.push(client);
    if !wait_port(control_port, Duration::from_secs(20)).await {
        children.terminate_all().await;
        return Err(anyhow!("skymux connect did not open port {control_port}"));
    }

    let (tx, rx) = watch::channel(false);
    let listen_addr = format!("0.0.0.0:{port}");
    let gw_task = tokio::spawn(run_preview_gateway(
        listen_addr,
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

pub(crate) async fn run_geo_demo(
    exe: &Path,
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
            "connect",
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
        .context("failed to spawn skymux connect")?;
    children.push(client);
    if !wait_port(control_port, Duration::from_secs(20)).await {
        children.terminate_all().await;
        return Err(anyhow!("skymux connect did not open port {control_port}"));
    }

    let (tx, rx) = watch::channel(false);
    let listen_addr = format!("0.0.0.0:{port}");
    let gw_task = tokio::spawn(run_preview_gateway(
        listen_addr,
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
            let edge_path = if step.is_multiple_of(3) {
                "/repo"
            } else {
                "/html"
            };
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

            if step.is_multiple_of(6) {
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
