//! Counts lost packets with UDP and ping, where nothing resends them behind our back, and checks
//! whether QUIC gets through.

use super::measure::{in_order, millis};
use super::targets::{PacketTarget, Plan, Targets};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, Socket, Type};
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::{lookup_host, UdpSocket};
use tokio::time::MissedTickBehavior;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UdpCheck {
    pub host: String,
    pub port: u16,
    pub works: bool,
}

/// Packets sent at a steady pace to one target.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PacketRun {
    pub target: String,
    /// "udp" or "ping".
    pub kind: String,
    /// One entry per packet in the order sent: its round trip, or null if no reply came.
    pub rtt_ms: Vec<Option<f64>>,
    /// Set when nothing could be sent at all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl PacketRun {
    pub fn lost(&self) -> usize {
        self.rtt_ms.iter().filter(|rtt| rtt.is_none()).count()
    }

    /// A target that never answers is blocked, which says nothing about loss.
    pub fn answered(&self) -> bool {
        self.lost() < self.rtt_ms.len()
    }
}

/// Send up to `max` packets to every target until `stop` is set.
pub(super) async fn count(
    targets: &Targets,
    plan: &Plan,
    max: u32,
    stop: Arc<AtomicBool>,
) -> Vec<PacketRun> {
    in_order(targets.packets.iter().map(|target| {
        let (target, plan, stop) = (target.clone(), plan.clone(), stop.clone());
        async move {
            let (name, kind) = match &target {
                PacketTarget::Stun { host, port } => (format!("{host}:{port}"), "udp"),
                PacketTarget::Ping { host } => (host.clone(), "ping"),
            };
            let result = run(&target, &plan, max, &stop).await;
            let error = result.as_ref().err().map(|e| e.kind().to_string());
            PacketRun {
                target: name,
                kind: kind.to_string(),
                rtt_ms: result.unwrap_or_default(),
                error,
            }
        }
    }))
    .await
}

async fn run(
    target: &PacketTarget,
    plan: &Plan,
    max: u32,
    stop: &AtomicBool,
) -> io::Result<Vec<Option<f64>>> {
    let socket = match target {
        PacketTarget::Stun { host, port } => udp_to(host, *port, plan.timeout).await?,
        PacketTarget::Ping { host } => ping_to(host, plan.timeout).await?,
    };
    let is_ping = matches!(target, PacketTarget::Ping { .. });
    let run_id = random::<8>();
    let mut sent = Vec::new();
    let mut rtts: Vec<Option<f64>> = Vec::new();
    let mut waiting_until = None;
    let mut buf = [0u8; 1500];
    let mut tick = tokio::time::interval(plan.packet_interval);
    // Catching up in a burst would measure our own queue.
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = tick.tick(), if waiting_until.is_none() => {
                if sent.len() >= max as usize || stop.load(Ordering::Relaxed) {
                    waiting_until = Some(tokio::time::Instant::now() + plan.packet_wait);
                    continue;
                }
                let seq = sent.len() as u32;
                let packet = if is_ping { ping_request(run_id, seq) } else { stun_request(run_id, seq) };
                sent.push(Instant::now());
                rtts.push(None);
                // A send that fails because the Wi-Fi dropped is a lost packet like any other.
                let _ = socket.try_send(&packet);
            }
            received = socket.recv(&mut buf) => {
                // Errors here are "unreachable" notices about earlier packets.
                let Ok(n) = received else { continue };
                let seq = if is_ping { ping_reply(run_id, &buf[..n]) } else { stun_reply(run_id, &buf[..n]) };
                if let Some(slot) = seq.and_then(|s| rtts.get_mut(s as usize)) {
                    let rtt = sent[seq.unwrap_or_default() as usize].elapsed();
                    slot.get_or_insert(millis(rtt));
                }
            }
            _ = tokio::time::sleep_until(waiting_until.unwrap_or_else(tokio::time::Instant::now)),
                if waiting_until.is_some() => break,
        }
        if waiting_until.is_some() && rtts.iter().all(Option::is_some) {
            break;
        }
    }
    Ok(rtts)
}

pub(crate) fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    // Only tells our packets from others', so zeroes would still work.
    let _ = SystemRandom::new().fill(&mut bytes);
    bytes
}

/// Looks `host` up, preferring IPv4 because that is what cabin networks carry.
pub(crate) async fn resolve(host: &str, port: u16, timeout: Duration) -> io::Result<SocketAddr> {
    let found: Vec<_> = tokio::time::timeout(timeout, lookup_host((host, port)))
        .await??
        .collect();
    found
        .iter()
        .find(|a| a.is_ipv4())
        .or(found.first())
        .copied()
        .ok_or_else(|| io::ErrorKind::NotFound.into())
}

