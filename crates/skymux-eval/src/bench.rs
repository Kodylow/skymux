//! Pure-Rust GEO satellite benchmark suite (`skymux eval-geo`).
//! Measures no SkyMux vs Direct Mode vs E2E-TLS SOCKS5 vs 1-RTT Zstd Edge over a 600 ms GEO link
//! with carrier blackhole injection and writes JSON results to `generated-artifacts/geo_eval.json`.
//!
//! The simulated link ends every TCP connection locally, so it shows round trips saved but not
//! TCP slow start, windows or loss recovery. `skymux-bench satellite` covers those.

use crate::curl::curl_timed;
use crate::geo_sim::{GeoLinkSimulator, LinkProfile};
use crate::origin_fixtures::{generate_test_pki, OriginCluster};
use crate::{current_exe_path, free_port, wait_port, TempDir};
use anyhow::{ensure, Result};
use skymux_client::direct::DirectAccelerator;
use skymux_client::{ClientListenConfig, Engine};
use skymux_net::generate_mtls_pki;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;

fn percentile(vals: &[f64], p: f64) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    let mut sorted = vals.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

/// Outcome of a burst of concurrent requests.
struct Burst {
    ok: usize,
    /// Time each request took, including the ones that failed: a request that timed out must
    /// raise the percentiles, not vanish from them.
    ms: Vec<f64>,
}

impl Burst {
    async fn run(urls: Vec<String>, ca: Option<&str>, proxy: Option<&str>) -> Result<Self> {
        let tasks: Vec<_> = urls
            .into_iter()
            .map(|url| {
                tokio::spawn(curl_timed(
                    url,
                    ca.map(str::to_string),
                    proxy.map(str::to_string),
                ))
            })
            .collect();
        let mut burst = Self {
            ok: 0,
            ms: Vec::new(),
        };
        for t in tasks {
            let (ok, ms) = t.await?;
            burst.ok += usize::from(ok);
            burst.ms.push(ms);
        }
        Ok(burst)
    }

    fn report(&self) -> serde_json::Value {
        serde_json::json!({
            "ok": format!("{}/{}", self.ok, self.ms.len()),
            "p50_ms": (percentile(&self.ms, 0.50) * 10.0).round() / 10.0,
            "p95_ms": (percentile(&self.ms, 0.95) * 10.0).round() / 10.0,
        })
    }
}

