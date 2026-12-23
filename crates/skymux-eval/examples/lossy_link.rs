//! Packet-level benchmark of TCP and QUIC carriers over a lossy 600 ms link.
//!
//! `skymux eval-geo` proxies TCP, so it cannot drop packets. This harness puts the client and
//! the relay in separate network namespaces and forwards raw IP packets between two TUN devices,
//! so the kernel's TCP stack and QUIC both see real loss, queueing and delay.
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