async fn udp_to(host: &str, port: u16, timeout: Duration) -> io::Result<UdpSocket> {
    let addr = resolve(host, port, timeout).await?;
    let any = if addr.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let socket = UdpSocket::bind(any).await?;
    socket.connect(addr).await?;
    Ok(socket)
}

/// A ping socket, which Android, macOS and most Linux systems allow without special rights.
async fn ping_to(host: &str, timeout: Duration) -> io::Result<UdpSocket> {
    let addr = resolve(host, 0, timeout).await?;
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::ICMPV4))?;
    socket.set_nonblocking(true)?;
    socket.connect(&addr.into())?;
    UdpSocket::from_std(socket.into())
}

const STUN_COOKIE: [u8; 4] = 0x2112_A442u32.to_be_bytes();

pub(crate) fn stun_request(run_id: [u8; 8], seq: u32) -> Vec<u8> {
    [
        &[0x00, 0x01, 0, 0][..],
        &STUN_COOKIE,
        &run_id,
        &seq.to_be_bytes(),
    ]
    .concat()
}

/// The number of the packet that `reply` answers. The rest of it, our public address, is ignored.
pub(crate) fn stun_reply(run_id: [u8; 8], reply: &[u8]) -> Option<u32> {
    let ours = reply.get(..2)? == [0x01, 0x01]
        && reply.get(4..8)? == STUN_COOKIE
        && reply.get(8..16)? == run_id;
    ours.then_some(u32::from_be_bytes(reply.get(16..20)?.try_into().ok()?))
}

pub(crate) fn ping_request(run_id: [u8; 8], seq: u32) -> Vec<u8> {
    let mut packet = [
        &[8, 0, 0, 0, 0, 0][..],
        &(seq as u16).to_be_bytes(),
        &run_id,
        &seq.to_be_bytes(),
    ]
    .concat();
    let sum = packet
        .chunks(2)
        .map(|pair| u32::from(u16::from_be_bytes([pair[0], pair[1]])))
        .sum::<u32>();
    let folded = (sum & 0xffff) + (sum >> 16);
    let checksum = !((folded & 0xffff) + (folded >> 16)) as u16;
    packet[2..4].copy_from_slice(&checksum.to_be_bytes());
    packet
}

pub(crate) fn ping_reply(run_id: [u8; 8], reply: &[u8]) -> Option<u32> {
    // macOS hands over the IP header too.
    let first = *reply.first()?;
    let header = if first >> 4 == 4 {
        usize::from(first & 0x0f) * 4
    } else {
        0
    };
    let icmp = reply.get(header..)?;
    let ours = *icmp.first()? == 0 && icmp.get(8..16)? == run_id;
    ours.then_some(u32::from_be_bytes(icmp.get(16..20)?.try_into().ok()?))
}

/// Asks for a QUIC version that doesn't exist. Every QUIC server answers with the ones it has, so
/// this shows that full-size packets reach UDP port 443 without a QUIC library.
pub(super) async fn check_quic((host, port): (String, u16), timeout: Duration) -> UdpCheck {
    let works = tokio::time::timeout(timeout, async {
        let socket = udp_to(&host, port, timeout).await?;
        let id = random::<8>();
        let hello = quic_hello(id);
        let mut buf = [0u8; 1500];
        loop {
            let _ = socket.send(&hello).await;
            let answer = async {
                loop {
                    if let Ok(n) = socket.recv(&mut buf).await {
                        if is_quic_answer(id, &buf[..n]) {
                            return;
                        }
                    }
                }
            };
            if tokio::time::timeout(Duration::from_secs(2), answer)
                .await
                .is_ok()
            {
                return io::Result::Ok(());
            }
        }
    })
    .await
    .is_ok_and(|result| result.is_ok());
    UdpCheck { host, port, works }
}

fn quic_hello(id: [u8; 8]) -> Vec<u8> {
    let mut packet = vec![0xc0, 0x1a, 0x2a, 0x3a, 0x4a, 8];
    packet.extend(id);
    packet.push(8);
    packet.extend(id);
    // Servers ignore first packets smaller than this.
    packet.resize(1200, 0);
    packet
}

/// Version 0 marks the list of versions, which repeats both connection ids.
fn is_quic_answer(id: [u8; 8], reply: &[u8]) -> bool {
    let ids = [&[8][..], &id, &[8], &id].concat();
    reply.len() > 23 && reply[0] & 0x80 != 0 && reply[1..5] == [0; 4] && reply[5..23] == ids
}
