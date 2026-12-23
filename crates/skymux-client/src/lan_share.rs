use std::net::{IpAddr, Ipv4Addr, SocketAddr};

/// Returns `true` if `ip` is a usable non-loopback LAN IPv4 candidate for peer proxy sharing.
pub(crate) fn is_usable_lan_ipv4(ip: Ipv4Addr) -> bool {
    !ip.is_loopback()
        && !ip.is_unspecified()
        && !ip.is_broadcast()
        && !ip.is_multicast()
        && !ip.is_link_local()
}

/// Priority bucket for ordering LAN IPv4 candidates (lower = preferred):
/// 0: RFC 1918 private LAN (`192.168.0.0/16`, `10.0.0.0/8`, `172.16.0.0/12`)
/// 1: CGNAT / shared address space (`100.64.0.0/10`)
/// 2: Other routable unicast IPv4 addresses
fn lan_ipv4_priority(ip: Ipv4Addr) -> u8 {
    let octets = ip.octets();
    if ip.is_private() {
        0
    } else if octets[0] == 100 && (octets[1] & 0b1100_0000) == 64 {
        1
    } else {
        2
    }
}

/// Filter, rank, and deduplicate LAN IPv4 candidates.
///
/// Order of preference:
/// 1. Explicitly bound non-loopback IPv4 listener addresses (in order)
/// 2. Active outbound route source IPv4 addresses (in order)
/// 3. Remaining UP non-loopback IPv4 interface addresses sorted by RFC 1918 > CGNAT > other unicast
pub(crate) fn select_lan_ipv4_candidates(
    bound_ips: &[IpAddr],
    route_ips: &[Ipv4Addr],
    interface_ips: &[Ipv4Addr],
) -> Vec<String> {
    let mut selected: Vec<Ipv4Addr> = Vec::new();
    let mut push_unique = |ip: Ipv4Addr| {
        if is_usable_lan_ipv4(ip) && !selected.contains(&ip) {
            selected.push(ip);
        }
    };

    for &ip in bound_ips {
        match ip {
            IpAddr::V4(v4) => push_unique(v4),
            IpAddr::V6(v6) => {
                if let Some(v4) = v6.to_ipv4_mapped() {
                    push_unique(v4);
                }
            }
        }
    }

    for &ip in route_ips {
        push_unique(ip);
    }

    let mut ranked_ifaces: Vec<Ipv4Addr> = interface_ips
        .iter()
        .copied()
        .filter(|&ip| is_usable_lan_ipv4(ip))
        .collect();
    ranked_ifaces.sort_by_key(|&ip| (lan_ipv4_priority(ip), ip));
    for ip in ranked_ifaces {
        push_unique(ip);
    }

    selected.into_iter().map(|ip| ip.to_string()).collect()
}

fn probe_outbound_ipv4_routes() -> Vec<Ipv4Addr> {
    // UDP connect() queries the OS routing table without sending any packet on the wire.
    const PROBE_TARGETS: &[&str] = &[
        "1.1.1.1:80",
        "192.0.2.1:80",
        "10.255.255.254:80",
        "192.168.255.254:80",
    ];
    let mut found = Vec::new();
    for target in PROBE_TARGETS {
        if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0") {
            if sock.connect(target).is_ok() {
                if let Ok(SocketAddr::V4(local)) = sock.local_addr() {
                    let ip = *local.ip();
                    if is_usable_lan_ipv4(ip) && !found.contains(&ip) {
                        found.push(ip);
                    }
                }
            }
        }
    }
    found
}

#[cfg(unix)]
fn enumerate_host_ipv4_interfaces() -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `getifaddrs` writes a valid linked-list head pointer to `ifap` on
    // success (return value 0), which we free via `freeifaddrs` before returning.
    if unsafe { libc::getifaddrs(&mut ifap) } != 0 || ifap.is_null() {
        return out;
    }
    let mut cur = ifap;
    while !cur.is_null() {
        // SAFETY: `cur` is a non-null node in the linked list allocated by `getifaddrs`.
        let ifa = unsafe { &*cur };
        let flags = ifa.ifa_flags;
        let is_up = (flags & (libc::IFF_UP as libc::c_uint)) != 0;
        let is_loopback = (flags & (libc::IFF_LOOPBACK as libc::c_uint)) != 0;
        if is_up && !is_loopback && !ifa.ifa_addr.is_null() {
            // SAFETY: `ifa_addr` is non-null and its `sa_family` field is valid to inspect.
            let family = unsafe { libc::c_int::from((*ifa.ifa_addr).sa_family) };
            if family == libc::AF_INET {
                // SAFETY: `sa_family == AF_INET` guarantees `ifa_addr` points to a `sockaddr_in`.
                let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
                let ip = Ipv4Addr::from(sin.sin_addr.s_addr.to_ne_bytes());
                out.push(ip);
            }
        }
        cur = ifa.ifa_next;
    }
    // SAFETY: `ifap` was returned by `getifaddrs` and has not been freed yet.
    unsafe { libc::freeifaddrs(ifap) };
    out
}

