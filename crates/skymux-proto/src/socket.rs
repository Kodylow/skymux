use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;

/// Socket tuning report: honestly reports what the OS kernel actually accepted.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SocketTuneReport {
    pub nodelay: bool,
    pub keepalive: bool,
    pub congestion_control: String,
    pub mss_applied: bool,
}

pub fn tune_tcp_stream(stream: &TcpStream, mss: Option<u32>) -> SocketTuneReport {
    let nodelay = stream.set_nodelay(true).is_ok();
    let sock_ref = socket2::SockRef::from(stream);
    let keepalive = sock_ref.set_keepalive(true).is_ok();
    let _ = sock_ref.set_recv_buffer_size(2 * 1024 * 1024);
    let _ = sock_ref.set_send_buffer_size(2 * 1024 * 1024);

    let mut congestion_control = "os-default".to_string();
    let mut mss_applied = false;

    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let fd = stream.as_raw_fd();
        if let Some(m) = mss {
            let val = m as LibcCInt;
            unsafe {
                let rc =
                    setsockopt_raw(fd, IPPROTO_TCP, TCP_MAXSEG, &val as *const _ as *const _, 4);
                mss_applied = rc == 0;
            }
        }
        // Keep unsent data in our own queues, where urgent frames can still overtake bulk ones.
        unsafe {
            let _ = setsockopt_raw(
                fd,
                IPPROTO_TCP,
                TCP_NOTSENT_LOWAT,
                &MAX_UNSENT_BYTES as *const _ as *const _,
                4,
            );
        }
        // Try BBR; then query what the kernel actually selected.
        let bbr = b"bbr\0";
        unsafe {
            let _ = setsockopt_raw(
                fd,
                IPPROTO_TCP,
                TCP_CONGESTION,
                bbr.as_ptr() as *const _,
                bbr.len() as u32,
            );
            let mut buf = [0u8; 32];
            let mut len: u32 = buf.len() as u32;
            if getsockopt_raw(
                fd,
                IPPROTO_TCP,
                TCP_CONGESTION,
                buf.as_mut_ptr() as *mut _,
                &mut len,
            ) == 0
            {
                let nul = buf.iter().position(|&b| b == 0).unwrap_or(len as usize);
                congestion_control = String::from_utf8_lossy(&buf[..nul]).to_string();
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    let _ = mss;

    SocketTuneReport {
        nodelay,
        keepalive,
        congestion_control,
        mss_applied,
    }
}

#[cfg(target_os = "linux")]
type LibcCInt = i32;
#[cfg(target_os = "linux")]
const IPPROTO_TCP: i32 = 6;
#[cfg(target_os = "linux")]
const TCP_MAXSEG: i32 = 2;
#[cfg(target_os = "linux")]
const TCP_CONGESTION: i32 = 13;
#[cfg(target_os = "linux")]
const TCP_NOTSENT_LOWAT: i32 = 25;
#[cfg(target_os = "linux")]
const MAX_UNSENT_BYTES: LibcCInt = 128 * 1024;

#[cfg(target_os = "linux")]
extern "C" {
    #[link_name = "setsockopt"]
    fn setsockopt_raw(
        socket: i32,
        level: i32,
        name: i32,
        value: *const std::ffi::c_void,
        option_len: u32,
    ) -> i32;
    #[link_name = "getsockopt"]
    fn getsockopt_raw(
        socket: i32,
        level: i32,
        name: i32,
        value: *mut std::ffi::c_void,
        option_len: *mut u32,
    ) -> i32;
}

/// Reads how much written data a TCP connection still has unacknowledged, which shows
/// that the other end is alive even while a bulk upload keeps everything else waiting.
/// Holds a duplicate of the socket, so the connection stays open until this is dropped.
pub struct SendQueue(socket2::Socket);

impl SendQueue {
    pub fn of(stream: &TcpStream) -> std::io::Result<Self> {
        Ok(Self(socket2::SockRef::from(stream).try_clone()?))
    }

    /// `None` where the platform does not report it.
    pub fn unacked_bytes(&self) -> Option<u64> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            use std::os::fd::AsRawFd;
            let mut queued: libc::c_int = 0;
            // SAFETY: the descriptor is open for as long as `self`, and SIOCOUTQ (which
            // Linux defines as TIOCOUTQ) writes one int through the pointer.
            let rc = unsafe { libc::ioctl(self.0.as_raw_fd(), libc::TIOCOUTQ as _, &mut queued) };
            (rc == 0).then(|| queued.max(0) as u64)
        }
        #[cfg(target_vendor = "apple")]
        {
            use std::os::fd::AsRawFd;
            let mut queued: libc::c_int = 0;
            let mut len = std::mem::size_of_val(&queued) as libc::socklen_t;
            // SAFETY: the descriptor is open for as long as `self`, and SO_NWRITE writes
            // one int, whose size is passed in `len`.
            let rc = unsafe {
                libc::getsockopt(
                    self.0.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_NWRITE,
                    (&raw mut queued).cast(),
                    &mut len,
                )
            };
            (rc == 0).then(|| queued.max(0) as u64)
        }
        #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
        None
    }
}
