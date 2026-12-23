use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// Destination egress policy to prevent SSRF against private/metadata networks.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EgressPolicy {
    pub allow_loopback: bool,
    pub allow_private: bool,
    /// Ports a destination may use. `None` allows every port except [`SMTP_RELAY_PORT`],
    /// which must be listed explicitly so a relay is never a spam source by default.
    pub allowed_ports: Option<Vec<u16>>,
}

/// Server-to-server mail port. Web traffic never needs it, and one abused relay that can
/// reach it gets its host's address blocklisted.
pub const SMTP_RELAY_PORT: u16 = 25;

impl EgressPolicy {
    pub fn check_addr(&self, addr: SocketAddr) -> Result<()> {
        let port_allowed = match self.allowed_ports {
            Some(ref ports) => ports.contains(&addr.port()),
            None => addr.port() != SMTP_RELAY_PORT,
        };
        if !port_allowed {
            return Err(anyhow!(
                "destination port {} blocked by egress policy",
                addr.port()
            ));
        }
        let ip = addr.ip();
        if is_loopback(ip) {
            if self.allow_loopback {
                return Ok(());
            }
            return Err(anyhow!(
                "loopback destination {ip} blocked by egress policy"
            ));
        }
        if is_private_or_special(ip) && !self.allow_private {
            return Err(anyhow!(
                "private/special destination {ip} blocked by egress policy"
            ));
        }
        Ok(())
    }
}

fn is_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback(),
    }
}

fn is_private_or_special(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                || v4.is_multicast()
                || is_cgnat(v4)
                || is_ipv4_benchmarking(v4)
                || is_ipv4_this_network(v4)
                || is_ipv4_ietf_protocol(v4)
                || is_ipv4_reserved_future(v4)
                || is_ipv4_6to4_relay(v4)
        }
        IpAddr::V6(v6) => {
            v6.is_unspecified()
                || v6.is_multicast()
                || is_ipv6_ula(v6)
                || is_ipv6_link_local(v6)
                || is_ipv6_nat64(v6)
                || is_ipv6_benchmarking(v6)
                || is_ipv6_documentation(v6)
                || is_ipv6_discard(v6)
                || is_ipv6_site_local(v6)
                || is_ipv6_6to4(v6)
                || is_ipv6_teredo(v6)
                || is_ipv4_translated(v6)
                || v6
                    .to_ipv4_mapped()
                    .map(|v4| is_private_or_special(IpAddr::V4(v4)) || v4.is_loopback())
                    .unwrap_or(false)
                || v6
                    .to_ipv4()
                    .map(|v4| is_private_or_special(IpAddr::V4(v4)) || v4.is_loopback())
                    .unwrap_or(false)
        }
    }
}

fn is_cgnat(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    o[0] == 100 && (o[1] & 0b1100_0000) == 64
}

/// RFC 2544 benchmarking range: 198.18.0.0/15.
fn is_ipv4_benchmarking(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    o[0] == 198 && (o[1] & 0xfe) == 18
}

/// RFC 1122 "this network": 0.0.0.0/8.
fn is_ipv4_this_network(v4: Ipv4Addr) -> bool {
    v4.octets()[0] == 0
}

/// RFC 6890 IETF protocol assignments: 192.0.0.0/24.
fn is_ipv4_ietf_protocol(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    o[0] == 192 && o[1] == 0 && o[2] == 0
}

/// RFC 1112 reserved for future use: 240.0.0.0/4.
fn is_ipv4_reserved_future(v4: Ipv4Addr) -> bool {
    v4.octets()[0] >= 240
}

/// RFC 7526 deprecated 6to4 relay anycast: 192.88.99.0/24.
fn is_ipv4_6to4_relay(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    o[0] == 192 && o[1] == 88 && o[2] == 99
}

/// RFC 3879 deprecated site-local range: fec0::/10. Some networks still route it internally.
fn is_ipv6_site_local(v6: Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xffc0) == 0xfec0
}

/// RFC 3056 6to4: 2002::/16. Bits 16..48 embed an IPv4 address, which may be private.
fn is_ipv6_6to4(v6: Ipv6Addr) -> bool {
    v6.segments()[0] == 0x2002
}

/// RFC 4380 Teredo: 2001::/32. The low 32 bits embed an obfuscated IPv4 address.
fn is_ipv6_teredo(v6: Ipv6Addr) -> bool {
    let s = v6.segments();
    s[0] == 0x2001 && s[1] == 0
}

