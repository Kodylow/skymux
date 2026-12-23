use std::net::TcpListener;
use std::sync::atomic::{AtomicU32, Ordering};

/// Pick a port for a server that is started next.
///
/// Ports come from below the kernel's ephemeral range, so no outgoing connection can take one
/// before the server binds it.
pub fn free_port() -> u16 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    (0..20_000)
        .map(|_| {
            let offset = std::process::id()
                .wrapping_mul(101)
                .wrapping_add(NEXT.fetch_add(1, Ordering::Relaxed));
            10_000 + (offset % 20_000) as u16
        })
        .find(|&port| TcpListener::bind(("0.0.0.0", port)).is_ok())
        .expect("a free port below the ephemeral range")
}
