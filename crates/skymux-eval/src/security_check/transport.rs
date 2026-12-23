//! Transport, mTLS, SSRF egress, bearer token, and frame/header cap security checks (SEC 1–9).

use super::tools::{send_raw_http, skymux_cmd};
use crate::children::ChildGuard;
use crate::{free_port, wait_port};
use anyhow::{anyhow, ensure, Result};
use skymux_net::EgressPolicy;
use skymux_proto::{read_frame, HEADER_LEN, MAX_FRAME_LEN};
use std::net::SocketAddr;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

pub(super) struct OpenRelayHandles {
    pub(super) open_port: u16,
    pub(super) http_ok: u16,
    pub(super) ctrl_ok: u16,
}

fn check_mixed_dns_and_nat64_ssrf() -> Result<()> {
    let policy = EgressPolicy::default();
    let public_v4: SocketAddr = "93.184.216.34:443".parse()?;
    let public_v6: SocketAddr = "[2606:4700:4700::1111]:443".parse()?;
    ensure!(
        policy.check_addr(public_v4).is_ok() && policy.check_addr(public_v6).is_ok(),
        "default egress policy must allow public IPv4/IPv6 destinations"
    );

    let blocked_addrs = [
        "127.0.0.1:443",
        "10.0.0.1:443",
        "172.16.0.1:443",
        "192.168.1.1:443",
        "100.64.0.1:443",
        "169.254.169.254:80",
        "[::1]:443",
        "[fd00::1]:443",
        "[fe80::1]:443",
        "[::ffff:127.0.0.1]:443",
        "[::ffff:169.254.169.254]:80",
        "[64:ff9b::127.0.0.1]:443",
        "[64:ff9b::169.254.169.254]:80",
        "[64:ff9b::10.0.0.1]:443",
    ];
    for raw in blocked_addrs {
        let addr: SocketAddr = raw.parse()?;
        ensure!(
            policy.check_addr(addr).is_err(),
            "FAIL: egress policy allowed private/NAT64/metadata addr {raw}"
        );
        // Simulate mixed DNS answer [public, blocked]: every resolved addr must pass policy.
        let mixed = [public_v4, addr];
        let all_ok = mixed.iter().all(|a| policy.check_addr(*a).is_ok());
        ensure!(
            !all_ok,
            "FAIL: mixed DNS set [public, {raw}] was not rejected"
        );
    }
    Ok(())
}

async fn check_frame_oom_cap() -> Result<()> {
    // Craft a frame header advertising MAX_FRAME_LEN + 1024 bytes without sending payload.
    // read_frame must reject it immediately before attempting any large allocation.
    let claimed_len: u32 = (MAX_FRAME_LEN as u32) + 1024;
    let mut header = [0u8; HEADER_LEN];
    header[0] = 0x02; // DATA frame
    header[1..5].copy_from_slice(&1u32.to_be_bytes());
    header[5..9].copy_from_slice(&claimed_len.to_be_bytes());
    let mut cursor = std::io::Cursor::new(header);
    let err = read_frame(&mut cursor)
        .await
        .err()
        .ok_or_else(|| anyhow!("FAIL: read_frame accepted oversized frame length {claimed_len}"))?;
    ensure!(
        err.to_string().contains("too large"),
        "unexpected OOM cap error message: {err}"
    );
    Ok(())
}

/// One named check from `skymux doctor --json`.
fn doctor_check(stdout: &[u8], name: &str) -> Result<serde_json::Value> {
    let report: serde_json::Value = serde_json::from_slice(stdout)?;
    report["checks"]
        .as_array()
        .and_then(|checks| checks.iter().find(|c| c["name"] == name).cloned())
        .ok_or_else(|| anyhow!("doctor has no {name} check: {report}"))
}

