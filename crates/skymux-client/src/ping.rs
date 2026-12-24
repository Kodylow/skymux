//! Ping packets, sent through sockets that Android, macOS and most Linux systems allow without
//! special rights.

use socket2::{Domain, Protocol, Socket, Type};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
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

const TIME_EXCEEDED: u8 = 11;

/// Finds the first router by sending a packet that may not go further, and seeing who drops it.
/// `towards` is any address on the internet. Nothing reaches it.
pub(crate) async fn first_router(towards: Ipv4Addr) -> io::Result<IpAddr> {
    let socket = socket()?;
    socket.set_ttl(1)?;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    linux::report_errors(&socket)?;
    socket
        .send_to(&request([0; 8], 0), SocketAddr::from((towards, 0)))
        .await?;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    return linux::who_dropped_it(&socket).await;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    loop {
        let mut buf = [0u8; 1500];
        let (n, from) = socket.recv_from(&mut buf).await?;
        if icmp(&buf[..n]).and_then(<[u8]>::first) == Some(&TIME_EXCEEDED) {
            return Ok(from.ip());
        }
    }
}

/// Linux keeps such answers apart from ordinary ones, in the socket's error queue.
#[cfg(any(target_os = "linux", target_os = "android"))]
mod linux {
    use crate::ping::TIME_EXCEEDED;
    use std::io;
    use std::mem::{size_of, zeroed};
    use std::net::IpAddr;
    use std::os::fd::{AsRawFd, RawFd};
    use tokio::io::Interest;
    use tokio::net::UdpSocket;

    pub(super) fn report_errors(socket: &UdpSocket) -> io::Result<()> {
        let on: libc::c_int = 1;
        // SAFETY: passes one int by pointer and its size.
        let rc = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::IPPROTO_IP,
                libc::IP_RECVERR,
                (&raw const on).cast(),
                size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub(super) async fn who_dropped_it(socket: &UdpSocket) -> io::Result<IpAddr> {
        socket
            .async_io(Interest::ERROR, || read_error(socket.as_raw_fd()))
            .await
    }

    /// The error, and right after it the address of whoever reported it.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Report {
        error: libc::sock_extended_err,
        from: libc::sockaddr_in,
    }

    // The length is 32 bits wide with musl.
    #[allow(clippy::unnecessary_cast)]
    fn read_error(fd: RawFd) -> io::Result<IpAddr> {
        let mut control = [0u64; 32];
        // SAFETY: all zeros is a valid, empty message.
        let mut message: libc::msghdr = unsafe { zeroed() };
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = std::mem::size_of_val(&control) as _;
        // SAFETY: the message points to `control`, which is as long as it says.
        if unsafe { libc::recvmsg(fd, &mut message, libc::MSG_ERRQUEUE) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the kernel filled in the message, and the CMSG functions stay within it.
        let mut next = unsafe { libc::CMSG_FIRSTHDR(&message) };
        // SAFETY: as above.
        while let Some(header) = unsafe { next.as_ref() } {
            // SAFETY: as above.
            let needed = unsafe { libc::CMSG_LEN(size_of::<Report>() as u32) } as usize;
            if (header.cmsg_level, header.cmsg_type) == (libc::IPPROTO_IP, libc::IP_RECVERR)
                && header.cmsg_len as usize >= needed
            {
                // SAFETY: the length was checked, and any bytes make a valid `Report`.
                let report = unsafe { libc::CMSG_DATA(header).cast::<Report>().read_unaligned() };
                if report.error.ee_origin == libc::SO_EE_ORIGIN_ICMP
                    && report.error.ee_type == TIME_EXCEEDED
                {
                    let from = u32::from_be(report.from.sin_addr.s_addr);
                    return Ok(IpAddr::V4(from.into()));
                }
            }
            // SAFETY: as above.
            next = unsafe { libc::CMSG_NXTHDR(&message, header) };
        }
        // Some other error. The next one may be the one.
        Err(io::ErrorKind::WouldBlock.into())
    }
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
