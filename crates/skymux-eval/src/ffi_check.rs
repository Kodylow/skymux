//! Pure-Rust runner for the compiled `eval/test_ffi.c` harness.

use crate::{current_exe_path, free_port, wait_port, TempDir};
use anyhow::{ensure, Result};
use skymux_proto::generate_mtls_pki;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

pub async fn run_ffi_check(harness_bin: &Path) -> Result<()> {
    let exe = current_exe_path()?;
    let td = TempDir::new("skymux-ffi-", None)?;
    let sans = vec!["127.0.0.1".to_string(), "localhost".to_string()];
    generate_mtls_pki(td.path(), &sans)?;

    let rport = free_port()?;
    let sport = free_port()?;
    let hport = free_port()?;

    let mut relay = Command::new(&exe)
        .args([
            "relay",
            "--listen",
            &format!("127.0.0.1:{rport}"),
            "--ca-cert",
            &td.path().join("ca.crt").to_string_lossy(),
            "--cert",
            &td.path().join("relay.crt").to_string_lossy(),
            "--key",
            &td.path().join("relay.key").to_string_lossy(),
            "--allow-loopback",
            "--allow-edge-tls",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;

    let result = async {
        ensure!(
            wait_port(rport, Duration::from_secs(8)).await,
            "relay failed to start for FFI check"
        );
        let cfg = serde_json::json!({
            "relay": format!("127.0.0.1:{rport}"),
            "server_name": "localhost",
            "ca_cert_path": td.path().join("ca.crt").to_string_lossy(),
            "cert_path": td.path().join("client.crt").to_string_lossy(),
            "key_path": td.path().join("client.key").to_string_lossy(),
            "carriers": 4,
            "socks_listen": format!("127.0.0.1:{sport}"),
            "http_listen": format!("127.0.0.1:{hport}"),
        })
        .to_string();

        let out = Command::new(harness_bin).arg(&cfg).output().await?;
        ensure!(
            out.status.success(),
            "C-FFI harness failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        if let Some(last) = stdout.trim().lines().last() {
            println!("{last}");
        }
        Ok(())
    }
    .await;

    let _ = relay.start_kill();
    let _ = tokio::time::timeout(Duration::from_secs(3), relay.wait()).await;
    result
}