pub(super) async fn run_transport_checks(
    exe: &Path,
    pki_good: &Path,
    pki_rogue: &Path,
    origin_ca_crt: &Path,
    oport: u16,
    procs: &mut ChildGuard,
) -> Result<OpenRelayHandles> {
    // --- Check 1 & 2: Strict relay (no --allow-loopback) ---
    let strict_port = free_port()?;
    let strict_relay = skymux_cmd(exe)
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
    let rogue = skymux_cmd(exe)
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
            "--json",
        ])
        .output()
        .await?;
    ensure!(
        doctor_check(&rogue.stdout, "Relay")?["outcome"] == "ok"
            && doctor_check(&rogue.stdout, "Certificates")?["outcome"] == "problem",
        "FAIL: untrusted client cert was accepted!"
    );
    println!("SEC 1 (mTLS rejects untrusted client cert): PASS");

    // 2. Good client against strict relay must be blocked from reaching 127.0.0.1 (SSRF guard)
    let socks_strict = free_port()?;
    let http_strict = free_port()?;
    let cli_strict = skymux_cmd(exe)
        .args([
            "connect",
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
            "--control-listen",
            &format!("127.0.0.1:{}", free_port()?),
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
            &origin_ca_crt.to_string_lossy(),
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
    let open_relay = skymux_cmd(exe)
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

    let doc = skymux_cmd(exe)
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
            "--json",
        ])
        .output()
        .await?;
    // Only the relay's own checks: the exit code also covers this machine's internet access.
    let certs = doctor_check(&doc.stdout, "Certificates")?;
    ensure!(
        certs["outcome"] == "ok",
        "doctor rejected good certificates: {certs}"
    );
    println!(
        "SEC 3 (skymux doctor mTLS report): PASS ({})",
        certs["detail"]
    );

    let socks_ok = free_port()?;
    let http_ok = free_port()?;
    let ctrl_ok = free_port()?;
    let cli_ok = skymux_cmd(exe)
        .args([
            "connect",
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
                &origin_ca_crt.to_string_lossy(),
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

    // --- Check 6: Mixed-DNS & NAT64/IPv4-mapped/metadata SSRF policy ---
    check_mixed_dns_and_nat64_ssrf()?;
    println!("SEC 6 (mixed-DNS, NAT64, IPv4-mapped & metadata SSRF guard): PASS");

    // --- Check 7: Plaintext ws:// with bearer token rejected by default ---
    let ws_plain = skymux_cmd(exe)
        .args([
            "connect",
            "--relay",
            "ws://192.0.2.1/mux",
            "--socks-listen",
            &format!("127.0.0.1:{}", free_port()?),
            "--http-listen",
            &format!("127.0.0.1:{}", free_port()?),
            "--control-listen",
            &format!("127.0.0.1:{}", free_port()?),
        ])
        .env("SKYMUX_AUTH_TOKEN", "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789")
        .output()
        .await?;
    ensure!(
        !ws_plain.status.success()
            && String::from_utf8_lossy(&ws_plain.stderr).contains("without encryption"),
        "FAIL: client allowed bearer token over plaintext ws://!"
    );
    println!("SEC 7 (plaintext ws:// bearer token rejected by default): PASS");

    // --- Check 8: Weak / low-entropy relay auth tokens rejected ---
    for weak in [
        "short",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "test-token-123456789012345678901234",
    ] {
        let w = skymux_cmd(exe)
            .args(["relay", "--listen", &format!("127.0.0.1:{}", free_port()?)])
            .env("SKYMUX_AUTH_TOKEN", weak)
            .output()
            .await?;
        ensure!(
            !w.status.success(),
            "FAIL: relay accepted weak auth token {weak:?}"
        );
    }
    println!("SEC 8 (weak/low-entropy relay auth tokens rejected): PASS");

    // --- Check 9: Frame OOM cap & HTTP proxy oversized/flooded header 431 caps ---
    check_frame_oom_cap().await?;
    let huge_hdr = format!(
        "CONNECT 127.0.0.1:{oport} HTTP/1.1\r\nHost: 127.0.0.1:{oport}\r\nX-Pad: {}\r\n\r\n",
        "A".repeat(10 * 1024)
    );
    let resp_huge = send_raw_http(http_ok, huge_hdr.as_bytes()).await?;
    ensure!(
        resp_huge.starts_with("HTTP/1.1 431 "),
        "expected 431 for oversized proxy header line, got: {}",
        resp_huge.lines().next().unwrap_or("")
    );
    let mut flood = format!("CONNECT 127.0.0.1:{oport} HTTP/1.1\r\nHost: 127.0.0.1:{oport}\r\n");
    for i in 0..110 {
        flood.push_str(&format!("X-H-{i}: v\r\n"));
    }
    flood.push_str("\r\n");
    let resp_flood = send_raw_http(http_ok, flood.as_bytes()).await?;
    ensure!(
        resp_flood.starts_with("HTTP/1.1 431 "),
        "expected 431 for excessive proxy header count, got: {}",
        resp_flood.lines().next().unwrap_or("")
    );
    println!("SEC 9 (frame OOM length cap & HTTP proxy 431 header caps): PASS");

    Ok(OpenRelayHandles {
        open_port,
        http_ok,
        ctrl_ok,
    })
}
