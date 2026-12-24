//! Packet-level satellite link between two network namespaces (Linux, root only).
//!
//! [`crate::geo_sim`] relays bytes between two local TCP connections, so the kernels at both ends
//! see a zero-latency path and TCP windows, slow start, loss recovery and congestion control never
//! come into play. This link instead carries raw IP packets between two TUN devices, which makes
//! the carriers' own TCP connections experience the delay, the bottleneck and the loss.

use anyhow::{ensure, Context, Result};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Write};
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const CLIENT_IP: Ipv4Addr = Ipv4Addr::new(10, 77, 0, 1);
pub const RELAY_IP: Ipv4Addr = Ipv4Addr::new(10, 77, 0, 2);
const MTU: libc::c_int = 1500;

#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct PacketProfile {
    pub name: &'static str,
    pub rtt_ms: u64,
    pub down_mbps: f64,
    pub up_mbps: f64,
    /// Independent per-packet loss in each direction, 0.0 to 1.0.
    pub loss: f64,
    /// Extra downlink limit on each TCP connection, as some cabin networks impose.
    pub per_flow_mbps: Option<f64>,
}

impl PacketProfile {
    /// Bottleneck buffer: one bandwidth-delay product, and room for at least 64 packets.
    fn queue_bytes(&self, mbps: f64) -> f64 {
        (mbps * 125.0 * self.rtt_ms as f64).max(64.0 * f64::from(MTU))
    }
}

#[derive(Default)]
struct Flows {
    /// Payload bytes seen per client port on connections to the relay.
    bytes: HashMap<u16, u64>,
    blackholed: HashSet<u16>,
}

struct Shared {
    relay_port: u16,
    stop: AtomicBool,
    flows: Mutex<Flows>,
    dropped: AtomicU64,
}

/// A network namespace that threads can join.
#[derive(Clone)]
pub struct Namespace(Arc<File>);

impl Namespace {
    /// Move the calling thread into this namespace.
    pub fn enter(&self) -> Result<()> {
        // SAFETY: the descriptor refers to a network namespace and stays open for the call.
        check(unsafe { libc::setns(self.0.as_raw_fd(), libc::CLONE_NEWNET) }).context("setns")
    }
}

pub struct PacketLink {
    pub client_ns: Namespace,
    pub relay_ns: Namespace,
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl PacketLink {
    pub fn start(profile: PacketProfile, relay_port: u16) -> Result<Self> {
        let (client_ns, client_tun) = create_namespace(CLIENT_IP)?;
        let (relay_ns, relay_tun) = create_namespace(RELAY_IP)?;
        let shared = Arc::new(Shared {
            relay_port,
            stop: AtomicBool::new(false),
            flows: Mutex::default(),
            dropped: AtomicU64::new(0),
        });
        let mut threads = Vec::new();
        for (from, to, mbps, up, seed) in [
            (&client_tun, &relay_tun, profile.up_mbps, true, 42),
            (&relay_tun, &client_tun, profile.down_mbps, false, 43),
        ] {
            let (tx, rx) = mpsc::channel();
            let shaper = Shaper {
                rate: mbps * 125_000.0,
                queue_bytes: profile.queue_bytes(mbps),
                one_way: Duration::from_millis(profile.rtt_ms) / 2,
                loss: profile.loss,
                rng: seed,
                next_free: Instant::now(),
            };
            let per_flow = profile.per_flow_mbps.filter(|_| !up).map(|mbps| Shaper {
                rate: mbps * 125_000.0,
                queue_bytes: profile.queue_bytes(mbps),
                one_way: Duration::ZERO,
                loss: 0.0,
                ..shaper.clone()
            });
            let reader = from.try_clone()?;
            let mut writer = to.try_clone()?;
            let sh = shared.clone();
            threads.push(std::thread::spawn(move || {
                shape(reader, &tx, shaper, per_flow, up, &sh);
            }));
            threads.push(std::thread::spawn(move || {
                for (deliver_at, packet) in rx {
                    let packet: Vec<u8> = packet;
                    std::thread::sleep(Instant::saturating_duration_since(
                        &deliver_at,
                        Instant::now(),
                    ));
                    // The device rejects packets once its namespace is gone.
                    let _ = writer.write_all(&packet);
                }
            }));
        }
        Ok(Self {
            client_ns,
            relay_ns,
            shared,
            threads,
        })
    }

    /// Silently drop all further packets of the `count` busiest connections to the relay.
    pub fn blackhole_busiest(&self, count: usize) -> usize {
        let mut flows = lock(&self.shared.flows);
        let mut live: Vec<(u64, u16)> = flows
            .bytes
            .iter()
            .filter(|(port, _)| !flows.blackholed.contains(port))
            .map(|(port, bytes)| (*bytes, *port))
            .collect();
        live.sort_unstable_by(|a, b| b.cmp(a));
        live.truncate(count);
        flows.blackholed.extend(live.iter().map(|(_, port)| *port));
        live.len()
    }

    /// Start a new observation window for [`Self::blackhole_busiest`].
    pub fn reset_flow_bytes(&self) {
        lock(&self.shared.flows).bytes.clear();
    }

    /// Packets lost to random loss or a full bottleneck queue.
    pub fn dropped_packets(&self) -> u64 {
        self.shared.dropped.load(Ordering::Relaxed)
    }
}

impl Drop for PacketLink {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

fn lock(m: &Mutex<Flows>) -> std::sync::MutexGuard<'_, Flows> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone)]
struct Shaper {
    /// Bytes per second.
    rate: f64,
    queue_bytes: f64,
    one_way: Duration,
    loss: f64,
    rng: u64,
    next_free: Instant,
}

impl Shaper {
    /// Delivery time for a packet that arrives at `now`, or `None` if the link drops it.
    fn admit(&mut self, len: usize, now: Instant) -> Option<Instant> {
        let backlog = self.next_free.saturating_duration_since(now).as_secs_f64() * self.rate;
        if backlog + len as f64 > self.queue_bytes {
            return None;
        }
        self.next_free = self.next_free.max(now) + Duration::from_secs_f64(len as f64 / self.rate);
        // Lost packets have already used up their share of the bottleneck.
        (self.next_unit() >= self.loss).then_some(self.next_free + self.one_way)
    }

