//! Direct Mode on its own, for `eval/direct_bench.py`.
//! Usage: `direct_proxy <socks_addr> <http_addr> [allow-loopback]`; prints the metrics JSON when stdin closes.
use skymux_client::direct::{run_direct_listeners, DirectAccelerator};
use std::sync::Arc;
use tokio::io::AsyncReadExt;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let (Some(socks), Some(http)) = (args.next(), args.next()) else {
        anyhow::bail!("usage: direct_proxy <socks_addr> <http_addr>");
    };
    let accel = match args.next().as_deref() {
        Some("allow-loopback") => DirectAccelerator::new().allow_loopback(),
        _ => DirectAccelerator::new(),
    };
    let accel = Arc::new(accel);
    let mut stdin = tokio::io::stdin();
    let mut sink = Vec::new();
    tokio::select! {
        r = run_direct_listeners(accel.clone(), socks, http, None) => r?,
        r = stdin.read_to_end(&mut sink) => { r?; }
    }
    println!("{}", serde_json::to_string(&accel.metrics())?);
    Ok(())
}
