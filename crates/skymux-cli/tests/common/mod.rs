use std::net::{TcpListener, UdpSocket};
use std::sync::atomic::{AtomicU32, Ordering};

/// Pick a port for a server that is started next.
///
/// Ports come from below the kernel's ephemeral range, so no outgoing connection can take one
/// before the server binds it.
///
/// Test programs run side by side and probe the same ports. The server is another process that takes
/// a moment to bind, so until this process ends it holds the UDP port of the same number, which tells
/// the others to leave the TCP port alone.
pub fn free_port() -> u16 {
    // Every other port, because SkyMux also uses the one after its control port if it can.
    static NEXT: AtomicU32 = AtomicU32::new(0);
    (0..20_000)
        .map(|_| {
            let offset = std::process::id()
                .wrapping_mul(101)
                .wrapping_add(NEXT.fetch_add(2, Ordering::Relaxed));
            10_000 + (offset % 20_000) as u16
        })
        .find(|&port| {
            let Ok(claim) = UdpSocket::bind(("127.0.0.1", port)) else {
                return false;
            };
            let free = TcpListener::bind(("0.0.0.0", port)).is_ok();
            if free {
                std::mem::forget(claim);
            }
            free
        })
        .expect("a free port below the ephemeral range")
}
