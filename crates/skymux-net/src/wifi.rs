//! Keeping a Wi-Fi radio from dozing off.
//!
//! A phone or laptop turns its Wi-Fi radio off between packets, some after only 40 ms without one.
//! The access point then holds what arrives until the radio looks again, which it does about every
//! 102 ms. Sending any packet turns the radio on.

use std::io;
use std::net::{IpAddr, SocketAddr, UdpSocket};

/// The discard port. Nothing gets that far.
const NUDGE_PORT: u16 = 9;

/// Turns the radio on by sending one empty packet that the first router drops, so it never uses the
/// link behind that router.
#[derive(Debug)]
pub struct RadioNudge {
    socket: UdpSocket,
    towards: SocketAddr,
}

impl RadioNudge {
    /// For the network that a connection from `local` to `peer` uses. `None` if that is not Wi-Fi.
    pub fn new(local: IpAddr, peer: IpAddr) -> io::Result<Option<Self>> {
        // On the device itself, or without a router, there is nobody to drop it.
        if peer.is_loopback() || !is_wifi(&interface_of(local)?) {
            return Ok(None);
        }
        let socket = UdpSocket::bind((local, 0))?;
        socket.set_nonblocking(true)?;
        match local {
            IpAddr::V4(_) => socket.set_ttl(1)?,
            IpAddr::V6(_) => socket2::SockRef::from(&socket).set_unicast_hops_v6(1)?,
        }
        let towards = SocketAddr::new(peer, NUDGE_PORT);
        Ok(Some(Self { socket, towards }))
    }

    /// For tests: goes to the discard port of this device.
    #[doc(hidden)]
    pub fn to_nobody() -> Self {
        let socket = UdpSocket::bind("127.0.0.1:0").expect("loopback works");
        let towards = SocketAddr::from(([127, 0, 0, 1], NUDGE_PORT));
        Self { socket, towards }
    }

    pub fn send(&self) -> io::Result<()> {
        self.socket.send_to(&[], self.towards).map(drop)
    }
}

/// The name of the interface that has the address `local`.
#[cfg(unix)]
fn interface_of(local: IpAddr) -> io::Result<String> {
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `list` receives a list that is freed below.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut found = Err(io::ErrorKind::NotFound.into());
    let mut next = list;
    // SAFETY: every entry and what it points to stays valid until the list is freed.
    while let Some(entry) = unsafe { next.as_ref() } {
        next = entry.ifa_next;
        // SAFETY: as above, and the address is either null or as long as its family says.
        if unsafe { address(entry.ifa_addr) } == Some(local) {
            // SAFETY: as above. Names end in a zero byte.
            let name = unsafe { std::ffi::CStr::from_ptr(entry.ifa_name) };
            found = Ok(name.to_string_lossy().into_owned());
            break;
        }
    }
    // SAFETY: comes from `getifaddrs`, and nothing borrowed from it is left.
    unsafe { libc::freeifaddrs(list) };
    found
}

/// # Safety
///
/// `addr` must be null or point to a socket address of the size its family has.
#[cfg(unix)]
unsafe fn address(addr: *const libc::sockaddr) -> Option<IpAddr> {
    // SAFETY: the caller promises a valid address or null. It may be less aligned than the types
    // that it is read as.
    unsafe {
        if addr.is_null() {
            return None;
        }
        match i32::from(std::ptr::addr_of!((*addr).sa_family).read_unaligned()) {
            libc::AF_INET => {
                let v4 = addr.cast::<libc::sockaddr_in>().read_unaligned();
                Some(IpAddr::V4(u32::from_be(v4.sin_addr.s_addr).into()))
            }
            libc::AF_INET6 => {
                let v6 = addr.cast::<libc::sockaddr_in6>().read_unaligned();
                Some(IpAddr::V6(v6.sin6_addr.s6_addr.into()))
            }
            _ => None,
        }
    }
}

#[cfg(not(unix))]
fn interface_of(_: IpAddr) -> io::Result<String> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Linux and Android name their Wi-Fi interfaces `wlan0`, `wlp3s0` and the like.
#[cfg(not(target_vendor = "apple"))]
fn is_wifi(interface: &str) -> bool {
    interface.starts_with("wl")
}

#[cfg(target_os = "ios")]
fn is_wifi(interface: &str) -> bool {
    interface == "en0"
}

/// Macs name Wi-Fi and Ethernet alike, so this asks what kind of cable or radio it is.
#[cfg(target_os = "macos")]
fn is_wifi(interface: &str) -> bool {
    use std::os::fd::AsRawFd;

    /// `struct ifmediareq` in `net/if.h`, which is packed to 4 bytes.
    #[repr(C, packed(4))]
    struct MediaRequest {
        name: [u8; 16],
        current: libc::c_int,
        mask: libc::c_int,
        status: libc::c_int,
        active: libc::c_int,
        count: libc::c_int,
        list: *mut libc::c_int,
    }
    /// `_IOWR('i', 56, struct ifmediareq)`
    const SIOCGIFMEDIA: libc::c_ulong = 0xc02c_6938;
    const IFM_IEEE80211: libc::c_int = 0x80;
    const _: () = assert!(std::mem::size_of::<MediaRequest>() == 0x2c);

    let mut request = MediaRequest {
        name: [0; 16],
        current: 0,
        mask: 0,
        status: 0,
        active: 0,
        count: 0,
        list: std::ptr::null_mut(),
    };
    // The last byte stays zero.
    if interface.len() >= request.name.len() {
        return false;
    }
    request.name[..interface.len()].copy_from_slice(interface.as_bytes());
    let Ok(socket) = UdpSocket::bind("127.0.0.1:0") else {
        return false;
    };
    // SAFETY: the request is a valid `struct ifmediareq`, and with a count of zero the kernel
    // writes nothing outside it.
    let failed = unsafe { libc::ioctl(socket.as_raw_fd(), SIOCGIFMEDIA, &mut request) } != 0;
    !failed && request.current & IFM_IEEE80211 != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn finds_the_interface_by_its_address() {
        let name = interface_of("127.0.0.1".parse().unwrap()).unwrap();
        assert!(name.starts_with("lo"), "{name}");
        assert!(!is_wifi(&name));
        assert!(interface_of("192.0.2.1".parse().unwrap()).is_err());
    }

    #[test]
    fn a_relay_on_this_device_needs_no_radio() {
        let here = "127.0.0.1".parse().unwrap();
        assert!(RadioNudge::new(here, here).unwrap().is_none());
    }
}
