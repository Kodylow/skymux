use serde::{Deserialize, Serialize};
use std::io;
use std::net::SocketAddr;
use tokio::net::{TcpSocket, TcpStream};

/// How large the packets of a connection may get.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketSize {
    /// What this device's network allows.
    Full,
    /// Small enough for every network that carries IPv6. Some networks drop larger packets without
    /// saying so, and a connection with full packets then opens but never delivers a page.
    Small,
}

/// The largest segment that fits a 1280-byte IPv6 packet.
const SMALL_SEGMENT: u32 = 1220;

/// Connects to `addr`. macOS and iOS don't let a program choose the packet size.
pub async fn connect(addr: SocketAddr, packets: PacketSize) -> io::Result<TcpStream> {
    new_socket(addr, packets)?.connect(addr).await
}

/// Connects to `addr`, which may send only `receive` bytes ahead of what is read. Use
/// [`set_receive_buffer`] to allow more. Less than what the other end was told while connecting would
/// make the kernel throw data away, so that is too late for a small size.
pub async fn connect_holding_back(addr: SocketAddr, receive: usize) -> io::Result<TcpStream> {
    let socket = new_socket(addr, PacketSize::Full)?;
    // The lock would also limit the window for good, so it is on only once connected.
    #[cfg(target_os = "linux")]
    if lock_receive_buffer(&socket, false) {
        let _ = socket.set_recv_buffer_size(receive as u32);
        lock_receive_buffer(&socket, false);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = receive;
    socket.connect(addr).await
}

pub(crate) fn new_socket(addr: SocketAddr, packets: PacketSize) -> io::Result<TcpSocket> {
    let socket = if addr.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    // Both ends learn the size while connecting, so setting it later would do nothing.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if packets == PacketSize::Small {
        socket2::SockRef::from(&socket).set_mss(SMALL_SEGMENT)?;
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let _ = (packets, SMALL_SEGMENT);
    Ok(socket)
}

/// Socket tuning report: honestly reports what the OS kernel actually accepted.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SocketTuneReport {
    pub nodelay: bool,
    pub keepalive: bool,
    pub congestion_control: String,
}

pub fn tune_tcp_stream(stream: &TcpStream) -> SocketTuneReport {
    let nodelay = stream.set_nodelay(true).is_ok();
    let sock_ref = socket2::SockRef::from(stream);
    let keepalive = sock_ref.set_keepalive(true).is_ok();
    // Linux grows both buffers with the connection's needs, up to several megabytes. Asking for a
    // size turns that off and is capped at 208 KiB on a stock kernel, far too little for a 600 ms
    // link.
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = sock_ref.set_recv_buffer_size(2 * 1024 * 1024);
        let _ = sock_ref.set_send_buffer_size(2 * 1024 * 1024);
    }

    // While little is on the way, repeat it at a steady pace rather than wait twice as long each time,
    // so that a small request arrives soon after the link was gone. Linux stops that after 6 repeats.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let _ = sock_ref.set_thin_linear_timeouts(true);

    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let fd = stream.as_raw_fd();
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
    }
    #[cfg(target_os = "linux")]
    let congestion_control = select_bbr(std::os::fd::AsRawFd::as_raw_fd(stream));
    #[cfg(not(target_os = "linux"))]
    let congestion_control = "os-default".to_string();

    SocketTuneReport {
        nodelay,
        keepalive,
        congestion_control,
    }
}

