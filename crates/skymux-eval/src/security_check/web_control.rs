//! Control server web hardening, closed listeners, and CLI secret hygiene checks (SEC 10–14).

use super::tools::{send_raw_http, skymux_cmd};
use super::transport::OpenRelayHandles;
use crate::free_port;
use anyhow::{ensure, Result};
use std::path::Path;
use std::time::Duration;

pub(super) async fn run_web_control_checks(
    exe: &Path,
    td_path: &Path,
    handles: &OpenRelayHandles,
) -> Result<()> {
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
            "GET /diagnostics/bundle HTTP/1.1\r\nHost: 127.0.0.1:{ctrl_ok}\r\nOrigin: https://evil.example\r\nConnection: close\r\n\r\n"
        )
        .as_bytes(),
    )
    .await?;
    ensure!(
        csrf_origin.starts_with("HTTP/1.1 403 "),
        "expected 403 for a cross-origin request, got: {}",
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

    // --- Check 13: Nothing that other devices could reach ---
    for flag in ["--socks-listen", "--http-listen", "--control-listen"] {
        let open_to_all = format!("0.0.0.0:{}", free_port()?);
        let mut args = vec!["connect", "--direct"];
        for other in ["--socks-listen", "--http-listen", "--control-listen"] {
            args.extend([
                other,
                if other == flag {
                    &open_to_all
                } else {
                    "127.0.0.1:0"
                },
            ]);
        }
        let run = skymux_cmd(exe).args(&args).kill_on_drop(true).output();
        let out = tokio::time::timeout(Duration::from_secs(8), run).await;
        ensure!(
            out.is_ok_and(|o| o.is_ok_and(|o| !o.status.success())),
            "FAIL: skymux connect opened {flag} to other devices"
        );
    }
    println!("SEC 13 (no listener that other devices can reach): PASS");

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