#[cfg(not(unix))]
fn enumerate_host_ipv4_interfaces() -> Vec<Ipv4Addr> {
    Vec::new()
}

/// Detect active non-loopback LAN IPv4 address candidates for peer proxy sharing.
pub fn detect_lan_ipv4_candidates(bound_ips: &[IpAddr]) -> Vec<String> {
    let route_ips = probe_outbound_ipv4_routes();
    let iface_ips = enumerate_host_ipv4_interfaces();
    select_lan_ipv4_candidates(bound_ips, &route_ips, &iface_ips)
}

/// Whether this device reaches the internet through an iPhone that shares its mobile data. iPhones
/// always use this range, and hardly anything else does.
pub(crate) fn is_on_iphone_hotspot() -> bool {
    probe_outbound_ipv4_routes()
        .iter()
        .any(|ip| matches!(ip.octets(), [172, 20, 10, 0..=15]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv6Addr;

    #[test]
    fn lan_ipv4_candidate_filtering_ranking_and_empty_fallback() {
        // Fallback when no non-loopback interface is present: loopback, unspecified,
        // link-local, multicast, and broadcast must all be excluded.
        let none = select_lan_ipv4_candidates(
            &[
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                IpAddr::V6(Ipv6Addr::LOCALHOST),
                IpAddr::V6(Ipv6Addr::UNSPECIFIED),
            ],
            &[Ipv4Addr::LOCALHOST],
            &[
                Ipv4Addr::new(127, 0, 0, 1),
                Ipv4Addr::new(127, 0, 1, 1),
                Ipv4Addr::new(0, 0, 0, 0),
                Ipv4Addr::new(169, 254, 12, 34),
                Ipv4Addr::new(224, 0, 0, 1),
                Ipv4Addr::new(255, 255, 255, 255),
            ],
        );
        assert!(
            none.is_empty(),
            "expected empty LAN candidate list when only non-routable/loopback IPs exist, got {none:?}"
        );

        // Ranking: explicitly bound IPv4 first, then active route IPv4, then remaining
        // interface IPs sorted by RFC1918 > CGNAT > other unicast, deduplicated.
        let ranked = select_lan_ipv4_candidates(
            &[
                IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                IpAddr::V4(Ipv4Addr::new(192, 168, 50, 9)),
            ],
            &[
                Ipv4Addr::new(10, 42, 0, 17),
                Ipv4Addr::new(192, 168, 50, 9), // duplicate of bound IP
            ],
            &[
                Ipv4Addr::new(127, 0, 0, 1),
                Ipv4Addr::new(169, 254, 1, 2),
                Ipv4Addr::new(198, 51, 100, 7), // public unicast (priority 2)
                Ipv4Addr::new(100, 64, 0, 5),   // CGNAT (priority 1)
                Ipv4Addr::new(172, 16, 4, 8),   // RFC 1918 (priority 0)
                Ipv4Addr::new(10, 42, 0, 17),   // duplicate of route IP
            ],
        );
        assert_eq!(
            ranked,
            vec![
                "192.168.50.9",
                "10.42.0.17",
                "172.16.4.8",
                "100.64.0.5",
                "198.51.100.7",
            ]
        );

        // IPv4-mapped IPv6 bound listener address is also extracted cleanly.
        let mapped = select_lan_ipv4_candidates(
            &[IpAddr::V6(Ipv4Addr::new(192, 168, 1, 77).to_ipv6_mapped())],
            &[],
            &[],
        );
        assert_eq!(mapped, vec!["192.168.1.77"]);
    }

    #[test]
    fn detect_lan_ipv4_candidates_returns_only_usable_non_loopback_ipv4() {
        let detected = detect_lan_ipv4_candidates(&[IpAddr::V4(Ipv4Addr::LOCALHOST)]);
        for ip_str in &detected {
            let ip: Ipv4Addr = ip_str
                .parse()
                .expect("detected LAN candidate must be a valid IPv4 address");
            assert!(
                is_usable_lan_ipv4(ip),
                "detected LAN candidate {ip} must be a usable non-loopback IPv4"
            );
        }
    }
}
