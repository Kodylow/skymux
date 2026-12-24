//! Sends small packets to the router and the internet at a steady pace, on a thread of its own so
//! that a busy download can't delay the clock.

use super::evidence::{Point, Track};
use crate::recorder::measure::round;
use crate::recorder::packets::{ping_reply, ping_request, random, stun_reply, stun_request};
use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use std::io::{self, Read};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const PACE: Duration = Duration::from_millis(40);
/// The router costs nothing to ask, and the Wi-Fi is where the most goes wrong.
const ROUTER_PACE: Duration = Duration::from_millis(20);
/// Routers send only about one "too far" notice a second to each device.
#[cfg(any(target_os = "linux", target_os = "android"))]
const NOTICE_PACE: Duration = Duration::from_millis(1000);
/// A knock opens a socket each time.
const KNOCK_PACE: Duration = Duration::from_millis(100);
/// Systems knock again by themselves after a second, so a later answer is to another packet.
const KNOCK_WAIT: Duration = Duration::from_millis(950);
/// How long to wait for the last answers.
const LAST_WAIT: Duration = Duration::from_millis(800);

/// Something that answers small packets.
#[derive(Debug, Clone, Copy)]
pub(super) enum Target {
    Ping(Point, Ipv4Addr),
    /// Asks to open a connection, and closes it at once. Even a refusal is an answer, so this works
    /// where pings are ignored.
    Knock(Point, Ipv4Addr),
    /// A STUN server, for networks that block pings.
    Stun(SocketAddr),
    /// The first router on the way to this address, which says so when a packet may go no further.
    /// Many routers that ignore pings still do.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    FirstRouterTo(Ipv4Addr),
}

struct Line {
    target: Target,
    /// One for all packets, or one for each knock that is still waiting.
    sockets: Vec<(u32, Socket)>,
    next: Instant,
    track: Track,
    sent: Vec<Instant>,
}

pub(super) struct Sampler {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<Vec<Track>>>,
}

impl Sampler {
    /// Times are counted from `epoch`. Targets that this device may not send to are left out.
    pub(super) fn start(targets: Vec<Target>, epoch: Instant) -> io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let thread = std::thread::Builder::new()
            .name("skymux-doctor".to_string())
            .spawn(move || run(targets, epoch, &stopping))?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }

    pub(super) async fn finish(mut self) -> Vec<Track> {
        self.stop.store(true, Ordering::Relaxed);
        let Some(thread) = self.thread.take() else {
            return Vec::new();
        };
        tokio::task::spawn_blocking(move || thread.join().unwrap_or_default())
            .await
            .unwrap_or_default()
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn run(targets: Vec<Target>, epoch: Instant, stop: &AtomicBool) -> Vec<Track> {
    let run_id = random::<8>();
    let count = targets.len().max(1) as u32;
    let mut lines: Vec<Line> = (0..)
        .zip(targets)
        .filter_map(|(i, target)| {
            let sockets = match target {
                Target::Knock(..) => Vec::new(),
                _ => vec![(0, open(target).ok()?)],
            };
            Some(Line {
                target,
                sockets,
                // Spread out, so our own packets never queue behind each other.
                next: Instant::now() + PACE * i / count,
                track: Track {
                    point: target.point(),
                    sent_ms: Vec::new(),
                    rtt_ms: Vec::new(),
                },
                sent: Vec::new(),
            })
        })
        .collect();
    let mut last_wait: Option<Instant> = None;
    loop {
        let now = Instant::now();
        if last_wait.is_none() && stop.load(Ordering::Relaxed) {
            last_wait = Some(now + LAST_WAIT);
        }
        let mut wake = now + PACE;
        match last_wait {
            Some(end) if now >= end => break,
            Some(end) => wake = wake.min(end),
            None => {
                for line in &mut lines {
                    if line.next <= now {
                        line.send(run_id, epoch);
                    }
                    wake = wake.min(line.next);
                }
            }
        }
        wait(&lines, wake.saturating_duration_since(Instant::now()));
        for line in &mut lines {
            line.receive(run_id);
        }
    }
    lines.into_iter().map(|line| line.track).collect()
}

impl Target {
    fn point(self) -> Point {
        match self {
            Self::Ping(point, _) | Self::Knock(point, _) => point,
            Self::Stun(_) => Point::Internet,
            #[cfg(any(target_os = "linux", target_os = "android"))]
            Self::FirstRouterTo(_) => Point::Router,
        }
    }

    fn pace(self) -> Duration {
        match self {
            #[cfg(any(target_os = "linux", target_os = "android"))]
            Self::FirstRouterTo(_) => NOTICE_PACE,
            Self::Ping(Point::Router, _) => ROUTER_PACE,
            Self::Knock(..) => KNOCK_PACE,
            _ => PACE,
        }
    }
}

fn open(target: Target) -> io::Result<Socket> {
    let socket = match target {
        Target::Ping(_, ip) => {
            let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::ICMPV4))?;
            socket.connect(&SockAddr::from(SocketAddrV4::new(ip, 0)))?;
            socket
        }
        Target::Knock(_, ip) => {
            const WEB: u16 = 80;
            let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
            socket.set_nonblocking(true)?;
            // "In progress" is the usual result here, not a failure.
            let _ = socket.connect(&SockAddr::from(SocketAddrV4::new(ip, WEB)));
            socket
        }
        Target::Stun(addr) => {
            let socket = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
            socket.connect(&addr.into())?;
            socket
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        Target::FirstRouterTo(_) => {
            let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
            socket.set_ttl(1)?;
            notices::turn_on(&socket)?;
            socket
        }
    };
    socket.set_nonblocking(true)?;
    Ok(socket)
}

