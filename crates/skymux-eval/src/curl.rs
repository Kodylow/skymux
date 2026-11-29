//! Shared `curl` subprocess helpers for SkyMux evaluation benchmarks and live demos.

use std::path::Path;
use std::process::Stdio;
use std::time::Instant;
use tokio::process::Command;

/// Build a `curl` command configured with common timeout, CA cert, and proxy flags.
pub(crate) fn build_curl_command(
    url: &str,
    ca_crt: Option<&Path>,
    proxy: Option<&str>,
    max_time_secs: u64,
    write_http_code: bool,
) -> Command {
    let mut cmd = Command::new("curl");
    cmd.args(["-sS", "-o", "/dev/null"]);
    if write_http_code {
        cmd.args(["-w", "%{http_code}"]);
    }
    cmd.args(["--max-time", &max_time_secs.to_string()]);
    if let Some(ca) = ca_crt {
        cmd.arg("--cacert").arg(ca);
    }
    if let Some(p) = proxy {
        cmd.args(["--noproxy", "", "--proxy", p]);
    }
    cmd.arg(url);
    cmd
}

/// Execute a timed `curl` request and return `(http_200, elapsed_ms)`.
pub(crate) async fn curl_timed(
    url: String,
    ca_crt: Option<String>,
    proxy: Option<String>,
) -> (bool, f64) {
    let t0 = Instant::now();
    let mut cmd = build_curl_command(
        &url,
        ca_crt.as_deref().map(Path::new),
        proxy.as_deref(),
        12,
        true,
    );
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

/// Execute a fire-and-forget background `curl` request (killed automatically on drop).
pub(crate) async fn curl_bg(
    url: String,
    ca_crt: Option<std::path::PathBuf>,
    proxy: Option<String>,
) {
    let mut cmd = build_curl_command(&url, ca_crt.as_deref(), proxy.as_deref(), 8, false);
    cmd.stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if let Ok(mut child) = cmd.spawn() {
        let _ = child.wait().await;
    }
}
