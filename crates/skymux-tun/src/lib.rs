//! Turns packets from a VPN interface into connections SkyMux can carry.
//!
//! Android sends every app's packets to the VPN. The HTTP proxy setting reaches only the apps
//! that choose to obey it; this crate handles the rest:
//!
//! - **TCP** ends on this phone, in a small TCP stack. HTTPS continues through the relay, and
//!   other ports directly, because relays refuse them by default.
//! - **DNS** is answered on this phone. Each name gets a placeholder address, so a lookup costs
//!   no round trip and the relay resolves the name where the internet is fast.
//! - **UDP**, such as calls, leaves directly, because the relay carries only TCP. The exception
//!   is QUIC while the relay is in use: it is refused, and apps fall back to TCP at once. While a
//!   call is on, everything the relay carries leaves room for it.
//!
//! IPv6 is not handled: the VPN has no IPv6 address, so Android blocks it and apps use IPv4.
#![cfg(unix)]

mod dns;
mod engine;
mod names;
mod packet;
mod tcp;
mod udp;

pub use engine::{Tun, TunConfig};
pub use names::DNS_SERVER;