impl Line {
    fn send(&mut self, run_id: [u8; 8], epoch: Instant) {
        let now = Instant::now();
        let seq = self.sent.len() as u32;
        self.next = (self.next + self.target.pace()).max(now);
        self.sent.push(now);
        let since = now.saturating_duration_since(epoch);
        self.track.sent_ms.push(precise_millis(since));
        self.track.rtt_ms.push(None);
        if let Target::Knock(..) = self.target {
            self.sockets.extend(open(self.target).map(|s| (seq, s)));
            return;
        }
        let Some((_, socket)) = self.sockets.first() else {
            return;
        };
        // A send that fails because the Wi-Fi dropped is a lost packet like any other.
        let _ = match self.target {
            Target::Stun(_) => socket.send(&stun_request(run_id, seq)),
            #[cfg(any(target_os = "linux", target_os = "android"))]
            Target::FirstRouterTo(ip) => {
                let to = SocketAddrV4::new(ip, notices::port(seq));
                socket.send_to(&[0; 8], &to.into())
            }
            _ => socket.send(&ping_request(run_id, seq)),
        };
    }

    fn receive(&mut self, run_id: [u8; 8]) {
        if let Target::Knock(..) = self.target {
            return self.hear_knocks();
        }
        let mut answers = Vec::new();
        let Some((_, socket)) = self.sockets.first() else {
            return;
        };
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if let Target::FirstRouterTo(_) = self.target {
            while let Some(port) = notices::next(socket) {
                let sent = 0..self.sent.len() as u32;
                answers.push(sent.rev().find(|seq| notices::port(*seq) == port));
            }
            answers.into_iter().for_each(|seq| self.answered(seq));
            return;
        }
        let mut buf = [0u8; 1500];
        loop {
            match (&*socket).read(&mut buf) {
                Ok(n) => answers.push(match self.target {
                    Target::Stun(_) => stun_reply(run_id, &buf[..n]),
                    _ => ping_reply(run_id, &buf[..n]),
                }),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                // A notice about an earlier packet, which reading it clears.
                Err(_) => {}
            }
        }
        answers.into_iter().for_each(|seq| self.answered(seq));
    }

