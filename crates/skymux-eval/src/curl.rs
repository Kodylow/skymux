//! A timed `curl` request, for benchmarks.

use std::time::Instant;
use tokio::process::Command;

/// Returns whether the answer was 200, and the milliseconds it took.
pub(crate) async fn curl_timed(
    url: String,
    ca_crt: Option<String>,
    proxy: Option<String>,
) -> (bool, f64) {
    let t0 = Instant::now();
    let mut cmd = Command::new("curl");
    cmd.args(["-sS", "-o", "/dev/null", "-w", "%{http_code}"])
        .args(["--max-time", "12"]);
    if let Some(ca) = ca_crt {
        cmd.arg("--cacert").arg(ca);
    }
    if let Some(p) = proxy {
        cmd.args(["--noproxy", "", "--proxy", &p]);
    }
    let out = cmd.arg(url).output().await;
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    match out {
        Ok(o) if o.status.success() => {
            let code = String::from_utf8_lossy(&o.stdout);
            (code.trim() == "200", ms)
        }
        _ => (false, ms),
    }
}
