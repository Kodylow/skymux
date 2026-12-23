//! Two network namespaces joined by a userspace link with delay, rate limit, queue and loss.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::mem::size_of;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

pub const CLIENT_IP: Ipv4Addr = Ipv4Addr::new(10, 90, 0, 1);
pub const RELAY_IP: Ipv4Addr = Ipv4Addr::new(10, 90, 0, 2);
const MTU: usize = 1500;
const IPPROTO_UDP: u8 = 17;

fn check(rc: i32) -> io::Result<i32> {
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(rc)
    }
}

/// A network namespace holding the calling thread, and the TUN device that connects it.
pub struct Namespace {
    pub tun: OwnedFd,
    pub runtime: tokio::runtime::Runtime,
}

impl Namespace {
    /// Move the calling thread into a new namespace whose TCP sockets use `tcp_cc`.
    ///
    /// The runtime is single-threaded because namespaces belong to threads.
    pub fn enter(ip: Ipv4Addr, tcp_cc: &str) -> Result<Self> {
        // SAFETY: unshare takes no pointers.
        check(unsafe { libc::unshare(libc::CLONE_NEWNET) }).context("unshare needs root")?;
        set_interface("lo", None)?;
        let tun = open_tun("sky0")?;
        set_interface("sky0", Some(ip))?;
        if tcp_cc != "bbr" {
            // SkyMux asks for BBR on every socket. Make that fail the way it does on a host
            // where BBR is not allowed for unprivileged processes.
            std::fs::write("/proc/sys/net/ipv4/tcp_congestion_control", tcp_cc)?;
            drop_net_admin()?;
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        Ok(Self { tun, runtime })
    }
}

fn interface_request(name: &str) -> libc::ifreq {
    // SAFETY: ifreq is plain data for which all zeroes is valid.
    let mut req: libc::ifreq = unsafe { std::mem::zeroed() };
    for (dst, src) in req.ifr_name.iter_mut().zip(name.bytes()) {
        *dst = src as libc::c_char;
    }
    req
}

fn open_tun(name: &str) -> Result<OwnedFd> {
    // SAFETY: the path is NUL-terminated, and the returned descriptor is owned here only.
    let fd = unsafe {
        let raw = check(libc::open(
            c"/dev/net/tun".as_ptr(),
            libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC,
        ))
        .context("open /dev/net/tun")?;
        OwnedFd::from_raw_fd(raw)
    };
    let mut req = interface_request(name);
    req.ifr_ifru.ifru_flags = (libc::IFF_TUN | libc::IFF_NO_PI) as libc::c_short;
    // SAFETY: TUNSETIFF reads and writes one ifreq.
    check(unsafe { libc::ioctl(fd.as_raw_fd(), libc::TUNSETIFF as _, &mut req) })
        .context("create TUN device")?;
    Ok(fd)
}

fn set_interface(name: &str, ip: Option<Ipv4Addr>) -> Result<()> {
    // SAFETY: each ioctl reads one ifreq, and the socket is closed on drop.
    unsafe {
        let sock = OwnedFd::from_raw_fd(check(libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0))?);
        if let Some(ip) = ip {
            for (request, addr) in [
                (libc::SIOCSIFADDR, ip),
                (libc::SIOCSIFNETMASK, Ipv4Addr::new(255, 255, 255, 0)),
            ] {
                let mut req = interface_request(name);
                let sin =
                    &mut req.ifr_ifru.ifru_addr as *mut libc::sockaddr as *mut libc::sockaddr_in;
                (*sin).sin_family = libc::AF_INET as libc::sa_family_t;
                (*sin).sin_addr.s_addr = u32::from(addr).to_be();
                check(libc::ioctl(sock.as_raw_fd(), request as _, &req)).context("set address")?;
            }
        }
        let mut req = interface_request(name);
        req.ifr_ifru.ifru_flags = (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_short;
        check(libc::ioctl(sock.as_raw_fd(), libc::SIOCSIFFLAGS as _, &req))
            .context("bring interface up")?;
    }
    Ok(())
}

/// Drop `CAP_NET_ADMIN` for the calling thread.
fn drop_net_admin() -> Result<()> {
    const CAP_NET_ADMIN: u32 = 12;
    const VERSION_3: u32 = 0x2008_0522;
    let header = [VERSION_3, 0];
    // Two (effective, permitted, inheritable) triples.
    let mut caps = [0u32; 6];
    // SAFETY: version 3 headers are two words and use six words of capability data.
    unsafe {
        check(libc::syscall(libc::SYS_capget, header.as_ptr(), caps.as_mut_ptr()) as i32)?;
        caps[0] &= !(1 << CAP_NET_ADMIN);
        caps[1] &= !(1 << CAP_NET_ADMIN);
        check(libc::syscall(libc::SYS_capset, header.as_ptr(), caps.as_ptr()) as i32)?;
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct LinkProfile {
    pub one_way: Duration,
    pub down_mbps: f64,
    pub up_mbps: f64,
    /// Independent drop probability per packet, applied in each direction.
    pub loss: f64,
    pub block_udp: bool,
    pub seed: u64,
}

/// Flows are identified by the client's port.
#[derive(Default)]
struct Flows {
    bytes: HashMap<u16, u64>,
    blackholed: HashSet<u16>,
}

pub struct Link {
    flows: Mutex<Flows>,
}

impl Link {
    pub fn start(client_tun: OwnedFd, relay_tun: OwnedFd, profile: LinkProfile) -> Arc<Self> {
        let link = Arc::new(Self {
            flows: Mutex::default(),
        });
        let (client_tun, relay_tun) = (Arc::new(client_tun), Arc::new(relay_tun));
        for downlink in [true, false] {
            let (from, to) = if downlink {
                (relay_tun.clone(), client_tun.clone())
            } else {
                (client_tun.clone(), relay_tun.clone())
            };
            let (link, profile) = (link.clone(), profile.clone());
            std::thread::spawn(move || {
                link.forward(from.as_raw_fd(), to.as_raw_fd(), &profile, downlink);
            });
        }
        link
    }

    /// Silently drop every later packet of the flow that has carried the most bytes.
    pub fn blackhole_busiest_flow(&self) {
        let mut flows = self.flows.lock().unwrap();
        if let Some((&port, _)) = flows.bytes.iter().max_by_key(|(_, &bytes)| bytes) {
            flows.blackholed.insert(port);
        }
    }

    fn admit(&self, packet: &[u8], profile: &LinkProfile, downlink: bool) -> bool {
        // TUN devices also emit IPv6 router solicitations.
        if packet[0] >> 4 != 4 {
            return false;
        }
        if profile.block_udp && packet[9] == IPPROTO_UDP {
            return false;
        }
        let ports = usize::from(packet[0] & 0x0f) * 4 + if downlink { 2 } else { 0 };
        let Some(&[hi, lo]) = packet.get(ports..ports + 2) else {
            return false;
        };
        let port = u16::from_be_bytes([hi, lo]);
        let mut flows = self.flows.lock().unwrap();
        *flows.bytes.entry(port).or_default() += packet.len() as u64;
        !flows.blackholed.contains(&port)
    }

    fn forward(&self, from: RawFd, to: RawFd, profile: &LinkProfile, downlink: bool) {
        let mbps = if downlink {
            profile.down_mbps
        } else {
            profile.up_mbps
        };
        // One round trip of buffering, as satellite modems commonly provision.
        let max_queue = profile.one_way * 2;
        let mut rng = Rng::new(profile.seed * 2 + u64::from(downlink));
        let mut in_flight: VecDeque<(Instant, Vec<u8>)> = VecDeque::new();
        let mut link_free_at = Instant::now();
        let mut buf = [0u8; MTU];
        loop {
            wait_readable(from, in_flight.front().map(|(due, _)| *due));
            let now = Instant::now();
            while in_flight.front().is_some_and(|(due, _)| *due <= now) {
                let (_, packet) = in_flight.pop_front().expect("checked above");
                // SAFETY: the buffer is valid for its length. A full receive queue drops the
                // packet, like any other interface.
                unsafe { libc::write(to, packet.as_ptr().cast(), packet.len()) };
            }
            loop {
                // SAFETY: the buffer is valid for its length.
                let n = unsafe { libc::read(from, buf.as_mut_ptr().cast(), buf.len()) };
                let Ok(n) = usize::try_from(n) else { break };
                let packet = &buf[..n];
                if n < 20 || !self.admit(packet, profile, downlink) {
                    continue;
                }
                let start = link_free_at.max(now);
                if start - now > max_queue {
                    continue;
                }
                link_free_at = start + Duration::from_secs_f64(n as f64 * 8.0 / (mbps * 1e6));
                // Lost packets still use airtime.
                if rng.next_f64() >= profile.loss {
                    in_flight.push_back((link_free_at + profile.one_way, packet.to_vec()));
                }
            }
        }
    }
}

fn wait_readable(fd: RawFd, until: Option<Instant>) {
    let mut poll = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let wait = until.map_or(Duration::from_secs(1), |due| {
        due.saturating_duration_since(Instant::now())
    });
    let timeout = libc::timespec {
        tv_sec: wait.as_secs() as libc::time_t,
        tv_nsec: libc::c_long::from(wait.subsec_nanos() as i32),
    };
    // SAFETY: one pollfd is passed, and both pointers outlive the call.
    unsafe { libc::ppoll(&mut poll, 1, &timeout, std::ptr::null()) };
}

/// SplitMix64, so runs with the same seed drop the same packets.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15))
    }

    fn next_f64(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64
    }
}

const _: () = assert!(size_of::<libc::sockaddr_in>() == size_of::<libc::sockaddr>());