pub async fn run_geo_eval(out_path: &Path) -> Result<()> {
    let exe = current_exe_path()?;
    let td = TempDir::new("skymux-eval-", None)?;
    let pki_dir = td.path().join("pki");
    let origin_dir = td.path().join("origin");
    let sans = vec!["127.0.0.1".to_string(), "localhost".to_string()];
    generate_mtls_pki(&pki_dir, &sans)?;
    let origin_pki = generate_test_pki(&origin_dir)?;

    let cluster = OriginCluster::start(&origin_pki.srv_crt, &origin_pki.srv_key, 4).await?;
    let origin_ports = cluster.ports().to_vec();

    let relay_port = free_port()?;
    let profile = LinkProfile {
        one_way_ms: 300.0,
        jitter_ms: 15.0,
        bandwidth_mbps: 2.5,
        ..LinkProfile::default()
    };
    let sim =
        GeoLinkSimulator::start("127.0.0.1", 0, "127.0.0.1", relay_port, profile.clone()).await?;
    let sim_port = sim.port();
    // The same link in front of an origin, for traffic that does not use the relay.
    let origin_sim =
        GeoLinkSimulator::start("127.0.0.1", 0, "127.0.0.1", origin_ports[0], profile).await?;
    let direct_url = format!("https://127.0.0.1:{}/api", origin_sim.port());
    let direct_socks_port = free_port()?;
    let direct_mode = Engine::start(
        // The simulated link listens on this machine, which Direct Mode refuses to dial by default.
        Arc::new(DirectAccelerator::new().allow_loopback()),
        ClientListenConfig {
            socks_listen: format!("127.0.0.1:{direct_socks_port}"),
            http_listen: "127.0.0.1:0".to_string(),
            accel_listen: None,
            control_listen: None,
            ..ClientListenConfig::default()
        },
    )
    .await?;
    let socks_port = free_port()?;
    let http_port = free_port()?;
    let accel_port = free_port()?;
    let ctrl_port = free_port()?;

    let mut relay = Command::new(&exe)
        .args([
            "relay",
            "--listen",
            &format!("127.0.0.1:{relay_port}"),
            "--ca-cert",
            &pki_dir.join("ca.crt").to_string_lossy(),
            "--cert",
            &pki_dir.join("relay.crt").to_string_lossy(),
            "--key",
            &pki_dir.join("relay.key").to_string_lossy(),
            "--allow-loopback",
            "--allow-edge-tls",
            "--edge-ca-cert",
            &origin_pki.ca_crt.to_string_lossy(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;

    let mut client = None;
    let res = async {
        ensure!(
            wait_port(relay_port, Duration::from_secs(10)).await,
            "relay failed to start"
        );
        let cli = Command::new(&exe)
            .args([
                "connect",
                "--relay",
                &format!("127.0.0.1:{sim_port}"),
                "--server-name",
                "localhost",
                "--ca-cert",
                &pki_dir.join("ca.crt").to_string_lossy(),
                "--cert",
                &pki_dir.join("client.crt").to_string_lossy(),
                "--key",
                &pki_dir.join("client.key").to_string_lossy(),
                "--carriers",
                "8",
                "--socks-listen",
                &format!("127.0.0.1:{socks_port}"),
                "--http-listen",
                &format!("127.0.0.1:{http_port}"),
                "--accel-listen",
                &format!("127.0.0.1:{accel_port}"),
                "--control-listen",
                &format!("127.0.0.1:{ctrl_port}"),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        client = Some(cli);
        ensure!(
            wait_port(ctrl_port, Duration::from_secs(15)).await,
            "client failed to start"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;

        let ca_str = origin_pki.ca_crt.to_string_lossy().to_string();
        let socks_proxy = format!("socks5h://127.0.0.1:{socks_port}");

        ensure!(
            wait_port(direct_socks_port, Duration::from_secs(5)).await,
            "Direct Mode failed to start"
        );
        let direct_proxy = format!("socks5h://127.0.0.1:{direct_socks_port}");
        let api_urls = || -> Vec<String> {
            (0..4)
                .map(|i| format!("https://127.0.0.1:{}/api", origin_ports[i]))
                .collect()
        };

        // 1. The same 4 KB HTTPS request without SkyMux, through Direct Mode and through the relay
        let without = Burst::run(vec![direct_url.clone(); 4], Some(&ca_str), None).await?;
        let direct = Burst::run(
            vec![direct_url.clone(); 4],
            Some(&ca_str),
            Some(&direct_proxy),
        )
        .await?;
        let e2e = Burst::run(api_urls(), Some(&ca_str), Some(&socks_proxy)).await?;

        // 2. 1-RTT Zstd Edge burst (a different, 96 KB compressible payload)
        let edge_urls = (0..4)
            .map(|i| {
                format!(
                    "http://127.0.0.1:{accel_port}/fetch?url=https://127.0.0.1:{}/repo",
                    origin_ports[i]
                )
            })
            .collect();
        let edge = Burst::run(edge_urls, None, None).await?;

        // 3. Double carrier blackhole recovery
        let _ = sim.blackhole_busiest(4).await;
        let _ = sim.blackhole_busiest(3).await;
        let blackhole = Burst::run(api_urls(), Some(&ca_str), Some(&socks_proxy)).await?;
        let mut blackhole_report = blackhole.report();
        blackhole_report["blackholed_carriers"] = sim.blackholed_count().into();

        let report = serde_json::json!({
            "profile": { "rtt_ms": 600, "jitter_ms": 15, "bandwidth_mbps": 2.5 },
            "without_skymux": without.report(),
            "direct_mode": direct.report(),
            "e2e_socks5": e2e.report(),
            "edge_1rtt_zstd": edge.report(),
            "double_blackhole_recovery": blackhole_report,
        });

        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(out_path, serde_json::to_string_pretty(&report)?)?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        println!("Saved {}", out_path.display());
        Ok(())
    }
    .await;

    if let Some(mut c) = client {
        let _ = c.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(3), c.wait()).await;
    }
    let _ = relay.start_kill();
    let _ = tokio::time::timeout(Duration::from_secs(3), relay.wait()).await;
    drop(direct_mode);
    sim.stop();
    origin_sim.stop();
    cluster.stop();
    res
}
