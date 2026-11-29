//! Pure-Rust Automated Adversarial Security Judge for SkyMux (19 checks):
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
//! 19. Static architectural hygiene invariant (<=750 LOC per `crates/*/src/*.rs` & single canonical `constant_time_eq`).

mod static_invariants;
mod transport;
mod web_control;

use crate::origin_fixtures::{generate_test_pki, OriginCluster};
use crate::{current_exe_path, TempDir};
use anyhow::{anyhow, Result};
use skymux_proto::generate_mtls_pki;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};

pub(super) struct ChildCleanup(pub(super) Vec<Child>);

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
pub(super) fn skymux_cmd(exe: &Path) -> Command {
    let mut cmd = Command::new(exe);
    for (k, _) in std::env::vars() {
        if k.starts_with("SKYMUX_") {
            cmd.env_remove(k);
        }
    }
    cmd
}

pub(super) async fn send_raw_http(port: u16, req: &[u8]) -> Result<String> {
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
        let open_handles = transport::run_transport_checks(
            &exe,
            &pki_good,
            &pki_rogue,
            &origin_pki.ca_crt,
            oport,
            &mut procs,
        )
        .await?;

        web_control::run_web_control_checks(
            &exe,
            td.path(),
            &pki_good,
            &origin_pki.ca_crt,
            oport,
            &open_handles,
            &mut procs,
        )
        .await?;

        static_invariants::run_static_invariants(&root)?;

        println!("ALL 19 ADVERSARIAL SECURITY CHECKS PASSED.");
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
