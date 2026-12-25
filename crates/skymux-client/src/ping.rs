//! Ping packets, sent through sockets that Android, macOS and most Linux systems allow without
//! special rights.

use socket2::{Domain, Protocol, Socket, Type};
use std::io;
use tokio::net::UdpSocket;

pub(crate) fn socket() -> io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::ICMPV4))?;
    socket.set_nonblocking(true)?;
    UdpSocket::from_std(socket.into())
}

pub(crate) fn request(run_id: [u8; 8], seq: u32) -> Vec<u8> {
    let mut packet = [
        &[8, 0, 0, 0, 0, 0][..],
        &(seq as u16).to_be_bytes(),
        &run_id,
        &seq.to_be_bytes(),
    ]
    .concat();
    let sum = packet
        .chunks(2)
        .map(|pair| u32::from(u16::from_be_bytes([pair[0], pair[1]])))
        .sum::<u32>();
    let folded = (sum & 0xffff) + (sum >> 16);
    let checksum = !((folded & 0xffff) + (folded >> 16)) as u16;
    packet[2..4].copy_from_slice(&checksum.to_be_bytes());
    packet
}

/// macOS hands over the IP header too.
fn icmp(received: &[u8]) -> Option<&[u8]> {
    let first = *received.first()?;
    let header = if first >> 4 == 4 {
        usize::from(first & 0x0f) * 4
    } else {
        0
    };
    received.get(header..)
}

/// The number of the packet that `received` answers, if it is one of ours.
pub(crate) fn reply(run_id: [u8; 8], received: &[u8]) -> Option<u32> {
    let icmp = icmp(received)?;
    let ours = *icmp.first()? == 0 && icmp.get(8..16)? == run_id;
    ours.then_some(u32::from_be_bytes(icmp.get(16..20)?.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_replies_with_and_without_an_ip_header() {
        let mut answer = request([7; 8], 300);
        answer[0] = 0;
        assert_eq!(reply([7; 8], &answer), Some(300));
        let with_header = [&[0x45; 1][..], &[0; 19], &answer].concat();
        assert_eq!(reply([7; 8], &with_header), Some(300));
        assert_eq!(reply([8; 8], &answer), None);
        assert_eq!(reply([7; 8], &answer[..12]), None);
        assert_eq!(reply([7; 8], &[]), None);
    }
}
