//! Control server web hardening, LAN proxy auth, and CLI secret hygiene checks (SEC 10–14).

use super::tools::{send_raw_http, skymux_cmd};
use super::transport::OpenRelayHandles;
use crate::children::ChildGuard;
use crate::{free_port, wait_port};
use anyhow::{ensure, Result};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

pub(super) async fn run_web_control_checks(
    exe: &Path,
    td_path: &Path,
    pki_good: &Path,
    origin_ca_crt: &Path,
    oport: u16,
    handles: &OpenRelayHandles,
    procs: &mut ChildGuard,
) -> Result<()> {
    let open_port = handles.open_port;
    let http_ok = handles.http_ok;
    let ctrl_ok = handles.ctrl_ok;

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
    let health_req =
        format!("GET /health HTTP/1.1\r\nHost: 127.0.0.1:{ctrl_ok}\r\nConnection: close\r\n\r\n");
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
    let lan_auth_file = td_path.join("lan_proxy.auth");
    std::fs::write(&lan_auth_file, "cabin:XyZ987654321CabinSecretToken!\n")?;
    let lan_ctrl_tok_file = td_path.join("lan_ctrl.tok");
    std::fs::write(&lan_ctrl_tok_file, "ControlSecretTokenForLanShareTest99\n")?;

    let cli_lan = skymux_cmd(exe)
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
        (
            "wrong-pass SOCKS5",
            format!("socks5h://cabin:wrong@127.0.0.1:{lan_socks}"),
        ),
        ("unauth HTTP", format!("http://127.0.0.1:{lan_http}")),
        (
            "wrong-pass HTTP",
            format!("http://cabin:wrong@127.0.0.1:{lan_http}"),
        ),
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
        ensure!(!out.status.success(), "FAIL: LAN proxy allowed {label}!");
    }

    // Direct HTTP CONNECT without Proxy-Authorization must return 407.
    let lan_407 = send_raw_http(
        lan_http,
        format!("CONNECT 127.0.0.1:{oport} HTTP/1.1\r\nHost: 127.0.0.1:{oport}\r\n\r\n").as_bytes(),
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
        ensure!(
            String::from_utf8_lossy(&out.stdout).contains(r#""origin":"api""#),
            "unexpected body over {label}"
        );
    }
    println!("SEC 13 (LAN proxy auth: SOCKS5 RFC 1929 & HTTP 407): PASS");

    // --- Check 14: CLI secret hygiene (--auth-token-file, 0600 pairing bundle, networksetup flag injection) ---
    let tok_file = td_path.join("pair_tok.txt");
    std::fs::write(&tok_file, "PairingTokenSecretValueFromFile99999\n")?;
    let pair_out = td_path.join("pair_bundle.json");
    let pair_cmd = skymux_cmd(exe)
        .args([
            "pair",
            "--bundle",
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
        "skymux pair --bundle --auth-token-file --out failed: {}",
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
    let pair_json: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&pair_out)?)?;
    ensure!(
        pair_json["auth_token"] == "PairingTokenSecretValueFromFile99999",
        "pairing bundle did not load token from --auth-token-file"
    );

    let conflict = skymux_cmd(exe)
        .args([
            "pair",
            "--bundle",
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

    let inject = skymux_cmd(exe)
        .args(["macos-proxy", "status", "--service=-setwebproxy"])
        .output()
        .await?;
    ensure!(
        !inject.status.success()
            && String::from_utf8_lossy(&inject.stderr).contains("must not start with '-'"),
        "FAIL: macos-proxy did not reject flag-injected service name"
    );
    println!(
        "SEC 14 (CLI secret hygiene: token-from-file, 0600 bundle, networksetup validation): PASS"
    );

    Ok(())
}
