//! The relay's addresses, remembered between dials.

use std::net::SocketAddr;

/// Relay addresses remembered between dials.
#[derive(Default)]
pub(super) struct KnownAddrs {
    pub(super) addrs: Vec<SocketAddr>,
    /// `addrs[0]` accepted a connection the last time it was tried.
    pub(super) proven: bool,
}
