//! Pings, on one raw socket. Servers that tell the time also show which way the delay is.

use crate::delay::Stamps;
use socket2::{Domain, Protocol, Socket, Type};
use std::io::{self, Read};
use std::mem::MaybeUninit;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const ECHO_REPLY: u8 = 0;
const ECHO: u8 = 8;
const TIMESTAMP: u8 = 13;
const TIMESTAMP_REPLY: u8 = 14;
const DAY_MS: i64 = 86_400_000;
/// Pings to remember the time of, enough for more than ten seconds.
const ASKED: usize = 256;
/// Every how many pings to ask a server for the time that hasn't told it so far.
const ASK_AGAIN: u32 = 40;
/// Unanswered pings after which a server no longer counts as telling the time.
const GIVE_UP: u32 = 40;

struct Server {
    address: Ipv4Addr,
    tells_time: AtomicBool,
    unanswered: AtomicU32,
    sent: AtomicU32,
}

pub struct Pinger {
    socket: Socket,
    secret: Secret,
    servers: Vec<Server>,
    /// When the latest pings asked for the time, in the milliseconds that were in them.
    asked: [AtomicU32; ASKED],
}

/// What an answer must repeat. Random, so that nobody who can't see the pings can answer them.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Secret {
    id: [u8; 2],
    echo: [u8; 8],
}

impl Secret {
    fn random() -> io::Result<Self> {
        let mut random = std::fs::File::open("/dev/urandom")?;
        let (mut id, mut echo) = ([0; 2], [0; 8]);
        random.read_exact(&mut id)?;
        random.read_exact(&mut echo)?;
        Ok(Self { id, echo })
    }
}

pub struct Answer {
    pub server: usize,
    pub seq: u16,
    pub at: Instant,
    pub stamps: Option<Stamps>,
}

impl Pinger {
    /// Pings through `interface` only. Without that, a guest at home could answer in a server's name.
    pub fn new(interface: &str, servers: &[Ipv4Addr]) -> io::Result<Self> {
        let server = |address: &Ipv4Addr| Server {
            address: *address,
            tells_time: AtomicBool::new(false),
            unanswered: AtomicU32::new(0),
            sent: AtomicU32::new(0),
        };
        let socket = Socket::new(Domain::IPV4, Type::RAW, Some(Protocol::ICMPV4))?;
        socket.bind_device(Some(interface.as_bytes()))?;
        Ok(Self {
            socket,
            secret: Secret::random()?,
            servers: servers.iter().map(server).collect(),
            asked: [const { AtomicU32::new(u32::MAX) }; ASKED],
        })
    }

    pub fn servers(&self) -> usize {
        self.servers.len()
    }

    pub fn send(&self, server: usize, seq: u16) {
        let s = &self.servers[server];
        if s.unanswered.fetch_add(1, Ordering::Relaxed) > GIVE_UP {
            s.tells_time.store(false, Ordering::Relaxed);
        }
        let ask = s
            .sent
            .fetch_add(1, Ordering::Relaxed)
            .is_multiple_of(ASK_AGAIN);
        let tells_time = s.tells_time.load(Ordering::Relaxed);
        let to = SocketAddrV4::new(s.address, 0).into();
        // A ping that can't be sent is as lost as any other.
        if tells_time || ask {
            let now = ms_of_day();
            self.asked[usize::from(seq) % ASKED].store(now, Ordering::Relaxed);
            let _ = self
                .socket
                .send_to(&time_request(self.secret, seq, now), &to);
        }
        if !tells_time {
            let _ = self.socket.send_to(&echo_request(self.secret, seq), &to);
        }
    }

    /// Notes when every answer arrives, on a thread of its own, so that slow work elsewhere doesn't
    /// look like a slow line.
    pub fn listen(self: &Arc<Self>) -> Receiver<Answer> {
        let (tell, answers) = channel();
        let pinger = self.clone();
        std::thread::spawn(move || loop {
            if let Some(answer) = pinger.receive() {
                if tell.send(answer).is_err() {
                    return;
                }
            }
        });
        answers
    }

    fn receive(&self) -> Option<Answer> {
        let mut buf = [MaybeUninit::<u8>::uninit(); 256];
        let (n, from) = self.socket.recv_from(&mut buf).ok()?;
        let at = Instant::now();
        // SAFETY: the kernel has filled the first `n` bytes.
        let packet = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), n) };
        let from = *from.as_socket_ipv4()?.ip();
        let server = self.servers.iter().position(|s| s.address == from)?;
        let (seq, stamps) = read_answer(self.secret, packet, ms_of_day(), |seq| {
            self.asked[usize::from(seq) % ASKED].load(Ordering::Relaxed)
        })?;
        let s = &self.servers[server];
        s.unanswered.store(0, Ordering::Relaxed);
        if stamps.is_some() {
            s.tells_time.store(true, Ordering::Relaxed);
        }
        Some(Answer {
            server,
            seq,
            at,
            stamps,
        })
    }
}

/// Milliseconds since midnight in UTC, which is how ICMP tells the time.
fn ms_of_day() -> u32 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    (now % DAY_MS as u128) as u32
}

