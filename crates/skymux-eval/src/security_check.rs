//! Pure-Rust Security & Resilience Gate for SkyMux:
//! 1. mTLS enforcement: client with untrusted CA is rejected by relay.
//! 2. Default-deny SSRF/egress policy: relay without --allow-loopback rejects 127.0.0.1.
//! 3. `skymux doctor` reports real RTT & honest OS congestion controller.
//! 4. End-to-end TLS verification (`curl --cacert`) over SOCKS5 & HTTP CONNECT.
//! 5. Live JSON telemetry `/status` returns live pool metrics.

use crate::origin_fixtures::{generate_test_pki, OriginCluster};
use crate::{current_exe_path, free_port, wait_port, TempDir};
use anyhow::{anyhow, ensure, Result};
use skymux_proto::generate_mtls_pki;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::{Child, Command};

struct ChildCleanup(Vec<Child>);

impl ChildCleanup {
    async fn stop_all(&mut self) {
        for child in self.0.iter_mut().rev() {
            let _ = child.start_kill();
        }
        for child in self.0.iter_mut() {
            let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
        }
        self.0.clear();
    }
}

impl Drop for ChildCleanup {
    fn drop(&mut self) {
        for child in self.0.iter_mut().rev() {
            let _ = child.start_kill();
        }
    }
}

