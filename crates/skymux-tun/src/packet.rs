//! Reading and writing IPv4 and UDP headers.

use std::net::{Ipv4Addr, SocketAddrV4};

pub(crate) const TCP: u8 = 6;
pub(crate) const UDP: u8 = 17;
const ICMP: u8 = 1;
const IP_HEADER: usize = 20;
const UDP_HEADER: usize = 8;

/// A whole IPv4 packet. Fragments are not reassembled: apps on this phone see the VPN's own
/// packet size, so only oversized UDP would need it.
pub(crate) struct Ipv4<'a> {
    pub(crate) protocol: u8,
    pub(crate) src: Ipv4Addr,
    pub(crate) dst: Ipv4Addr,
    pub(crate) payload: &'a [u8],
}

fn be16(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*bytes.get(at)?, *bytes.get(at + 1)?]))
}

impl<'a> Ipv4<'a> {
    pub(crate) fn parse(packet: &'a [u8]) -> Option<Self> {
        let head: &[u8; IP_HEADER] = packet.first_chunk()?;
        let header_len = usize::from(head[0] & 0x0f) * 4;
        let total_len = usize::from(be16(head, 2)?);
        let fragment = be16(head, 6)? & 0x3fff != 0;
        if head[0] >> 4 != 4 || header_len < IP_HEADER || fragment {
            return None;
        }
        Some(Self {
            protocol: head[9],
            src: Ipv4Addr::new(head[12], head[13], head[14], head[15]),
            dst: Ipv4Addr::new(head[16], head[17], head[18], head[19]),
            payload: packet.get(header_len..total_len)?,
        })
    }

    /// Source and destination of a TCP or UDP packet.
    pub(crate) fn endpoints(&self) -> Option<(SocketAddrV4, SocketAddrV4)> {
        Some((
            SocketAddrV4::new(self.src, be16(self.payload, 0)?),
            SocketAddrV4::new(self.dst, be16(self.payload, 2)?),
        ))
    }

    pub(crate) fn udp_data(&self) -> Option<&'a [u8]> {
        let len = usize::from(be16(self.payload, 4)?);
        self.payload.get(UDP_HEADER..len)
    }

    /// Whether this TCP packet asks for a new connection.
    pub(crate) fn opens_connection(&self) -> bool {
        const SYN: u8 = 0x02;
        const ACK: u8 = 0x10;
        self.payload
            .get(13)
            .is_some_and(|flags| flags & (SYN | ACK) == SYN)
    }
}

fn checksum(bytes: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    for pair in bytes.chunks(2) {
        sum += u32::from(u16::from_be_bytes([
            pair[0],
            pair.get(1).copied().unwrap_or(0),
        ]));
    }
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

fn ipv4_header(protocol: u8, src: Ipv4Addr, dst: Ipv4Addr, payload_len: usize) -> Option<Vec<u8>> {
    let total = u16::try_from(IP_HEADER + payload_len).ok()?;
    let mut packet = Vec::with_capacity(usize::from(total));
    packet.extend_from_slice(&[0x45, 0]);
    packet.extend_from_slice(&total.to_be_bytes());
    packet.extend_from_slice(&[0, 0, 0, 0, 64, protocol, 0, 0]);
    packet.extend_from_slice(&src.octets());
    packet.extend_from_slice(&dst.octets());
    let sum = checksum(&packet).to_be_bytes();
    packet[10..12].copy_from_slice(&sum);
    Some(packet)
}

/// `None` if `data` is too long for one packet.
pub(crate) fn udp(src: SocketAddrV4, dst: SocketAddrV4, data: &[u8]) -> Option<Vec<u8>> {
    let len = UDP_HEADER + data.len();
    let mut packet = ipv4_header(UDP, *src.ip(), *dst.ip(), len)?;
    packet.extend_from_slice(&src.port().to_be_bytes());
    packet.extend_from_slice(&dst.port().to_be_bytes());
    packet.extend_from_slice(&(len as u16).to_be_bytes());
    // Zero means "no checksum" in IPv4. The packet never leaves this phone.
    packet.extend_from_slice(&[0, 0]);
    packet.extend_from_slice(data);
    Some(packet)
}

/// ICMP "port unreachable" for `refused`, which makes the app's socket fail at once instead of
/// after a timeout.
pub(crate) fn port_unreachable(refused: &[u8]) -> Option<Vec<u8>> {
    let original = Ipv4::parse(refused)?;
    let header_len = usize::from(refused[0] & 0x0f) * 4;
    let quoted = &refused[..refused.len().min(header_len + 8)];
    let mut icmp = vec![3, 3, 0, 0, 0, 0, 0, 0];
    icmp.extend_from_slice(quoted);
    let sum = checksum(&icmp).to_be_bytes();
    icmp[2..4].copy_from_slice(&sum);
    let mut packet = ipv4_header(ICMP, original.dst, original.src, icmp.len())?;
    packet.extend_from_slice(&icmp);
    Some(packet)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_packets_are_refused_without_panicking() {
        let a = SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 1), 5000);
        let good = udp(a, a, b"hello").unwrap();
        for len in 0..good.len() {
            let cut = &good[..len];
            assert!(Ipv4::parse(cut).is_none(), "accepted {len} bytes");
            assert!(port_unreachable(cut).is_none());
        }
        for at in 0..28 {
            for value in 0..=255 {
                let mut bad = good.clone();
                bad[at] = value;
                if let Some(ip) = Ipv4::parse(&bad) {
                    let _ = (ip.endpoints(), ip.udp_data(), ip.opens_connection());
                    let _ = port_unreachable(&bad);
                }
            }
        }
    }
}
