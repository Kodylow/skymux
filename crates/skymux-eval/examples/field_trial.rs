//! Learning from everyday use, from end to end, with real connections over simulated links.
//!
//! Every phone is the real client in a network namespace of its own, browsing through the real
//! relay over a link that delays, limits and drops IP packets. They all share one
//! [`skymux_service::learning`], as they would on one relay.
//!
//! Linux only, needs root.

#[cfg(target_os = "linux")]
#[path = "field_trial/linux.rs"]
mod linux;

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    linux::main()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("field_trial needs Linux network namespaces and TUN devices");
}
