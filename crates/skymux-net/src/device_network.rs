//! Ties connections to one of the device's networks instead of the one everything else uses.

use std::io;
use std::net::SocketAddr;

use tokio::net::{TcpSocket, TcpStream};

/// One of the networks this device is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceNetwork {
    /// By the name of its interface, such as `en7`.
    Interface(String),
    /// By its handle, from `Network.getNetworkHandle()`.
    #[cfg(target_os = "android")]
    Android(u64),
}

impl DeviceNetwork {
    /// Connects to `addr` over this network only. Fails if the network is gone.
    pub async fn connect(&self, addr: SocketAddr) -> io::Result<TcpStream> {
        let socket = if addr.is_ipv4() {
            TcpSocket::new_v4()?
        } else {
            TcpSocket::new_v6()?
        };
        self.bind(&socket, addr)?;
        socket.connect(addr).await
    }

    /// Looks up `target`, a `host:port`, the way this network answers.
    pub async fn lookup(&self, target: &str) -> io::Result<Vec<SocketAddr>> {
        #[cfg(target_os = "android")]
        if let Self::Android(handle) = *self {
            let target = target.to_string();
            return tokio::task::spawn_blocking(move || android::lookup(handle, &target)).await?;
        }
        // The name servers of the main network know public names just as well.
        Ok(tokio::net::lookup_host(target).await?.collect())
    }

    fn bind(&self, socket: &TcpSocket, addr: SocketAddr) -> io::Result<()> {
        match self {
            Self::Interface(name) => bind_to_interface(socket, name, addr),
            #[cfg(target_os = "android")]
            Self::Android(handle) => {
                use std::os::fd::AsRawFd;
                android::bind(*handle, socket.as_raw_fd())
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn bind_to_interface(socket: &TcpSocket, name: &str, _: SocketAddr) -> io::Result<()> {
    socket2::SockRef::from(socket).bind_device(Some(name.as_bytes()))
}

#[cfg(target_vendor = "apple")]
fn bind_to_interface(socket: &TcpSocket, name: &str, addr: SocketAddr) -> io::Result<()> {
    let name = std::ffi::CString::new(name)?;
    // SAFETY: `name` is a NUL-terminated string that outlives the call.
    let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
    let index = std::num::NonZeroU32::new(index).ok_or_else(io::Error::last_os_error)?;
    let socket = socket2::SockRef::from(socket);
    if addr.is_ipv4() {
        socket.bind_device_by_index_v4(Some(index))
    } else {
        socket.bind_device_by_index_v6(Some(index))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
fn bind_to_interface(_: &TcpSocket, _: &str, _: SocketAddr) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "using a second network is not supported on this system",
    ))
}

#[cfg(target_os = "android")]
mod android {
    use std::ffi::{c_char, c_int, CString};
    use std::io;
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

    #[link(name = "android")]
    extern "C" {
        fn android_setsocknetwork(network: u64, fd: c_int) -> c_int;
        fn android_getaddrinfofornetwork(
            network: u64,
            node: *const c_char,
            service: *const c_char,
            hints: *const libc::addrinfo,
            res: *mut *mut libc::addrinfo,
        ) -> c_int;
    }

    pub(super) fn bind(network: u64, fd: c_int) -> io::Result<()> {
        // SAFETY: takes no pointers, and `fd` is open for as long as the caller holds its socket.
        match unsafe { android_setsocknetwork(network, fd) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }

    pub(super) fn lookup(network: u64, target: &str) -> io::Result<Vec<SocketAddr>> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "expected host:port");
        let (host, port) = target.rsplit_once(':').ok_or_else(invalid)?;
        let port: u16 = port.parse().map_err(|_| invalid())?;
        let host = CString::new(host.trim_start_matches('[').trim_end_matches(']'))?;
        // SAFETY: all zeros is a valid addrinfo that asks for nothing in particular.
        let mut hints: libc::addrinfo = unsafe { std::mem::zeroed() };
        hints.ai_socktype = libc::SOCK_STREAM;
        let mut found = std::ptr::null_mut();
        // SAFETY: `host` and `hints` outlive the call, no service is asked for, and `found` receives
        // a list that is freed below.
        let failed = unsafe {
            android_getaddrinfofornetwork(
                network,
                host.as_ptr(),
                std::ptr::null(),
                &hints,
                &mut found,
            )
        };
        if failed != 0 {
            return Err(io::Error::other("the second network cannot find the relay"));
        }
        let mut addrs = Vec::new();
        let mut next = found;
        // SAFETY: the list is valid until it is freed, ends with a null pointer, and `ai_family`
        // says which type each address has.
        unsafe {
            while let Some(entry) = next.as_ref() {
                match entry.ai_family {
                    libc::AF_INET => {
                        let a = &*entry.ai_addr.cast::<libc::sockaddr_in>();
                        let ip = Ipv4Addr::from(u32::from_be(a.sin_addr.s_addr));
                        addrs.push((ip, port).into());
                    }
                    libc::AF_INET6 => {
                        let a = &*entry.ai_addr.cast::<libc::sockaddr_in6>();
                        addrs.push((Ipv6Addr::from(a.sin6_addr.s6_addr), port).into());
                    }
                    _ => {}
                }
                next = entry.ai_next;
            }
            libc::freeaddrinfo(found);
        }
        Ok(addrs)
    }
}
