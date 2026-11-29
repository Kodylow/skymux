//! Pure-Rust GEO satellite benchmark suite (`skymux eval-geo`).
//! Measures E2E-TLS SOCKS5 vs 1-RTT Zstd Edge over a 600 ms GEO link with
//! carrier blackhole injection and writes JSON results to `generated-artifacts/geo_eval.json`.

use crate::geo_sim::{GeoLinkSimulator, LinkProfile};
use crate::origin_fixtures::{generate_test_pki, OriginCluster};
use crate::{current_exe_path, free_port, wait_port, TempDir};
use anyhow::{ensure, Result};
use skymux_proto::generate_mtls_pki;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::process::Command;

async fn curl_timed(url: String, ca_crt: Option<String>, proxy: Option<String>) -> (bool, f64) {
    let t0 = Instant::now();
    let mut cmd = Command::new("curl");
    cmd.args([
        "-sS",
        "-o",
        "/dev/null",
        "-w",
        "%{http_code}",
        "--max-time",
        "12",
    ]);
    if let Some(ca) = ca_crt {
        cmd.args(["--cacert", &ca]);
    }
    if let Some(p) = proxy {
        cmd.args(["--noproxy", "", "--proxy", &p]);
    }
    cmd.arg(url);
    let out = cmd.output().await;
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    match out {
        Ok(o) if o.status.success() => {
            let code = String::from_utf8_lossy(&o.stdout);
            (code.trim() == "200", ms)
        }
        _ => (false, ms),
    }
}

fn percentile(vals: &[f64], p: f64) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    let mut sorted = vals.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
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
    let sim = GeoLinkSimulator::start(
        "127.0.0.1",
        0,
        "127.0.0.1",
        relay_port,
        LinkProfile {
            one_way_ms: 300.0,
            jitter_ms: 15.0,
            bandwidth_mbps: 2.5,
            ..LinkProfile::default()
        },
    )
    .await?;
    let sim_port = sim.port();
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
                "client",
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

        // 1. Cold parallel burst (E2E-TLS SOCKS5)
        let mut e2e_tasks = Vec::new();
        for i in 0..4 {
            let url = format!(
                "https://127.0.0.1:{}/api",
                origin_ports[i % origin_ports.len()]
            );
            e2e_tasks.push(tokio::spawn(curl_timed(
                url,
                Some(ca_str.clone()),
                Some(socks_proxy.clone()),
            )));
        }
        let mut e2e_ms = Vec::new();
        let mut e2e_ok = 0usize;
        for t in e2e_tasks {
            let (ok, ms) = t.await?;
            if ok {
                e2e_ok += 1;
                e2e_ms.push(ms);
            }
        }

        // 2. 1-RTT Zstd Edge burst
        let mut edge_tasks = Vec::new();
        for i in 0..4 {
            let url = format!(
                "http://127.0.0.1:{accel_port}/fetch?url=https://127.0.0.1:{}/repo",
                origin_ports[i % origin_ports.len()]
            );
            edge_tasks.push(tokio::spawn(curl_timed(url, None, None)));
        }
        let mut edge_ms = Vec::new();
        let mut edge_ok = 0usize;
        for t in edge_tasks {
            let (ok, ms) = t.await?;
            if ok {
                edge_ok += 1;
                edge_ms.push(ms);
            }
        }

        // 3. Double carrier blackhole recovery
        let _ = sim.blackhole_busiest(4).await;
        let _ = sim.blackhole_busiest(3).await;
        let mut bh_tasks = Vec::new();
        for i in 0..4 {
            let url = format!(
                "https://127.0.0.1:{}/api",
                origin_ports[i % origin_ports.len()]
            );
            bh_tasks.push(tokio::spawn(curl_timed(
                url,
                Some(ca_str.clone()),
                Some(socks_proxy.clone()),
            )));
        }
        let mut bh_ms = Vec::new();
        let mut bh_ok = 0usize;
        for t in bh_tasks {
            let (ok, ms) = t.await?;
            if ok {
                bh_ok += 1;
                bh_ms.push(ms);
            }
        }

        let report = serde_json::json!({
            "profile": { "rtt_ms": 600, "jitter_ms": 15, "bandwidth_mbps": 2.5 },
            "e2e_socks5": {
                "ok": format!("{e2e_ok}/4"),
                "p50_ms": (percentile(&e2e_ms, 0.50) * 10.0).round() / 10.0,
                "p95_ms": (percentile(&e2e_ms, 0.95) * 10.0).round() / 10.0,
            },
            "edge_1rtt_zstd": {
                "ok": format!("{edge_ok}/4"),
                "p50_ms": (percentile(&edge_ms, 0.50) * 10.0).round() / 10.0,
                "p95_ms": (percentile(&edge_ms, 0.95) * 10.0).round() / 10.0,
            },
            "double_blackhole_recovery": {
                "ok": format!("{bh_ok}/4"),
                "p50_ms": (percentile(&bh_ms, 0.50) * 10.0).round() / 10.0,
                "p95_ms": (percentile(&bh_ms, 0.95) * 10.0).round() / 10.0,
                "blackholed_carriers": sim.blackholed_count(),
            }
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
    sim.stop();
    cluster.stop();
    res
}
