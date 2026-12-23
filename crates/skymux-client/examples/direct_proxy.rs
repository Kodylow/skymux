//! Direct Mode on its own, for `eval/direct_bench.py`.
//! Usage: `direct_proxy <socks_addr> <http_addr> [allow-loopback]`; prints the status JSON when stdin closes.
use skymux_client::direct::DirectAccelerator;
use skymux_client::{ClientListenConfig, Engine};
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
    let listen = ClientListenConfig {
        socks_listen: socks,
        http_listen: http,
        accel_listen: None,
        control_listen: None,
        ..ClientListenConfig::default()
    };
    let engine = Engine::start(Arc::new(accel), listen).await?;
    tokio::io::stdin().read_to_end(&mut Vec::new()).await?;
    println!("{}", serde_json::to_string(&engine.status().await)?);
    Ok(())
}
