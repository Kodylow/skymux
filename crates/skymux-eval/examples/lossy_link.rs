//! Packet-level benchmark of the carriers over a lossy 600 ms link.
//!
//! `skymux-dev eval-geo` proxies TCP, so it cannot drop packets. This harness puts the client and
//! the relay in separate network namespaces and forwards raw IP packets between two TUN devices,
//! so the kernel's TCP stack sees real loss, queueing and delay.
//!
//! Linux only, needs root. See `docs/quic-experiment.md` for the commands behind the numbers.

#[cfg(target_os = "linux")]
#[path = "lossy_link/linux.rs"]
mod linux;

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    linux::main()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("lossy_link needs Linux network namespaces and TUN devices");
}