/// RFC 2765 IPv4-translated: ::ffff:0:a.b.c.d. Not covered by `to_ipv4_mapped`.
fn is_ipv4_translated(v6: Ipv6Addr) -> bool {
    let s = v6.segments();
    s[..4] == [0, 0, 0, 0] && s[4] == 0xffff && s[5] == 0
}

fn is_ipv6_ula(v6: Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xfe00) == 0xfc00
}

fn is_ipv6_link_local(v6: Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xffc0) == 0xfe80
}

/// RFC 6052 Well-Known Prefix (64:ff9b::/96) and RFC 8215 Local-Use Prefix (64:ff9b:1::/48).
fn is_ipv6_nat64(v6: Ipv6Addr) -> bool {
    let s = v6.segments();
    (s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0)
        || (s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0x0001)
}

/// RFC 5180 IPv6 benchmarking range: 2001:2::/48.
fn is_ipv6_benchmarking(v6: Ipv6Addr) -> bool {
    let s = v6.segments();
    s[0] == 0x2001 && s[1] == 0x0002 && s[2] == 0
}

/// RFC 3849 IPv6 documentation range: 2001:db8::/32.
fn is_ipv6_documentation(v6: Ipv6Addr) -> bool {
    let s = v6.segments();
    s[0] == 0x2001 && s[1] == 0x0db8
}

/// RFC 6666 IPv6 discard-only prefix: 100::/64.
fn is_ipv6_discard(v6: Ipv6Addr) -> bool {
    let s = v6.segments();
    s[0] == 0x0100 && s[1] == 0 && s[2] == 0 && s[3] == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn egress_policy_blocks_ssrf_and_allows_public() {
        let policy = EgressPolicy::default();
        // Loopback, RFC1918, CGNAT, cloud metadata, benchmark, NAT64, IPv6 loopback/ULA/link-local, IPv4-mapped IPv6
        for blocked in [
            "127.0.0.1:443",
            "0.1.2.3:80",
            "10.0.0.1:443",
            "172.16.0.5:443",
            "192.168.1.1:80",
            "192.0.0.1:443",
            "100.64.0.1:443",
            "169.254.169.254:80",
            "198.18.0.1:443",
            "198.19.255.254:80",
            "240.0.0.1:443",
            "[::1]:443",
            "[fc00::1]:443",
            "[fe80::1]:443",
            "[64:ff9b::127.0.0.1]:443",
            "[64:ff9b::10.0.0.1]:443",
            "[64:ff9b::169.254.169.254]:80",
            "[64:ff9b:1::1]:443",
            "[2001:2::1]:443",
            "[2001:db8::1]:443",
            "[100::1]:443",
            "[::ffff:127.0.0.1]:443",
            "[::ffff:10.0.0.1]:443",
            "[::ffff:169.254.169.254]:80",
            "[::ffff:198.18.0.1]:443",
            "192.88.99.1:443",
            "[fec0::1]:443",
            "[2002:7f00:1::]:443",
            "[2002:a9fe:a9fe::]:80",
            "[2001:0:4136:e378:8000:63bf:3fff:fdd2]:443",
            "[::ffff:0:10.0.0.1]:443",
        ] {
            assert!(
                policy.check_addr(blocked.parse().unwrap()).is_err(),
                "expected {blocked} to be blocked by default SSRF policy"
            );
        }
        assert!(policy
            .check_addr("93.184.216.34:443".parse().unwrap())
            .is_ok());
        assert!(policy.check_addr("1.1.1.1:443".parse().unwrap()).is_ok());
        assert!(policy
            .check_addr("[2606:4700:4700::1111]:443".parse().unwrap())
            .is_ok());
        // Google Public DNS shares the 2001::/16 prefix with Teredo and must stay reachable.
        assert!(policy
            .check_addr("[2001:4860:4860::8888]:443".parse().unwrap())
            .is_ok());
    }

    #[test]
    fn smtp_port_is_blocked_unless_explicitly_allowed() {
        let smtp: SocketAddr = "93.184.216.34:25".parse().unwrap();
        assert!(EgressPolicy::default().check_addr(smtp).is_err());
        let opted_in = EgressPolicy {
            allowed_ports: Some(vec![SMTP_RELAY_PORT]),
            ..EgressPolicy::default()
        };
        assert!(opted_in.check_addr(smtp).is_ok());
    }
}
