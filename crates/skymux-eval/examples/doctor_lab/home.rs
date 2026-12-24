//! The network between a device and the internet: Wi-Fi, a router, the line behind it and the way to
//! each server. Packets pass through all of it one by one, so delays and losses add up the way they
//! do in a real home.

use crate::link::{wait_readable, Rng};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, OwnedFd};
use std::time::{Duration, Instant};

pub const DEVICE: Ipv4Addr = Ipv4Addr::new(192, 168, 7, 2);
pub const ROUTER: Ipv4Addr = Ipv4Addr::new(192, 168, 7, 1);

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Wifi {
    pub mbps: f64,
    /// Average wait for a free channel before each burst.
    pub wait_ms: f64,
    pub loss: f64,
    pub queue_ms: f64,
    /// How often nothing gets through for a while, and for how long.
    pub pause_every_ms: f64,
    pub pause_ms: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Line {
    pub down_mbps: f64,
    pub up_mbps: f64,
    pub one_way_ms: f64,
    pub loss: f64,
    pub down_queue_ms: f64,
    pub up_queue_ms: f64,
    /// Other people's transfers, as a number of connections.
    pub others_down: u32,
    pub others_up: u32,
    /// Most speed for each connection.
    pub each_mbps: Option<f64>,
    /// Larger packets vanish.
    pub max_packet: Option<usize>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Router {
    pub ignores_ping: bool,
    pub ignores_knocks: bool,
    /// Average time the router takes to get round to answering a ping.
    pub ping_ms: f64,
}

/// Extra one-way delay and loss to one address.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Detour {
    pub to: Ipv4Addr,
    pub one_way_ms: f64,
    pub loss: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Home {
    pub wifi: Wifi,
    pub router: Router,
    pub line: Line,
    pub detours: Vec<Detour>,
    pub seed: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum At {
    RouterFromDevice,
    ProviderFromRouter,
    Ground,
    ProviderFromGround,
    /// Past the limit on each connection, in front of the shared queue.
    Shaped,
    RouterFromProvider,
    Device,
    /// Time for other people's connections to send.
    Others(bool),
}

/// A sender with a queue in front of it.
struct Pipe {
    bytes_per_second: f64,
    free_at: Instant,
    max_wait: Duration,
}

impl Pipe {
    fn new(mbps: f64, queue_ms: f64) -> Self {
        Self {
            bytes_per_second: mbps * 1e6 / 8.0,
            free_at: Instant::now(),
            // Room for a few packets, or a slow line could send none at all.
            max_wait: millis(queue_ms).max(Duration::from_secs_f64(12_000.0 * 8.0 / (mbps * 1e6))),
        }
    }

    /// When a packet has left, or `None` if the queue is full.
    fn send(&mut self, now: Instant, bytes: usize, extra: Duration) -> Option<Instant> {
        let start = self.free_at.max(now);
        if start - now > self.max_wait {
            return None;
        }
        self.free_at =
            start + extra + Duration::from_secs_f64(bytes as f64 / self.bytes_per_second);
        Some(self.free_at)
    }
}

/// Other people's connections, which speed up until the queue overflows and then slow down.
struct Others {
    connections: f64,
    window: f64,
    owed: f64,
    last_cut: Instant,
}

const OTHERS_STEP: Duration = Duration::from_millis(4);
const PACKET: f64 = 1500.0;

/// When a packet gets where. The number keeps packets of the same moment in order.
type Event = (Instant, u64, At, Vec<u8>);

struct World {
    home: Home,
    rng: Rng,
    events: BinaryHeap<Reverse<Event>>,
    count: u64,
    wifi: [Pipe; 2],
    burst: [f64; 2],
    line: [Pipe; 2],
    others: [Others; 2],
    flows: HashMap<Vec<u8>, Instant>,
    next_pause: (Instant, Instant),
    notices: (f64, Instant),
}

pub fn start(home: Home, device: OwnedFd, ground: OwnedFd) {
    std::thread::spawn(move || World::new(home).run(&device, &ground));
}

impl World {
    fn new(home: Home) -> Self {
        let now = Instant::now();
        let others = |connections: u32| Others {
            connections: f64::from(connections),
            window: 20.0 * PACKET,
            owed: 0.0,
            last_cut: now,
        };
        let mut world = Self {
            rng: Rng::new(home.seed),
            events: BinaryHeap::new(),
            count: 0,
            wifi: [0, 1].map(|_| Pipe::new(home.wifi.mbps, home.wifi.queue_ms)),
            burst: [0.0; 2],
            line: [
                Pipe::new(home.line.up_mbps, home.line.up_queue_ms),
                Pipe::new(home.line.down_mbps, home.line.down_queue_ms),
            ],
            others: [others(home.line.others_up), others(home.line.others_down)],
            flows: HashMap::new(),
            next_pause: (now, now),
            notices: (6.0, now),
            home,
        };
        for down in [false, true] {
            if world.others[usize::from(down)].connections > 0.0 {
                world.at(now, At::Others(down), Vec::new());
            }
        }
        world
    }

    fn at(&mut self, when: Instant, place: At, packet: Vec<u8>) {
        self.count += 1;
        self.events.push(Reverse((when, self.count, place, packet)));
    }

    fn run(mut self, device: &OwnedFd, ground: &OwnedFd) {
        // One thread serves both ends, so watch them through one descriptor.
        // SAFETY: epoll_create1 takes no pointers.
        let both = unsafe { libc::epoll_create1(0) };
        for fd in [device.as_raw_fd(), ground.as_raw_fd()] {
            let mut event = libc::epoll_event {
                events: libc::EPOLLIN as u32,
                u64: 0,
            };
            // SAFETY: `event` is live for the call.
            unsafe { libc::epoll_ctl(both, libc::EPOLL_CTL_ADD, fd, &raw mut event) };
        }
        loop {
            wait_readable(both, self.events.peek().map(|Reverse((when, ..))| *when));
            for (fd, down) in [(device.as_raw_fd(), false), (ground.as_raw_fd(), true)] {
                let mut buf = [0u8; 2048];
                for _ in 0..64 {
                    // SAFETY: the buffer is valid for its length.
                    let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
                    let Ok(n @ 20..) = usize::try_from(n) else {
                        break;
                    };
                    let packet = buf[..n].to_vec();
                    if down {
                        self.leave_ground(packet);
                    } else {
                        self.over_wifi(packet, false, Instant::now());
                    }
                }
            }
            while self
                .events
                .peek()
                .is_some_and(|Reverse((when, ..))| *when <= Instant::now())
            {
                let Some(Reverse((when, _, place, packet))) = self.events.pop() else {
                    break;
                };
                match place {
                    At::Device => write(device, &packet),
                    At::Ground => write(ground, &packet),
                    At::RouterFromDevice => self.router(packet, when),
                    At::RouterFromProvider => self.over_wifi(packet, true, when),
                    At::ProviderFromRouter => self.reach_ground(packet, when),
                    At::ProviderFromGround => self.shape(packet, when),
                    At::Shaped => self.over_line(packet, true, when),
                    At::Others(down) => self.others(down, when),
                }
            }
        }
    }

    fn lost(&mut self, chance: f64) -> bool {
        self.rng.next_f64() < chance
    }

    fn some_wait(&mut self, average_ms: f64) -> Duration {
        millis(-average_ms * (1.0 - self.rng.next_f64()).ln())
    }

    fn over_wifi(&mut self, packet: Vec<u8>, down: bool, now: Instant) {
        const BURST: f64 = 48_000.0;
        let wifi = self.home.wifi.clone();
        let i = usize::from(down);
        let start = self.wifi[i].free_at.max(now);
        let mut extra = Duration::ZERO;
        if self.wifi[i].free_at <= now || self.burst[i] > BURST {
            self.burst[i] = 0.0;
            extra = self.some_wait(wifi.wait_ms);
        }
        self.burst[i] += packet.len() as f64;
        if wifi.pause_ms > 0.0 {
            while start >= self.next_pause.1 {
                let gap = millis(wifi.pause_every_ms * (0.8 + 0.4 * self.rng.next_f64()));
                let from = self.next_pause.1 + gap;
                self.next_pause = (from, from + millis(wifi.pause_ms));
            }
            if start >= self.next_pause.0 {
                extra += self.next_pause.1 - start;
            }
        }
        let Some(when) = self.wifi[i].send(now, packet.len(), extra) else {
            return;
        };
        if !self.lost(wifi.loss) {
            let place = if down {
                At::Device
            } else {
                At::RouterFromDevice
            };
            self.at(when + Duration::from_micros(400), place, packet);
        }
    }

    fn router(&mut self, packet: Vec<u8>, now: Instant) {
        // Devices also send IPv6 greetings, which nobody here answers.
        if packet[0] >> 4 != 4 {
            return;
        }
        let is_ping = packet[9] == 1 && packet.len() >= 28 && packet[20] == 8;
        if packet[16..20] == ROUTER.octets() && packet[9] == 1 {
            if is_ping && !self.home.router.ignores_ping {
                let when = now + self.some_wait(self.home.router.ping_ms);
                self.at(when, At::RouterFromProvider, ping_answer(packet));
            }
            return;
        }
        const SYN: u8 = 2;
        let is_knock = packet[9] == 6 && packet.len() >= 40 && packet[33] == SYN;
        if packet[16..20] == ROUTER.octets() && is_knock {
            if !self.home.router.ignores_knocks {
                self.at(now, At::RouterFromProvider, refusal(&packet));
            }
            return;
        }
        if packet[8] <= 1 {
            // Linux routers allow each device six notices at once and then one a second.
            let (left, since) = self.notices;
            let left = (left + (now - since).as_secs_f64()).min(6.0);
            self.notices = (left, now);
            if left >= 1.0 {
                self.notices.0 -= 1.0;
                self.at(now, At::RouterFromProvider, too_far(&packet));
            }
            return;
        }
        self.over_line(packet, false, now);
    }

    /// Holds back each connection's packets to its own share of the speed.
    fn shape(&mut self, packet: Vec<u8>, now: Instant) {
        const TCP: u8 = 6;
        let Some(mbps) = self.home.line.each_mbps.filter(|_| packet[9] == TCP) else {
            return self.over_line(packet, true, now);
        };
        let flow = [&packet[12..16], &packet[20..24]].concat();
        let free = self.flows.entry(flow).or_insert(now);
        let start = (*free).max(now);
        if start - now <= millis(250.0) {
            *free = start + Duration::from_secs_f64(packet.len() as f64 * 8.0 / (mbps * 1e6));
            let when = *free;
            self.at(when, At::Shaped, packet);
        }
    }

    fn over_line(&mut self, packet: Vec<u8>, down: bool, now: Instant) {
        let line = &self.home.line;
        if line.max_packet.is_some_and(|max| packet.len() > max) {
            return;
        }
        let (one_way, loss) = (line.one_way_ms, line.loss);
        let Some(when) = self.line[usize::from(down)].send(now, packet.len(), Duration::ZERO)
        else {
            return;
        };
        if !self.lost(loss) {
            let place = if down {
                At::RouterFromProvider
            } else {
                At::ProviderFromRouter
            };
            self.at(when + millis(one_way), place, packet);
        }
    }

    fn detour(&self, address: &[u8]) -> (Duration, f64) {
        self.home
            .detours
            .iter()
            .find(|d| d.to.octets() == address)
            .map_or((Duration::ZERO, 0.0), |d| (millis(d.one_way_ms), d.loss))
    }

    fn reach_ground(&mut self, packet: Vec<u8>, now: Instant) {
        let (delay, loss) = self.detour(&packet[16..20]);
        if !self.lost(loss) {
            self.at(now + delay, At::Ground, packet);
        }
    }

    fn leave_ground(&mut self, packet: Vec<u8>) {
        let (delay, loss) = self.detour(&packet[12..16]);
        if !self.lost(loss) {
            self.at(Instant::now() + delay, At::ProviderFromGround, packet);
        }
    }

    fn others(&mut self, down: bool, now: Instant) {
        let i = usize::from(down);
        let waiting = self.line[i].free_at.saturating_duration_since(now);
        let round_trip = millis(self.home.line.one_way_ms * 2.0 + 15.0) + waiting;
        let steps = OTHERS_STEP.as_secs_f64() / round_trip.as_secs_f64();
        let others = &mut self.others[i];
        others.owed += others.window * steps;
        let mut full = false;
        while others.owed >= PACKET {
            others.owed -= PACKET;
            full |= self.line[i]
                .send(now, PACKET as usize, Duration::ZERO)
                .is_none();
        }
        if full && now - others.last_cut > round_trip {
            others.last_cut = now;
            others.window *= 1.0 - 0.3 / others.connections;
        } else {
            others.window += others.connections * PACKET * steps;
        }
        self.at(now + OTHERS_STEP, At::Others(down), Vec::new());
    }
}

fn millis(ms: f64) -> Duration {
    Duration::from_secs_f64(ms.max(0.0) / 1000.0)
}

fn write(to: &OwnedFd, packet: &[u8]) {
    // SAFETY: the buffer is valid for its length. A full receive queue drops the packet, like any
    // other interface.
    unsafe { libc::write(to.as_raw_fd(), packet.as_ptr().cast(), packet.len()) };
}

fn checksum(bytes: &[u8]) -> [u8; 2] {
    let mut sum: u32 = bytes
        .chunks(2)
        .map(|pair| u32::from(u16::from_be_bytes([pair[0], *pair.get(1).unwrap_or(&0)])))
        .sum();
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    (!(sum as u16)).to_be_bytes()
}

fn ping_answer(mut packet: Vec<u8>) -> Vec<u8> {
    let (from, to) = (packet[12..16].to_vec(), packet[16..20].to_vec());
    packet[12..16].copy_from_slice(&to);
    packet[16..20].copy_from_slice(&from);
    packet[20] = 0;
    packet[22..24].fill(0);
    let sum = checksum(&packet[20..]);
    packet[22..24].copy_from_slice(&sum);
    packet
}

/// The answer of a closed TCP port.
fn refusal(knock: &[u8]) -> Vec<u8> {
    let mut packet = vec![0x45, 0, 0, 40, 0, 0, 0, 0, 64, 6, 0, 0];
    packet.extend(ROUTER.octets());
    packet.extend(DEVICE.octets());
    let sum = checksum(&packet);
    packet[10..12].copy_from_slice(&sum);
    let number = u32::from_be_bytes([knock[24], knock[25], knock[26], knock[27]]);
    let tcp = [
        &knock[22..24],
        &knock[20..22],
        &[0; 4],
        &number.wrapping_add(1).to_be_bytes(),
        // Reset and acknowledge.
        &[0x50, 0x14, 0, 0, 0, 0, 0, 0],
    ]
    .concat();
    let sum = checksum(&[&packet[12..20], &[0, 6, 0, 20], &tcp].concat());
    packet.extend(tcp);
    packet[36..38].copy_from_slice(&sum);
    packet
}

/// The router's notice that `packet` may go no further.
fn too_far(packet: &[u8]) -> Vec<u8> {
    let quoted = &packet[..packet.len().min(28)];
    let len = (28 + quoted.len()) as u16;
    let mut notice = vec![0x45, 0, 0, 0, 0, 0, 0, 0, 64, 1, 0, 0];
    notice[2..4].copy_from_slice(&len.to_be_bytes());
    notice.extend(ROUTER.octets());
    notice.extend(DEVICE.octets());
    let sum = checksum(&notice);
    notice[10..12].copy_from_slice(&sum);
    notice.extend([11, 0, 0, 0, 0, 0, 0, 0]);
    notice.extend(quoted);
    let sum = checksum(&notice[20..]);
    notice[22..24].copy_from_slice(&sum);
    notice
}