fn echo_request(secret: Secret, seq: u16) -> [u8; 16] {
    request(ECHO, secret, seq, &secret.echo)
}

fn time_request(secret: Secret, seq: u16, now: u32) -> [u8; 20] {
    request(TIMESTAMP, secret, seq, &now.to_be_bytes())
}

fn request<const N: usize>(kind: u8, secret: Secret, seq: u16, data: &[u8]) -> [u8; N] {
    let mut p = [0u8; N];
    p[0] = kind;
    p[4..6].copy_from_slice(&secret.id);
    p[6..8].copy_from_slice(&seq.to_be_bytes());
    p[8..8 + data.len()].copy_from_slice(data);
    let check = checksum(&p);
    p[2..4].copy_from_slice(&check.to_be_bytes());
    p
}

fn checksum(packet: &[u8]) -> u16 {
    let sum: u32 = packet
        .chunks(2)
        .map(|c| u32::from(u16::from_be_bytes([c[0], *c.get(1).unwrap_or(&0)])))
        .sum();
    let folded = (sum & 0xffff) + (sum >> 16);
    !((folded & 0xffff) + (folded >> 16)) as u16
}

/// The number of the ping that `packet` answers, if it is one of ours, and the times it tells.
fn read_answer(
    secret: Secret,
    packet: &[u8],
    now: u32,
    asked: impl Fn(u16) -> u32,
) -> Option<(u16, Option<Stamps>)> {
    let header = usize::from(packet.first()? & 0x0f) * 4;
    let icmp = packet.get(header..)?;
    if icmp.get(4..6)? != secret.id {
        return None;
    }
    let seq = u16::from_be_bytes(icmp.get(6..8)?.try_into().ok()?);
    match icmp[0] {
        ECHO_REPLY => (icmp.get(8..16)? == secret.echo).then_some((seq, None)),
        TIMESTAMP_REPLY => {
            let time = |at: usize| Some(u32::from_be_bytes(icmp.get(at..at + 4)?.try_into().ok()?));
            let (sent, arrived, answered) = (time(8)?, time(12)?, time(16)?);
            // It must repeat when we asked.
            if sent != asked(seq) {
                return None;
            }
            // The top bit marks a clock that doesn't count from midnight.
            let usable = arrived.max(answered) < DAY_MS as u32;
            Some((
                seq,
                usable.then(|| Stamps {
                    up: apart(sent, arrived),
                    down: apart(answered, now),
                }),
            ))
        }
        _ => None,
    }
}

/// Seconds from `from` to `to`, also across midnight.
fn apart(from: u32, to: u32) -> f64 {
    let ms = (i64::from(to) - i64::from(from) + DAY_MS / 2).rem_euclid(DAY_MS) - DAY_MS / 2;
    ms as f64 / 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: Secret = Secret {
        id: [0x12, 0x34],
        echo: *b"whatever",
    };

    #[test]
    fn reads_only_answers_to_our_own_pings() {
        let mut packet = vec![0x45; 20];
        packet.extend([0, 0, 0, 0, 0x12, 0x34, 0, 7]);
        packet.extend(b"whatever");
        assert_eq!(read_answer(SECRET, &packet, 0, |_| 0), Some((7, None)));
        for guess in [
            Secret {
                id: [0x12, 0x35],
                ..SECRET
            },
            Secret {
                echo: *b"whatelse",
                ..SECRET
            },
        ] {
            assert_eq!(read_answer(guess, &packet, 0, |_| 0), None);
        }
        for length in 0..packet.len() {
            assert_eq!(read_answer(SECRET, &packet[..length], 0, |_| 0), None);
        }
        packet[20] = 3;
        assert_eq!(read_answer(SECRET, &packet, 0, |_| 0), None);
    }

    #[test]
    fn reads_the_time_across_midnight() {
        let mut packet = vec![0x45; 20];
        packet.extend([TIMESTAMP_REPLY, 0, 0, 0, 0x12, 0x34, 0, 7]);
        for time in [86_399_990u32, 5, 6] {
            packet.extend(time.to_be_bytes());
        }
        let (_, stamps) = read_answer(SECRET, &packet, 26, |_| 86_399_990).unwrap();
        let expected = Stamps {
            up: 0.015,
            down: 0.020,
        };
        assert_eq!(stamps, Some(expected));
        // An answer to a question we never asked at that time.
        assert_eq!(read_answer(SECRET, &packet, 26, |_| 86_399_991), None);
        for length in 0..packet.len() {
            assert_eq!(
                read_answer(SECRET, &packet[..length], 26, |_| 86_399_990),
                None
            );
        }
        packet[32] = 0x80;
        assert_eq!(
            read_answer(SECRET, &packet, 26, |_| 86_399_990),
            Some((7, None))
        );
    }

    #[test]
    fn requests_carry_a_valid_checksum() {
        // A packet with a right checksum sums up to zero.
        assert_eq!(checksum(&echo_request(SECRET, 0xfffe)), 0);
        assert_eq!(checksum(&time_request(SECRET, 9, 12_345)), 0);
    }
}
