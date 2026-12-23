//! Which addresses a client may be connected to.

use super::accelerator::DirectAccelerator;
use anyhow::Result;
use skymux_net::EgressPolicy;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use tokio::net::TcpStream;

impl DirectAccelerator {
    /// Decide whether a client may be connected to `ip`.
    ///
    /// Browsers cannot see which address a proxy dials, so their own protection against websites
    /// that point a name at a private address does not work here. Public addresses are always
    /// fine and this device never is. Private networks sit in between: airline sign-in pages
    /// live there, so a name may lead to one on the web ports only, while an address the client
    /// spelled out may use any port because nothing is disguised.
    pub(super) fn check_destination(&self, ip: IpAddr, port: u16, spelled_out: bool) -> Result<()> {
        let ip = embedded_ipv4(ip);
        let addr = SocketAddr::new(ip, port);
        let policy = EgressPolicy {
            allow_loopback: self.allow_loopback,
            ..EgressPolicy::default()
        };
        let Err(blocked) = policy.check_addr(addr) else {
            return Ok(());
        };
        if is_private_network(ip) && (spelled_out || port == 80 || port == 443) {
            return Ok(());
        }
        Err(blocked)
    }

    /// The addresses from a DNS answer that may be dialed. A name with both public and private
    /// addresses is a rebinding trick rather than a sign-in page, so only its public ones count.
    pub(super) fn allowed_addrs(&self, addrs: &[IpAddr], port: u16) -> Result<Vec<IpAddr>> {
        let mut refused = None;
        let mut allowed = Vec::new();
        for ip in addrs {
            match self.check_destination(*ip, port, false) {
                Ok(()) => allowed.push(*ip),
                Err(e) => refused = Some(e),
            }
        }
        if allowed
            .iter()
            .any(|ip| !is_private_network(embedded_ipv4(*ip)))
        {
            allowed.retain(|ip| !is_private_network(embedded_ipv4(*ip)));
        }
        match refused {
            Some(e) if allowed.is_empty() => Err(e),
            _ => Ok(allowed),
        }
    }
}

/// The IPv4 address inside an IPv4-mapped or NAT64 address, or `ip` unchanged. IPv6-only mobile
/// networks give every IPv4 site a NAT64 address, so it must be judged by what is inside.
pub(super) fn embedded_ipv4(ip: IpAddr) -> IpAddr {
    let IpAddr::V6(v6) = ip else { return ip };
    if let Some(v4) = v6.to_ipv4_mapped() {
        return v4.into();
    }
    match v6.octets() {
        [0, 0x64, 0xff, 0x9b, 0, 0, 0, 0, 0, 0, 0, 0, a, b, c, d] => {
            Ipv4Addr::new(a, b, c, d).into()
        }
        _ => ip,
    }
}

/// RFC 1918, carrier-grade NAT (100.64.0.0/10) and IPv6 unique local addresses.
pub(super) fn is_private_network(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_private() || (a == 100 && b & 0xc0 == 64)
        }
        IpAddr::V6(v6) => v6.segments()[0] & 0xfe00 == 0xfc00,
    }
}

pub(super) fn is_self_connection(stream: &TcpStream) -> bool {
    match (stream.local_addr(), stream.peer_addr()) {
        (Ok(local), Ok(peer)) => local.ip() == peer.ip(),
        _ => false,
    }
}