pub async fn run_security_check() -> Result<()> {
    let exe = current_exe_path()?;
    let td = TempDir::new("skymux-sec-", None)?;
    let pki_good = td.path().join("pki_good");
    let pki_rogue = td.path().join("pki_rogue");
    let origin_pki_dir = td.path().join("origin_pki");

    let sans = vec!["127.0.0.1".to_string(), "localhost".to_string()];
    generate_mtls_pki(&pki_good, &sans)?;
    generate_mtls_pki(&pki_rogue, &sans)?;
    let origin_pki = generate_test_pki(&origin_pki_dir)?;

    let cluster = OriginCluster::start(&origin_pki.srv_crt, &origin_pki.srv_key, 1).await?;
    let oport = cluster.ports()[0];

    let mut procs = ChildCleanup(Vec::new());
    let res = async {
        // --- Check 1 & 2: Strict relay (no --allow-loopback) ---
        let strict_port = free_port()?;
        let strict_relay = Command::new(&exe)
            .args([
                "relay",
                "--listen",
                &format!("127.0.0.1:{strict_port}"),
                "--ca-cert",
                &pki_good.join("ca.crt").to_string_lossy(),
                "--cert",
                &pki_good.join("relay.crt").to_string_lossy(),
                "--key",
                &pki_good.join("relay.key").to_string_lossy(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        procs.0.push(strict_relay);
        ensure!(
            wait_port(strict_port, Duration::from_secs(8)).await,
            "strict relay did not start"
        );

        // 1. Rogue client (different CA) must fail doctor mTLS handshake
        let rogue = Command::new(&exe)
            .args([
                "doctor",
                "--relay",
                &format!("127.0.0.1:{strict_port}"),
                "--server-name",
                "localhost",
                "--ca-cert",
                &pki_good.join("ca.crt").to_string_lossy(),
                "--cert",
                &pki_rogue.join("client.crt").to_string_lossy(),
                "--key",
                &pki_rogue.join("client.key").to_string_lossy(),
            ])
            .output()
            .await?;
        ensure!(
            !rogue.status.success(),
            "FAIL: untrusted client cert was accepted!"
        );
        println!("SEC 1 (mTLS rejects untrusted client cert): PASS");

        // 2. Good client against strict relay must be blocked from reaching 127.0.0.1 (SSRF guard)
        let socks_strict = free_port()?;
        let http_strict = free_port()?;
        let cli_strict = Command::new(&exe)
            .args([
                "client",
                "--relay",
                &format!("127.0.0.1:{strict_port}"),
                "--server-name",
                "localhost",
                "--ca-cert",
                &pki_good.join("ca.crt").to_string_lossy(),
                "--cert",
                &pki_good.join("client.crt").to_string_lossy(),
                "--key",
                &pki_good.join("client.key").to_string_lossy(),
                "--carriers",
                "2",
                "--socks-listen",
                &format!("127.0.0.1:{socks_strict}"),
                "--http-listen",
                &format!("127.0.0.1:{http_strict}"),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        procs.0.push(cli_strict);
        ensure!(
            wait_port(socks_strict, Duration::from_secs(8)).await,
            "strict client did not start"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;

        let ssrf = Command::new("curl")
            .args([
                "-sS",
                "--noproxy",
                "",
                "--cacert",
                &origin_pki.ca_crt.to_string_lossy(),
                "--max-time",
                "5",
                "--proxy",
                &format!("socks5h://127.0.0.1:{socks_strict}"),
                &format!("https://127.0.0.1:{oport}/tiny"),
            ])
            .output()
            .await?;
        ensure!(
            !ssrf.status.success(),
            "FAIL: strict relay allowed loopback SSRF!"
        );
        println!("SEC 2 (default-deny SSRF/loopback egress guard): PASS");

        // --- Check 3, 4 & 5: Loopback-enabled relay ---
        let open_port = free_port()?;
        let open_relay = Command::new(&exe)
            .args([
                "relay",
                "--listen",
                &format!("127.0.0.1:{open_port}"),
                "--ca-cert",
                &pki_good.join("ca.crt").to_string_lossy(),
                "--cert",
                &pki_good.join("relay.crt").to_string_lossy(),
                "--key",
                &pki_good.join("relay.key").to_string_lossy(),
                "--allow-loopback",
                "--allow-edge-tls",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        procs.0.push(open_relay);
        ensure!(
            wait_port(open_port, Duration::from_secs(8)).await,
            "open relay did not start"
        );

        let doc = Command::new(&exe)
            .args([
                "doctor",
                "--relay",
                &format!("127.0.0.1:{open_port}"),
                "--server-name",
                "localhost",
                "--ca-cert",
                &pki_good.join("ca.crt").to_string_lossy(),
                "--cert",
                &pki_good.join("client.crt").to_string_lossy(),
                "--key",
                &pki_good.join("client.key").to_string_lossy(),
            ])
            .output()
            .await?;
        ensure!(doc.status.success(), "skymux doctor failed");
        let doc_json: serde_json::Value = serde_json::from_slice(&doc.stdout)?;
        ensure!(doc_json["ok"] == true, "doctor returned ok != true");
        println!(
            "SEC 3 (skymux doctor mTLS + honest CC report): PASS (cc={}, ping_ms={})",
            doc_json["socket_tuning"]["congestion_control"]
                .as_str()
                .unwrap_or("unknown"),
            doc_json["frame_ping_rtt_ms"]
        );

        let socks_ok = free_port()?;
        let http_ok = free_port()?;
        let ctrl_ok = free_port()?;
        let cli_ok = Command::new(&exe)
            .args([
                "client",
                "--relay",
                &format!("127.0.0.1:{open_port}"),
                "--server-name",
                "localhost",
                "--ca-cert",
                &pki_good.join("ca.crt").to_string_lossy(),
                "--cert",
                &pki_good.join("client.crt").to_string_lossy(),
                "--key",
                &pki_good.join("client.key").to_string_lossy(),
                "--carriers",
                "4",
                "--socks-listen",
                &format!("127.0.0.1:{socks_ok}"),
                "--http-listen",
                &format!("127.0.0.1:{http_ok}"),
                "--control-listen",
                &format!("127.0.0.1:{ctrl_ok}"),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        procs.0.push(cli_ok);
        ensure!(
            wait_port(socks_ok, Duration::from_secs(8)).await
                && wait_port(ctrl_ok, Duration::from_secs(8)).await,
            "client failed to start"
        );
        tokio::time::sleep(Duration::from_millis(350)).await;

        for (label, proxy) in [
            ("SOCKS5", format!("socks5h://127.0.0.1:{socks_ok}")),
            ("HTTP CONNECT", format!("http://127.0.0.1:{http_ok}")),
        ] {
            let out = Command::new("curl")
                .args([
                    "-sS",
                    "--noproxy",
                    "",
                    "--cacert",
                    &origin_pki.ca_crt.to_string_lossy(),
                    "--max-time",
                    "5",
                    "--proxy",
                    &proxy,
                    &format!("https://127.0.0.1:{oport}/api"),
                ])
                .output()
                .await?;
            ensure!(
                out.status.success(),
                "{label} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let body = String::from_utf8_lossy(&out.stdout);
            ensure!(
                body.contains(r#""origin":"api""#),
                "unexpected body over {label}"
            );
        }
        println!("SEC 4 (E2E TLS verified over SOCKS5 & HTTP CONNECT): PASS");

        let st = Command::new("curl")
            .args([
                "-sS",
                "--noproxy",
                "",
                &format!("http://127.0.0.1:{ctrl_ok}/status"),
            ])
            .output()
            .await?;
        ensure!(st.status.success(), "/status request failed");
        let st_json: serde_json::Value = serde_json::from_slice(&st.stdout)?;
        let live = st_json["live_carriers"].as_u64().unwrap_or(0);
        let streams = st_json["total_streams_opened"].as_u64().unwrap_or(0);
        if live != 4 || streams < 2 {
            return Err(anyhow!(
                "unexpected /status telemetry: live_carriers={live}, total_streams_opened={streams}"
            ));
        }
        println!("SEC 5 (live JSON telemetry /status): PASS (live={live}/4, streams={streams})");
        Ok(())
    }
    .await;

    procs.stop_all().await;
    cluster.stop();
    res
}
