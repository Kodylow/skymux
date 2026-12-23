//! What the checks use to run `skymux` and talk to it.

use anyhow::Result;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::Command;

/// Build a `skymux` subprocess command with all inherited `SKYMUX_*`
/// environment variables removed so deployment/host secrets (such as
/// `SKYMUX_AUTH_TOKEN`, `SKYMUX_CONTROL_TOKEN`, or `SKYMUX_PROXY_AUTH`)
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