/// Ask for BBR and return the algorithm the kernel is actually using, which stays the host's
/// default when BBR is not loaded or not allowed.
#[cfg(target_os = "linux")]
fn select_bbr(fd: std::os::fd::RawFd) -> String {
    let bbr = b"bbr\0";
    let mut buf = [0u8; 32];
    let mut len = buf.len() as u32;
    // SAFETY: both pointers are to live buffers of the lengths passed.
    let rc = unsafe {
        let _ = setsockopt_raw(
            fd,
            IPPROTO_TCP,
            TCP_CONGESTION,
            bbr.as_ptr().cast(),
            bbr.len() as u32,
        );
        getsockopt_raw(
            fd,
            IPPROTO_TCP,
            TCP_CONGESTION,
            buf.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return "os-default".to_string();
    }
    let nul = buf.iter().position(|&b| b == 0).unwrap_or(len as usize);
    String::from_utf8_lossy(&buf[..nul]).to_string()
}

/// Which congestion control connections on this host use.
#[derive(Debug, Clone, Serialize)]
pub struct HostCongestionControl {
    /// Connections SkyMux accepts itself, which ask for BBR.
    pub skymux: String,
    /// Everything else, including a reverse proxy on the same host that faces the client.
    pub host_default: String,
}

impl HostCongestionControl {
    pub fn detect() -> Self {
        let unknown = || "unknown".to_string();
        #[cfg(target_os = "linux")]
        let skymux = tokio::net::TcpSocket::new_v4()
            .map(|socket| {
                use std::os::fd::AsRawFd;
                select_bbr(socket.as_raw_fd())
            })
            .unwrap_or_else(|_| unknown());
        #[cfg(not(target_os = "linux"))]
        let skymux = unknown();
        Self {
            skymux,
            host_default: std::fs::read_to_string("/proc/sys/net/ipv4/tcp_congestion_control")
                .map(|name| name.trim().to_string())
                .unwrap_or_else(|_| unknown()),
        }
    }
}

#[cfg(target_os = "linux")]
type LibcCInt = i32;
#[cfg(target_os = "linux")]
const IPPROTO_TCP: i32 = 6;
#[cfg(target_os = "linux")]
const TCP_CONGESTION: i32 = 13;
#[cfg(target_os = "linux")]
const TCP_NOTSENT_LOWAT: i32 = 25;
#[cfg(target_os = "linux")]
const MAX_UNSENT_BYTES: LibcCInt = 16 * 1024;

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
    pub(crate) fn getsockopt_raw(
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

impl SendQueue {
    /// Whether a packet as large as this connection allows has arrived on it. `None` where the
    /// platform does not report it.
    pub fn got_large_packet(&self) -> Option<bool> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            use std::os::fd::AsRawFd;
            // Offsets of `tcpi_snd_mss` and `tcpi_rcv_mss` in the kernel's `struct tcp_info`.
            const SND_MSS: usize = 16;
            const RCV_MSS: usize = 20;
            /// The two ends may use different header options.
            const OPTIONS: u32 = 40;
            let mut info = [0u8; RCV_MSS + 4];
            let mut len = info.len() as libc::socklen_t;
            // SAFETY: the descriptor is open for as long as `self`, and the kernel writes at most
            // `len` bytes to a buffer of that size.
            let rc = unsafe {
                libc::getsockopt(
                    self.0.as_raw_fd(),
                    libc::IPPROTO_TCP,
                    libc::TCP_INFO,
                    info.as_mut_ptr().cast(),
                    &mut len,
                )
            };
            let at = |at: usize| u32::from_ne_bytes(std::array::from_fn(|i| info[at + i]));
            // The largest segment we may send follows from what the other end announced, and so
            // does the largest it sends.
            let is_full = at(RCV_MSS) + OPTIONS >= at(SND_MSS);
            (rc == 0 && len as usize == info.len()).then_some(is_full)
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        None
    }
}

/// How much a connection may receive before the program reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiveBuffer {
    Bytes(usize),
    /// The kernel grows it with the connection's speed.
    Automatic,
}

/// Returns false, and leaves the connection as it was, where the kernel can't switch back to
/// [`ReceiveBuffer::Automatic`]. Linux can since 5.16.
pub fn set_receive_buffer(stream: &TcpStream, wanted: ReceiveBuffer) -> bool {
    #[cfg(target_os = "linux")]
    {
        match wanted {
            ReceiveBuffer::Automatic => lock_receive_buffer(stream, false),
            ReceiveBuffer::Bytes(size) => {
                // The kernel quietly caps the size at its own limit, 208 KiB unless changed. Let it
                // decide then, because a fast link would need more.
                let socket = socket2::SockRef::from(stream);
                let set = lock_receive_buffer(stream, true)
                    && socket.set_recv_buffer_size(size).is_ok()
                    && socket.recv_buffer_size().is_ok_and(|got| got >= size)
                    && unclamp(stream);
                set || lock_receive_buffer(stream, false)
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (stream, wanted);
        false
    }
}

/// Whether the kernel leaves the size of the buffer alone. Returns false where it can't be told to.
#[cfg(target_os = "linux")]
fn lock_receive_buffer(socket: &impl std::os::fd::AsRawFd, locked: bool) -> bool {
    let value = if locked { SOCK_RCVBUF_LOCK } else { 0 };
    // SAFETY: the descriptor is open while `socket` is borrowed, and the option reads one int.
    let rc = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            SO_BUF_LOCK,
            (&raw const value).cast(),
            std::mem::size_of_val(&value) as libc::socklen_t,
        )
    };
    rc == 0
}

