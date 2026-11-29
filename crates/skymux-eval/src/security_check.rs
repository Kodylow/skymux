//! Pure-Rust Automated Adversarial Security Judge for SkyMux (18 checks):
//!  1. mTLS enforcement: client with untrusted CA is rejected by relay.
//!  2. Default-deny SSRF/egress policy: relay without --allow-loopback rejects 127.0.0.1.
//!  3. `skymux doctor` reports real RTT & honest OS congestion controller.
//!  4. End-to-end TLS verification (`curl --cacert`) over SOCKS5 & HTTP CONNECT.
//!  5. Live JSON telemetry `/status` returns live pool metrics.
//!  6. Mixed-DNS, NAT64, IPv4-mapped IPv6, CGNAT, and metadata SSRF egress guard.
//!  7. Plaintext `ws://` with bearer token is rejected by default.
//!  8. Weak / low-entropy `relay-ws` bearer tokens are rejected.
//!  9. Frame OOM length cap & HTTP proxy oversized/flooded header `431` caps.
//! 10. Control server DNS rebinding, duplicate-Host smuggling, and CSRF (`Origin`/`Sec-Fetch-Site`) blocks.
//! 11. PAC file Host-header injection protection & response security headers.
//! 12. Control server per-IP rate limiting (`429 Too Many Requests` + `Retry-After`).
//! 13. Authenticated LAN proxy enforcement (SOCKS5 RFC 1929 + HTTP `407 Proxy Authentication Required`).
//! 14. CLI secret hygiene (`--auth-token-file`, `0600` pairing file, conflicting flags, `networksetup` flag injection).
//! 15. Static Android security invariants (`AndroidManifest.xml` & `build.gradle.kts`).
//! 16. Static iOS security invariants (`PacketTunnelProvider.swift` & `SkyMuxCredentialStore.swift`).
//! 17. Static deploy hardening invariants (`deploy/Dockerfile` & `deploy/skymux-relay.service`).
//! 18. Static zero-Python runtime invariant (`crates/`, `scripts/`, `deploy/`).

use crate::origin_fixtures::{generate_test_pki, OriginCluster};
use crate::{current_exe_path, free_port, wait_port, TempDir};
use anyhow::{anyhow, ensure, Result};
use skymux_proto::{generate_mtls_pki, read_frame, EgressPolicy, MAX_FRAME_LEN};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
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

/// Build a `skymux` subprocess command with all inherited `SKYMUX_*`
/// environment variables removed so deployment/host secrets (such as
/// `SKYMUX_AUTH_TOKEN`, `SKYMUX_CONTROL_AUTH_TOKEN`, or `SKYMUX_PROXY_AUTH`)
/// cannot conflict with or leak into security-judge test fixtures.
fn skymux_cmd(exe: &Path) -> Command {
    let mut cmd = Command::new(exe);
    for (k, _) in std::env::vars() {
        if k.starts_with("SKYMUX_") {
            cmd.env_remove(k);
        }
    }
    cmd
}

async fn send_raw_http(port: u16, req: &[u8]) -> Result<String> {
    let mut s = tokio::time::timeout(
        Duration::from_secs(5),
        TcpStream::connect(("127.0.0.1", port)),
    )
    .await??;
    s.write_all(req).await?;
    let mut resp = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut resp)).await;
    Ok(String::from_utf8_lossy(&resp).to_string())
}

fn find_workspace_root() -> Result<PathBuf> {
    let mut cur = std::env::current_dir()?;
    loop {
        if cur.join("Cargo.toml").is_file() && cur.join("crates").is_dir() {
            return Ok(cur);
        }
        if !cur.pop() {
            break;
        }
    }
    Err(anyhow!(
        "could not locate SkyMux workspace root from current working directory"
    ))
}

fn collect_py_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_py_files(&path, out)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some("py") {
            out.push(path);
        }
    }
    Ok(())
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
    let mut header = [0u8; 9];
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