    fn hear_knocks(&mut self) {
        let mut answers = Vec::new();
        let sent = &self.sent;
        self.sockets.retain(|(seq, socket)| {
            let is_refused = !matches!(socket.take_error(), Ok(None));
            if is_refused || socket.peer_addr().is_ok() {
                answers.push(Some(*seq));
                return false;
            }
            sent[*seq as usize].elapsed() < KNOCK_WAIT
        });
        answers.into_iter().for_each(|seq| self.answered(seq));
    }

    fn answered(&mut self, seq: Option<u32>) {
        let Some(seq) = seq.map(|s| s as usize) else {
            return;
        };
        if let (Some(sent), Some(slot)) = (self.sent.get(seq), self.track.rtt_ms.get_mut(seq)) {
            slot.get_or_insert(precise_millis(sent.elapsed()));
        }
    }
}

/// Round trips on good Wi-Fi are about a millisecond, so keep hundredths.
fn precise_millis(d: Duration) -> f64 {
    round(d.as_secs_f64() * 1000.0, 2)
}

/// Sleep until something arrives, or for `limit`.
#[cfg(unix)]
fn wait(lines: &[Line], limit: Duration) {
    use std::os::fd::AsRawFd;
    let mut polls: Vec<_> = lines
        .iter()
        .flat_map(|line| line.sockets.iter().map(|(_, socket)| (line.target, socket)))
        .map(|(target, socket)| libc::pollfd {
            fd: socket.as_raw_fd(),
            events: match target {
                Target::Knock(..) => libc::POLLOUT,
                _ => libc::POLLIN,
            },
            revents: 0,
        })
        .collect();
    // Round up, or the last part of a millisecond is spent spinning.
    let limit = limit.as_micros().div_ceil(1000) as libc::c_int;
    // SAFETY: the pointer and length describe `polls`, which outlives the call.
    unsafe { libc::poll(polls.as_mut_ptr(), polls.len() as libc::nfds_t, limit) };
}

#[cfg(not(unix))]
fn wait(_: &[Line], limit: Duration) {
    std::thread::sleep(limit.min(Duration::from_millis(1)));
}

/// "Too far" notices, which the kernel keeps in a queue beside the ordinary one.
#[cfg(any(target_os = "linux", target_os = "android"))]
mod notices {
    use socket2::Socket;
    use std::io;
    use std::mem::size_of_val;
    use std::os::fd::AsRawFd;

    /// The ports `traceroute` uses. One for each packet, because the notice repeats the port.
    const FIRST_PORT: u16 = 33434;
    const PORTS: u32 = 90;

    pub(super) fn port(seq: u32) -> u16 {
        FIRST_PORT + (seq % PORTS) as u16
    }

    pub(super) fn turn_on(socket: &Socket) -> io::Result<()> {
        let on: libc::c_int = 1;
        // SAFETY: the option takes one int, whose address and size are passed.
        let rc = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::IPPROTO_IP,
                libc::IP_RECVERR,
                (&raw const on).cast(),
                size_of_val(&on) as libc::socklen_t,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// The port that the packet behind the next notice was sent to.
    pub(super) fn next(socket: &Socket) -> Option<u16> {
        // SAFETY: both are plain data for which all zeroes is valid.
        let (mut to, mut msg): (libc::sockaddr_in, libc::msghdr) =
            unsafe { (std::mem::zeroed(), std::mem::zeroed()) };
        let mut data = [0u8; 64];
        let mut part = libc::iovec {
            iov_base: data.as_mut_ptr().cast(),
            iov_len: data.len(),
        };
        msg.msg_name = (&raw mut to).cast();
        msg.msg_namelen = size_of_val(&to) as libc::socklen_t;
        msg.msg_iov = &raw mut part;
        msg.msg_iovlen = 1;
        let flags = libc::MSG_ERRQUEUE | libc::MSG_DONTWAIT;
        // SAFETY: every pointer in `msg` is to a live local of the length given beside it.
        let n = unsafe { libc::recvmsg(socket.as_raw_fd(), &raw mut msg, flags) };
        (n >= 0).then(|| u16::from_be(to.sin_port))
    }
}