/// The kernel remembers the largest window its first buffer allowed. Without this, a larger buffer
/// changes nothing.
#[cfg(target_os = "linux")]
fn unclamp(stream: &TcpStream) -> bool {
    use std::os::fd::AsRawFd;
    let most: libc::c_int = 1 << 30;
    // SAFETY: the descriptor is open while `stream` is borrowed, and the option reads one int.
    let rc = unsafe {
        libc::setsockopt(
            stream.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_WINDOW_CLAMP,
            (&raw const most).cast(),
            std::mem::size_of_val(&most) as libc::socklen_t,
        )
    };
    rc == 0
}

#[cfg(target_os = "linux")]
const SO_BUF_LOCK: libc::c_int = 72;
#[cfg(target_os = "linux")]
const SOCK_RCVBUF_LOCK: libc::c_int = 2;

/// What the kernel has counted on one TCP connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TcpCounters {
    pub bytes_sent: u64,
    /// Sent again because an acknowledgement did not come.
    pub bytes_resent: u64,
    /// Segments with data that arrived.
    pub segments_received: u32,
    /// Of those, how many came after a gap. None at all means nothing was lost on the way here.
    pub segments_after_gap: u32,
}

/// The start of the kernel's `struct tcp_info`, which only ever grows at the end, and how much of it
/// this kernel filled in.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn tcp_info(stream: &TcpStream) -> Option<([u8; 256], usize)> {
    use std::os::fd::AsRawFd;
    let mut info = [0u8; 256];
    let mut len = info.len() as libc::socklen_t;
    // SAFETY: the descriptor is open while `stream` is borrowed, and the kernel writes at most `len`
    // bytes to a buffer of that size.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_INFO,
            info.as_mut_ptr().cast(),
            &mut len,
        )
    };
    (rc == 0).then_some((info, len as usize))
}

/// The shortest round trip the kernel saw on a connection. `None` where the platform does not report
/// it.
pub fn min_round_trip(stream: &TcpStream) -> Option<std::time::Duration> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        const MIN_RTT: usize = 148;
        let (info, len) = tcp_info(stream)?;
        let micros = u32::from_ne_bytes(std::array::from_fn(|i| info[MIN_RTT + i]));
        (len >= MIN_RTT + 4 && micros != u32::MAX)
            .then(|| std::time::Duration::from_micros(micros.into()))
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = stream;
        None
    }
}

/// `None` where the platform does not report them.
pub fn tcp_counters(stream: &TcpStream) -> Option<TcpCounters> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        const DATA_SEGS_IN: usize = 152;
        const BYTES_SENT: usize = 200;
        const BYTES_RETRANS: usize = 208;
        const RCV_OOOPACK: usize = 224;
        let (info, len) = tcp_info(stream)?;
        // Kernels before 5.4 return less.
        if len < RCV_OOOPACK + 4 {
            return None;
        }
        let u32_at = |at: usize| u32::from_ne_bytes(std::array::from_fn(|i| info[at + i]));
        let u64_at = |at: usize| u64::from_ne_bytes(std::array::from_fn(|i| info[at + i]));
        Some(TcpCounters {
            bytes_sent: u64_at(BYTES_SENT),
            bytes_resent: u64_at(BYTES_RETRANS),
            segments_received: u32_at(DATA_SEGS_IN),
            segments_after_gap: u32_at(RCV_OOOPACK),
        })
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = stream;
        None
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_other_end_keeps_to_small_packets() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        for (packets, is_small) in [(PacketSize::Small, true), (PacketSize::Full, false)] {
            let _client = connect(addr, packets).await.unwrap();
            let (server, _) = listener.accept().await.unwrap();
            let largest = socket2::SockRef::from(&server).mss().unwrap();
            assert_eq!(largest <= 1220, is_small, "{largest}");
        }
    }
}