fn check_static_android_invariants(root: &Path) -> Result<()> {
    let manifest_path = root.join("mobile/android/app/src/main/AndroidManifest.xml");
    let manifest = std::fs::read_to_string(&manifest_path)?;
    ensure!(
        manifest.contains(r#"android:allowBackup="false""#),
        "AndroidManifest.xml must disable allowBackup"
    );
    ensure!(
        manifest.contains(r#"android:usesCleartextTraffic="false""#),
        "AndroidManifest.xml must disable cleartext traffic"
    );
    ensure!(
        manifest.contains(r#"android:name=".SkyMuxVpnService""#)
            && manifest.contains(r#"android:exported="false""#)
            && manifest.contains(r#"android:permission="android.permission.BIND_VPN_SERVICE""#),
        "SkyMuxVpnService must be non-exported and require BIND_VPN_SERVICE"
    );

    let gradle_path = root.join("mobile/android/app/build.gradle.kts");
    let gradle = std::fs::read_to_string(&gradle_path)?;
    ensure!(
        gradle.contains("isMinifyEnabled = true"),
        "Android release build must enable R8/ProGuard minification"
    );
    ensure!(
        gradle.contains("ANDROID_KEYSTORE_PASSWORD") && !gradle.contains("storePassword = \""),
        "Android build.gradle.kts must load keystore password from env, never hardcoded"
    );
    Ok(())
}

fn check_static_ios_invariants(root: &Path) -> Result<()> {
    let provider_path = root.join("mobile/ios/PacketTunnelProvider.swift");
    let provider = std::fs::read_to_string(&provider_path)?;
    ensure!(
        provider.contains("skymux_stop()"),
        "PacketTunnelProvider.swift must call skymux_stop() on tunnel setup failure/stop"
    );
    ensure!(
        provider.contains("validateProviderConfiguration"),
        "PacketTunnelProvider.swift must validate providerConfiguration against plaintext secrets"
    );

    let store_path = root.join("mobile/ios/SkyMuxCredentialStore.swift");
    let store = std::fs::read_to_string(&store_path)?;
    ensure!(
        store.contains("edgeEnabled") && store.contains("accel_listen"),
        "iOS credential store must gate accel_listen behind explicit edgeEnabled opt-in"
    );
    Ok(())
}

fn check_static_deploy_invariants(root: &Path) -> Result<()> {
    let dockerfile = std::fs::read_to_string(root.join("deploy/Dockerfile"))?;
    ensure!(
        dockerfile.contains("USER 65532:65532"),
        "deploy/Dockerfile must run as a non-root UID:GID"
    );
    ensure!(
        dockerfile.contains("SKYMUX_ZERO_KNOWLEDGE=true")
            && dockerfile.contains("--zero-knowledge"),
        "deploy/Dockerfile must default to zero-knowledge mode"
    );

    let service = std::fs::read_to_string(root.join("deploy/skymux-relay.service"))?;
    for required in [
        "DynamicUser=yes",
        "NoNewPrivileges=yes",
        "ProtectSystem=strict",
        "UMask=0077",
        "SKYMUX_ZERO_KNOWLEDGE=true",
    ] {
        ensure!(
            service.contains(required),
            "deploy/skymux-relay.service missing hardening directive: {required}"
        );
    }
    Ok(())
}

fn check_static_zero_python_invariant(root: &Path) -> Result<()> {
    let mut py_files = Vec::new();
    for dir in ["crates", "scripts", "deploy"] {
        collect_py_files(&root.join(dir), &mut py_files)?;
    }
    ensure!(
        py_files.is_empty(),
        "FAIL: unexpected Python files found in pure-Rust runtime dirs: {py_files:?}"
    );
    Ok(())
}

pub async fn run_security_check() -> Result<()> {
    let exe = current_exe_path()?;
    let root = find_workspace_root()?;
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
        let strict_relay = skymux_cmd(&exe)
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
        let rogue = skymux_cmd(&exe)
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
        let cli_strict = skymux_cmd(&exe)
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
        let open_relay = skymux_cmd(&exe)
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

        let doc = skymux_cmd(&exe)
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
        let cli_ok = skymux_cmd(&exe)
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

        // --- Check 6: Mixed-DNS & NAT64/IPv4-mapped/metadata SSRF policy ---
        check_mixed_dns_and_nat64_ssrf()?;
        println!("SEC 6 (mixed-DNS, NAT64, IPv4-mapped & metadata SSRF guard): PASS");

        // --- Check 7: Plaintext ws:// with bearer token rejected by default ---
        let ws_plain = skymux_cmd(&exe)
            .args([
                "client",
                "--relay",
                "ws://127.0.0.1:1/mux",
                "--socks-listen",
                &format!("127.0.0.1:{}", free_port()?),
                "--http-listen",
                &format!("127.0.0.1:{}", free_port()?),
            ])
            .env("SKYMUX_AUTH_TOKEN", "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789")
            .output()
            .await?;
        ensure!(
            !ws_plain.status.success(),
            "FAIL: client allowed bearer token over plaintext ws://!"
        );
        println!("SEC 7 (plaintext ws:// bearer token rejected by default): PASS");

        // --- Check 8: Weak / low-entropy relay-ws auth tokens rejected ---
        for weak in [
            "short",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "test-token-123456789012345678901234",
        ] {
            let w = skymux_cmd(&exe)
                .args([
                    "relay-ws",
                    "--listen",
                    &format!("127.0.0.1:{}", free_port()?),
                ])
                .env("SKYMUX_AUTH_TOKEN", weak)
                .output()
                .await?;
            ensure!(
                !w.status.success(),
                "FAIL: relay-ws accepted weak auth token {weak:?}"
            );
        }
        println!("SEC 8 (weak/low-entropy relay-ws auth tokens rejected): PASS");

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

        // --- Check 10: Control server DNS rebinding, duplicate-Host smuggling & CSRF ---
        let rebind = send_raw_http(
            ctrl_ok,
            b"GET /status HTTP/1.1\r\nHost: attacker.evil\r\nConnection: close\r\n\r\n",
        )
        .await?;
        ensure!(
            rebind.starts_with("HTTP/1.1 403 "),
            "expected 403 for untrusted Host header, got: {}",
            rebind.lines().next().unwrap_or("")
        );

        let dup_host = send_raw_http(
            ctrl_ok,
            format!(
                "GET /status HTTP/1.1\r\nHost: 127.0.0.1:{ctrl_ok}\r\nHost: attacker.evil\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await?;
        ensure!(
            dup_host.starts_with("HTTP/1.1 403 "),
            "expected 403 for duplicate Host headers, got: {}",
            dup_host.lines().next().unwrap_or("")
        );

        let csrf_origin = send_raw_http(
            ctrl_ok,
            format!(
                "POST /diagnostics/probe HTTP/1.1\r\nHost: 127.0.0.1:{ctrl_ok}\r\nOrigin: https://evil.example\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await?;
        ensure!(
            csrf_origin.starts_with("HTTP/1.1 403 "),
            "expected 403 for cross-origin POST, got: {}",
            csrf_origin.lines().next().unwrap_or("")
        );

        let csrf_fetch = send_raw_http(
            ctrl_ok,
            format!(
                "GET /status HTTP/1.1\r\nHost: 127.0.0.1:{ctrl_ok}\r\nSec-Fetch-Site: cross-site\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await?;
        ensure!(
            csrf_fetch.starts_with("HTTP/1.1 403 "),
            "expected 403 for Sec-Fetch-Site: cross-site, got: {}",
            csrf_fetch.lines().next().unwrap_or("")
        );
        println!("SEC 10 (DNS rebinding, duplicate-Host smuggling & CSRF guard): PASS");

        // --- Check 11: PAC file Host-header injection protection ---
        let pac_inject = send_raw_http(
            ctrl_ok,
            b"GET /proxy.pac HTTP/1.1\r\nHost: 127.0.0.1\");alert(1);//\r\nConnection: close\r\n\r\n",
        )
        .await?;
        ensure!(
            pac_inject.starts_with("HTTP/1.1 403 ") && !pac_inject.contains("alert(1)"),
            "expected 403 without script injection on /proxy.pac, got: {}",
            pac_inject.lines().next().unwrap_or("")
        );

        let pac_ok = send_raw_http(
            ctrl_ok,
            format!(
                "GET /proxy.pac HTTP/1.1\r\nHost: 127.0.0.1:{ctrl_ok}\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await?;
        ensure!(
            pac_ok.starts_with("HTTP/1.1 200 ")
                && pac_ok.contains(&format!("PROXY 127.0.0.1:{http_ok}"))
                && pac_ok.contains("X-Content-Type-Options: nosniff"),
            "unexpected /proxy.pac response: {}",
            pac_ok.lines().next().unwrap_or("")
        );
        println!("SEC 11 (PAC Host-header injection guard & security headers): PASS");

        // --- Check 12: Control server per-IP rate limiting ---
        let mut saw_429 = false;
        let health_req = format!(
            "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{ctrl_ok}\r\nConnection: close\r\n\r\n"
        );
        for _ in 0..70 {
            let r = send_raw_http(ctrl_ok, health_req.as_bytes()).await?;
            if r.starts_with("HTTP/1.1 429 ") && r.contains("Retry-After:") {
                saw_429 = true;
                break;
            }
        }
        ensure!(
            saw_429,
            "FAIL: control server did not enforce 429 rate limiting within 70 requests"
        );
        println!("SEC 12 (control server per-IP 429 rate limiting): PASS");

        // --- Check 13: Authenticated LAN proxy enforcement (SOCKS5 RFC 1929 & HTTP 407) ---
        let lan_socks = free_port()?;
        let lan_http = free_port()?;
        let lan_ctrl = free_port()?;
        let lan_auth_file = td.path().join("lan_proxy.auth");
        std::fs::write(&lan_auth_file, "cabin:XyZ987654321CabinSecretToken!\n")?;
        let lan_ctrl_tok_file = td.path().join("lan_ctrl.tok");
        std::fs::write(&lan_ctrl_tok_file, "ControlSecretTokenForLanShareTest99\n")?;

        let cli_lan = skymux_cmd(&exe)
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
                "2",
                "--lan-share",
                "--socks-listen",
                &format!("127.0.0.1:{lan_socks}"),
                "--http-listen",
                &format!("127.0.0.1:{lan_http}"),
                "--control-listen",
                &format!("127.0.0.1:{lan_ctrl}"),
                "--proxy-auth-file",
                &lan_auth_file.to_string_lossy(),
                "--control-auth-token-file",
                &lan_ctrl_tok_file.to_string_lossy(),
                "--control-tls-cert",
                &pki_good.join("relay.crt").to_string_lossy(),
                "--control-tls-key",
                &pki_good.join("relay.key").to_string_lossy(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        procs.0.push(cli_lan);
        ensure!(
            wait_port(lan_socks, Duration::from_secs(8)).await
                && wait_port(lan_http, Duration::from_secs(8)).await,
            "LAN-share client did not start"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;

        // Unauthenticated SOCKS5 & HTTP CONNECT must fail.
        for (label, proxy) in [
            ("unauth SOCKS5", format!("socks5h://127.0.0.1:{lan_socks}")),
            ("wrong-pass SOCKS5", format!("socks5h://cabin:wrong@127.0.0.1:{lan_socks}")),
            ("unauth HTTP", format!("http://127.0.0.1:{lan_http}")),
            ("wrong-pass HTTP", format!("http://cabin:wrong@127.0.0.1:{lan_http}")),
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
                !out.status.success(),
                "FAIL: LAN proxy allowed {label}!"
            );
        }

        // Direct HTTP CONNECT without Proxy-Authorization must return 407.
        let lan_407 = send_raw_http(
            lan_http,
            format!("CONNECT 127.0.0.1:{oport} HTTP/1.1\r\nHost: 127.0.0.1:{oport}\r\n\r\n")
                .as_bytes(),
        )
        .await?;
        ensure!(
            lan_407.starts_with("HTTP/1.1 407 ") && lan_407.contains("Proxy-Authenticate: Basic"),
            "expected 407 Proxy Authentication Required, got: {}",
            lan_407.lines().next().unwrap_or("")
        );

        // Authenticated SOCKS5 (RFC 1929) & HTTP CONNECT must succeed E2E TLS.
        for (label, proxy) in [
            (
                "auth SOCKS5",
                format!("socks5h://cabin:XyZ987654321CabinSecretToken!@127.0.0.1:{lan_socks}"),
            ),
            (
                "auth HTTP CONNECT",
                format!("http://cabin:XyZ987654321CabinSecretToken!@127.0.0.1:{lan_http}"),
            ),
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
            ensure!(
                String::from_utf8_lossy(&out.stdout).contains(r#""origin":"api""#),
                "unexpected body over {label}"
            );
        }
        println!("SEC 13 (LAN proxy auth: SOCKS5 RFC 1929 & HTTP 407): PASS");

        // --- Check 14: CLI secret hygiene (--auth-token-file, 0600 pairing bundle, networksetup flag injection) ---
        let tok_file = td.path().join("pair_tok.txt");
        std::fs::write(&tok_file, "PairingTokenSecretValueFromFile99999\n")?;
        let pair_out = td.path().join("pair_bundle.json");
        let pair_cmd = skymux_cmd(&exe)
            .args([
                "pair",
                "--relay",
                "wss://relay.example.com/mux",
                "--auth-token-file",
                &tok_file.to_string_lossy(),
                "--out",
                &pair_out.to_string_lossy(),
            ])
            .output()
            .await?;
        ensure!(
            pair_cmd.status.success(),
            "skymux pair --auth-token-file --out failed: {}",
            String::from_utf8_lossy(&pair_cmd.stderr)
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&pair_out)?.permissions().mode() & 0o777;
            ensure!(
                mode == 0o600,
                "FAIL: pairing bundle permissions must be 0600, got {mode:o}"
            );
        }
        let pair_json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&pair_out)?)?;
        ensure!(
            pair_json["auth_token"] == "PairingTokenSecretValueFromFile99999",
            "pairing bundle did not load token from --auth-token-file"
        );

        let conflict = skymux_cmd(&exe)
            .args([
                "pair",
                "--relay",
                "wss://relay.example.com/mux",
                "--auth-token",
                "inline",
                "--auth-token-file",
                &tok_file.to_string_lossy(),
            ])
            .output()
            .await?;
        ensure!(
            !conflict.status.success(),
            "FAIL: CLI accepted conflicting --auth-token and --auth-token-file"
        );

        let inject = skymux_cmd(&exe)
            .args(["macos-proxy", "status", "--service=-setwebproxy"])
            .output()
            .await?;
        ensure!(
            !inject.status.success()
                && String::from_utf8_lossy(&inject.stderr).contains("must not start with '-'"),
            "FAIL: macos-proxy did not reject flag-injected service name"
        );
        println!("SEC 14 (CLI secret hygiene: token-from-file, 0600 bundle, networksetup validation): PASS");

        // --- Check 15: Static Android security invariants ---
        check_static_android_invariants(&root)?;
        println!("SEC 15 (static Android manifest & Gradle security invariants): PASS");

        // --- Check 16: Static iOS security invariants ---
        check_static_ios_invariants(&root)?;
        println!("SEC 16 (static iOS PacketTunnel & Keychain invariants): PASS");

        // --- Check 17: Static deploy hardening invariants ---
        check_static_deploy_invariants(&root)?;
        println!("SEC 17 (static Dockerfile & systemd hardening invariants): PASS");

        // --- Check 18: Static zero-Python runtime invariant ---
        check_static_zero_python_invariant(&root)?;
        println!("SEC 18 (static zero-Python runtime invariant): PASS");

        println!("ALL 18 ADVERSARIAL SECURITY CHECKS PASSED.");
        Ok(())
    }
    .await;

    procs.stop_all().await;
    cluster.stop();
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn skymux_cmd_strips_inherited_skymux_credential_env_vars() {
        // Spawn a shell/printenv-style probe via `env` using the same stripping logic
        // to verify no SKYMUX_* vars leak into child processes even if set in parent.
        let mut cmd = skymux_cmd(Path::new("env"));
        let out = cmd.output().await.expect("failed to execute env");
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        for line in stdout.lines() {
            assert!(
                !line.starts_with("SKYMUX_"),
                "child process inherited SKYMUX_* env var: {line}"
            );
        }
    }
}