    /// SplitMix64, scaled to `0.0..1.0`.
    fn next_unit(&mut self) -> f64 {
        self.rng = self.rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        (z >> 11) as f64 / (1u64 << 53) as f64
    }
}

fn shape(
    mut tun: File,
    out: &mpsc::Sender<(Instant, Vec<u8>)>,
    mut shaper: Shaper,
    per_flow: Option<Shaper>,
    up: bool,
    shared: &Shared,
) {
    let mut buf = vec![0u8; 65_536];
    let mut flow_shapers: HashMap<(u16, u16), Shaper> = HashMap::new();
    while !shared.stop.load(Ordering::Relaxed) {
        if !wait_readable(&tun, 100) {
            continue;
        }
        let Ok(n) = tun.read(&mut buf) else { continue };
        let packet = &buf[..n];
        let now = Instant::now();
        let mut at_bottleneck = Some(now);
        if let Some((src, dst)) = tcp_ports(packet) {
            let (client_port, server_port) = if up { (src, dst) } else { (dst, src) };
            if server_port == shared.relay_port {
                let mut flows = lock(&shared.flows);
                if flows.blackholed.contains(&client_port) {
                    continue;
                }
                *flows.bytes.entry(client_port).or_default() += n as u64;
            }
            if let Some(limit) = &per_flow {
                at_bottleneck = flow_shapers
                    .entry((src, dst))
                    .or_insert_with(|| limit.clone())
                    .admit(n, now);
            }
        }
        match at_bottleneck.and_then(|at| shaper.admit(n, at)) {
            Some(at) => {
                if out.send((at, packet.to_vec())).is_err() {
                    return;
                }
            }
            None => {
                shared.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// Source and destination port of an IPv4 TCP packet.
fn tcp_ports(p: &[u8]) -> Option<(u16, u16)> {
    let header = usize::from(p.first()? & 0x0f) * 4;
    if p[0] >> 4 != 4 || *p.get(9)? != libc::IPPROTO_TCP as u8 {
        return None;
    }
    let ports = p.get(header..header + 4)?;
    Some((
        u16::from_be_bytes([ports[0], ports[1]]),
        u16::from_be_bytes([ports[2], ports[3]]),
    ))
}

pub fn wait_readable(f: &File, timeout_ms: libc::c_int) -> bool {
    let mut pfd = libc::pollfd {
        fd: f.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `pfd` is one valid pollfd that outlives the call.
    unsafe { libc::poll(&mut pfd, 1, timeout_ms) == 1 }
}

fn check(rc: libc::c_int) -> Result<()> {
    ensure!(rc >= 0, std::io::Error::last_os_error());
    Ok(())
}

/// Create a namespace holding loopback and one TUN device with address `ip`/24.
pub fn create_namespace(ip: Ipv4Addr) -> Result<(Namespace, File)> {
    // Namespaces belong to threads, so build this one on a thread that exits afterwards.
    std::thread::spawn(move || {
        // SAFETY: affects only the calling thread, which owns no sockets yet.
        check(unsafe { libc::unshare(libc::CLONE_NEWNET) })
            .context("creating a network namespace needs root")?;
        let ns = File::open("/proc/thread-self/ns/net")?;
        let tun = open_tun("sat0", ip)?;
        Ok((Namespace(Arc::new(ns)), tun))
    })
    .join()
    .map_err(|_| anyhow::anyhow!("namespace setup panicked"))?
}

/// Create a TUN device with address `ip`/24 in the calling thread's namespace, and switch it and
/// loopback on. The device goes away with the last copy of the file.
pub fn open_tun(name: &str, ip: Ipv4Addr) -> Result<File> {
    let tun = File::options()
        .read(true)
        .write(true)
        .open("/dev/net/tun")
        .context("open /dev/net/tun")?;
    let mut req = interface(name);
    req.ifr_ifru.ifru_flags = (libc::IFF_TUN | libc::IFF_NO_PI) as libc::c_short;
    ioctl(&tun, libc::TUNSETIFF as _, &mut req)?;

    // SAFETY: plain socket creation; the result is checked before use.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    check(fd)?;
    // SAFETY: `fd` is a fresh descriptor that nothing else owns.
    let ctl = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    for (request, addr) in [
        (libc::SIOCSIFADDR, ip),
        (libc::SIOCSIFNETMASK, Ipv4Addr::new(255, 255, 255, 0)),
    ] {
        let mut req = interface(name);
        req.ifr_ifru.ifru_addr = sockaddr(addr);
        ioctl(&ctl, request as _, &mut req)?;
    }
    let mut req = interface(name);
    req.ifr_ifru.ifru_mtu = MTU;
    ioctl(&ctl, libc::SIOCSIFMTU as _, &mut req)?;
    for name in ["lo", name] {
        let mut req = interface(name);
        req.ifr_ifru.ifru_flags = (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_short;
        ioctl(&ctl, libc::SIOCSIFFLAGS as _, &mut req)?;
    }
    Ok(tun)
}

/// Send everything without a route of its own through `gateway`, in the calling thread's namespace.
pub fn add_default_route(gateway: Ipv4Addr) -> Result<()> {
    // SAFETY: all-zero bytes are a valid `rtentry`.
    let mut route: libc::rtentry = unsafe { std::mem::zeroed() };
    route.rt_dst = sockaddr(Ipv4Addr::UNSPECIFIED);
    route.rt_genmask = sockaddr(Ipv4Addr::UNSPECIFIED);
    route.rt_gateway = sockaddr(gateway);
    route.rt_flags = libc::RTF_UP | libc::RTF_GATEWAY;
    let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    // SAFETY: the request reads one `rtentry`, which outlives the call.
    check(unsafe { libc::ioctl(socket.as_raw_fd(), libc::SIOCADDRT as _, &raw const route) })
        .context("add a default route")
}

fn interface(name: &str) -> libc::ifreq {
    // SAFETY: all-zero bytes are a valid `ifreq`.
    let mut req: libc::ifreq = unsafe { std::mem::zeroed() };
    for (dst, src) in req.ifr_name.iter_mut().zip(name.bytes()) {
        *dst = src as libc::c_char;
    }
    req
}

fn sockaddr(ip: Ipv4Addr) -> libc::sockaddr {
    let mut data = [0 as libc::c_char; 14];
    for (dst, src) in data[2..6].iter_mut().zip(ip.octets()) {
        *dst = src as libc::c_char;
    }
    libc::sockaddr {
        sa_family: libc::AF_INET as libc::sa_family_t,
        sa_data: data,
    }
}

fn ioctl(f: &File, request: libc::Ioctl, req: &mut libc::ifreq) -> Result<()> {
    // SAFETY: every request used here reads or writes at most one `ifreq`.
    check(unsafe { libc::ioctl(f.as_raw_fd(), request, req as *mut libc::ifreq) })
        .with_context(|| format!("network ioctl {request:#x}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shaper(rate: f64, queue_bytes: f64, loss: f64) -> (Shaper, Instant) {
        let now = Instant::now();
        let s = Shaper {
            rate,
            queue_bytes,
            one_way: Duration::from_millis(300),
            loss,
            rng: 42,
            next_free: now,
        };
        (s, now)
    }

    #[test]
    fn shaper_serializes_packets_at_the_link_rate_then_adds_delay() {
        let (mut s, now) = shaper(1000.0, 10_000.0, 0.0);
        let ms = |at: Option<Instant>| (at.unwrap() - now).as_millis();
        assert_eq!(ms(s.admit(100, now)), 400);
        assert_eq!(ms(s.admit(100, now)), 500);
        // An idle link does not save up credit.
        assert_eq!(ms(s.admit(100, now + Duration::from_secs(1))), 1400);
    }

    #[test]
    fn shaper_drops_when_the_queue_is_full() {
        let (mut s, now) = shaper(1000.0, 250.0, 0.0);
        assert!(s.admit(100, now).is_some());
        assert!(s.admit(100, now).is_some());
        assert!(s.admit(100, now).is_none());
        assert!(s.admit(100, now + Duration::from_millis(100)).is_some());
    }

    #[test]
    fn shaper_loses_the_requested_share_of_packets() {
        let (mut s, now) = shaper(1e9, 1e9, 0.01);
        let lost = (0..100_000).filter(|_| s.admit(1, now).is_none()).count();
        assert!((800..1200).contains(&lost), "lost {lost} of 100000");
    }

    #[test]
    fn tcp_ports_reads_past_ip_options_and_ignores_other_protocols() {
        let mut p = vec![0u8; 44];
        p[0] = 0x46;
        p[9] = 6;
        p[24..28].copy_from_slice(&[0x20, 0xfc, 0x01, 0xbb]);
        assert_eq!(tcp_ports(&p), Some((8444, 443)));
        p[9] = 17;
        assert_eq!(tcp_ports(&p), None);
        assert_eq!(tcp_ports(&[]), None);
    }
}
