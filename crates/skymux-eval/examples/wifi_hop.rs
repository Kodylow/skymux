//! Measures the Wi-Fi hop of the network this runs on and prints what was found as JSON.
//!
//! `cargo run --release -p skymux-eval --example wifi_hop [server for the sleep test]`

use skymux_client::wifi_hop::{
    causes, cost_of_rest, find_router, ping_router, HopPlan, Observed, RadioInfo,
};
use std::net::IpAddr;
use std::sync::atomic::AtomicBool;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let far: Option<IpAddr> = std::env::args().nth(1).map(|a| a.parse()).transpose()?;
    let Some(router) = find_router().await else {
        anyhow::bail!("the router does not show itself");
    };
    let hop = ping_router(router, &HopPlan::default(), &AtomicBool::new(false)).await;
    let rest = match far {
        Some(far) => cost_of_rest(far, 6).await,
        None => None,
    };
    let quiet = hop.as_ref().map(|hop| hop.stats());
    let seen = Observed {
        quiet: quiet.as_ref(),
        rest: rest.as_ref(),
        radio: RadioInfo::read(),
        busy: None,
    };
    let found = serde_json::json!({
        "router": router, "radio": seen.radio, "quiet": quiet, "rest": rest, "causes": causes(&seen)
    });
    println!("{found}");
    Ok(())
}
