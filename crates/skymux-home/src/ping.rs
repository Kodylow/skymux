//! Pings, on one raw socket. Servers that tell the time also show which way the delay is.

use crate::delay::Stamps;
use socket2::{Domain, Protocol, Socket, Type};
use std::io;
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
    id: u16,
    servers: Vec<Server>,
}

pub struct Answer {
    pub server: usize,
    pub seq: u16,
    pub at: Instant,
    pub stamps: Option<Stamps>,
}

impl Pinger {
    pub fn new(servers: &[Ipv4Addr]) -> io::Result<Self> {
        let server = |address: &Ipv4Addr| Server {
            address: *address,
            tells_time: AtomicBool::new(false),
            unanswered: AtomicU32::new(0),
            sent: AtomicU32::new(0),
        };
        Ok(Self {
            socket: Socket::new(Domain::IPV4, Type::RAW, Some(Protocol::ICMPV4))?,
            id: std::process::id() as u16,
            servers: servers.iter().map(server).collect(),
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
            let _ = self.socket.send_to(&time_request(self.id, seq), &to);
        }
        if !tells_time {
            let _ = self.socket.send_to(&echo_request(self.id, seq), &to);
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
        let (seq, stamps) = read_answer(self.id, packet, ms_of_day())?;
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

fn echo_request(id: u16, seq: u16) -> [u8; 16] {
    with_checksum(ECHO, id, seq)
}

fn time_request(id: u16, seq: u16) -> [u8; 20] {
    let mut p: [u8; 20] = with_checksum(TIMESTAMP, id, seq);
    p[8..12].copy_from_slice(&ms_of_day().to_be_bytes());
    p[2..4].fill(0);
    let check = checksum(&p);
    p[2..4].copy_from_slice(&check.to_be_bytes());
    p
}

fn with_checksum<const N: usize>(kind: u8, id: u16, seq: u16) -> [u8; N] {
    let mut p = [0u8; N];
    p[0] = kind;
    p[4..6].copy_from_slice(&id.to_be_bytes());
    p[6..8].copy_from_slice(&seq.to_be_bytes());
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
fn read_answer(id: u16, packet: &[u8], now: u32) -> Option<(u16, Option<Stamps>)> {
    let header = usize::from(packet.first()? & 0x0f) * 4;
    let icmp = packet.get(header..)?;
    if icmp.get(4..6)? != id.to_be_bytes() {
        return None;
    }
    let seq = u16::from_be_bytes(icmp.get(6..8)?.try_into().ok()?);
    match icmp[0] {
        ECHO_REPLY => Some((seq, None)),
        TIMESTAMP_REPLY => {
            let time = |at: usize| Some(u32::from_be_bytes(icmp.get(at..at + 4)?.try_into().ok()?));
            let (sent, arrived, answered) = (time(8)?, time(12)?, time(16)?);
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

    #[test]
    fn reads_only_answers_to_our_own_pings() {
        let mut packet = vec![0x45; 20];
        packet.extend([0, 0, 0, 0, 0x12, 0x34, 0, 7]);
        assert_eq!(read_answer(0x1234, &packet, 0), Some((7, None)));
        assert_eq!(read_answer(0x1235, &packet, 0), None);
        packet[20] = 3;
        assert_eq!(read_answer(0x1234, &packet, 0), None);
        packet[20] = TIMESTAMP_REPLY;
        for length in 0..packet.len() {
            assert_eq!(read_answer(0x1234, &packet[..length], 0), None);
        }
    }

    #[test]
    fn reads_the_time_across_midnight() {
        let mut packet = vec![0x45; 20];
        packet.extend([TIMESTAMP_REPLY, 0, 0, 0, 0x12, 0x34, 0, 7]);
        for time in [86_399_990u32, 5, 6] {
            packet.extend(time.to_be_bytes());
        }
        let (_, stamps) = read_answer(0x1234, &packet, 26).unwrap();
        let expected = Stamps {
            up: 0.015,
            down: 0.020,
        };
        assert_eq!(stamps, Some(expected));
        packet[32] = 0x80;
        assert_eq!(read_answer(0x1234, &packet, 26), Some((7, None)));
    }

    #[test]
    fn requests_carry_a_valid_checksum() {
        // A packet with a right checksum sums up to zero.
        assert_eq!(checksum(&echo_request(0xffff, 0xfffe)), 0);
        assert_eq!(checksum(&time_request(0x1234, 9)), 0);
    }
}
