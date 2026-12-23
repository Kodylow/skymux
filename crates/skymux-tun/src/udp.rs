//! App UDP traffic, sent straight to its destination from a socket of SkyMux's own.

use crate::packet;
use anyhow::{anyhow, Result};
use skymux_client::{AppTraffic, Call};
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::time::Instant;

/// How long a silent flow stays open. RFC 4787 asks for at least two minutes.
const IDLE: Duration = Duration::from_secs(120);
const MAX_FLOWS: usize = 256;
/// Destinations one app socket may talk to at a time, enough for a group call.
const MAX_PEERS: usize = 64;
const QUEUE: usize = 128;
const DNS_TIMEOUT: Duration = Duration::from_secs(3);

/// Packets for apps, written to the VPN interface by the packet loop.
pub(crate) type Replies = mpsc::Sender<Vec<u8>>;

pub(crate) struct Datagram {
    /// The address the app used, which its answers have to come from.
    pub(crate) seen_as: SocketAddrV4,
    /// Set when `seen_as` is a placeholder.
    pub(crate) name: Option<Arc<str>>,
    pub(crate) data: Vec<u8>,
}

/// One flow for each socket an app sends from.
pub(crate) struct Flows {
    traffic: Arc<AppTraffic>,
    replies: Replies,
    by_app: HashMap<SocketAddrV4, mpsc::Sender<Datagram>>,
}

impl Flows {
    pub(crate) fn new(traffic: Arc<AppTraffic>, replies: Replies) -> Self {
        Self {
            traffic,
            replies,
            by_app: HashMap::new(),
        }
    }

    /// Send a datagram, or drop it when the flow is busy, as any network would.
    pub(crate) fn send(&mut self, app: SocketAddrV4, datagram: Datagram) {
        use mpsc::error::TrySendError;
        let datagram = match self.by_app.get(&app) {
            Some(flow) => match flow.try_send(datagram) {
                Err(TrySendError::Closed(datagram)) => datagram,
                Ok(()) | Err(TrySendError::Full(_)) => return,
            },
            None => datagram,
        };
        self.by_app.retain(|_, flow| !flow.is_closed());
        if self.by_app.len() >= MAX_FLOWS {
            return;
        }
        let (tx, rx) = mpsc::channel(QUEUE);
        let _ = tx.try_send(datagram);
        self.by_app.insert(app, tx);
        let (traffic, replies) = (self.traffic.clone(), self.replies.clone());
        tokio::spawn(async move {
            if let Err(e) = run_flow(app, rx, traffic, replies).await {
                tracing::debug!(error = %e, "UDP flow ended");
            }
        });
    }
}

/// How often a flow is looked at.
const CALL_CHECK: Duration = Duration::from_millis(500);
/// Packets in that time, both ways together, that look like a call. Audio alone sends 25 each way.
const CALL_PACKETS: u32 = 10;
/// How often in a row that makes it one.
const CALL_STARTS: u32 = 2;
/// How long a call may be nearly silent. Some apps stop sending while nobody speaks.
const CALL_ENDS: Duration = Duration::from_secs(10);

/// Tells a call from other UDP traffic by its steady stream of packets.
struct CallMeter {
    traffic: Arc<AppTraffic>,
    since: Instant,
    sent: u32,
    received: u32,
    busy_checks: u32,
    last_busy: Instant,
    call: Option<Call>,
}

impl CallMeter {
    fn new(traffic: Arc<AppTraffic>) -> Self {
        let now = Instant::now();
        Self {
            traffic,
            since: now,
            sent: 0,
            received: 0,
            busy_checks: 0,
            last_busy: now,
            call: None,
        }
    }

    /// Call it with every packet, and now and then without any.
    fn count(&mut self, sent: u32, received: u32) {
        self.sent += sent;
        self.received += received;
        let now = Instant::now();
        if now - self.since < CALL_CHECK {
            return;
        }
        let busy = self.sent + self.received >= CALL_PACKETS && self.sent > 0 && self.received > 0;
        (self.since, self.sent, self.received) = (now, 0, 0);
        if busy {
            self.busy_checks += 1;
            self.last_busy = now;
            if self.busy_checks >= CALL_STARTS && self.call.is_none() {
                self.call = Some(self.traffic.call_began());
            }
        } else {
            self.busy_checks = 0;
            if now - self.last_busy >= CALL_ENDS {
                self.call = None;
            }
        }
    }
}

async fn run_flow(
    app: SocketAddrV4,
    mut outgoing: mpsc::Receiver<Datagram>,
    traffic: Arc<AppTraffic>,
    replies: Replies,
) -> Result<()> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    let mut real_by_seen: HashMap<SocketAddrV4, SocketAddr> = HashMap::new();
    let mut seen_by_real: HashMap<SocketAddr, SocketAddrV4> = HashMap::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut meter = CallMeter::new(traffic.clone());
    let mut last_packet = Instant::now();
    loop {
        let received = tokio::select! {
            datagram = outgoing.recv() => {
                let Some(datagram) = datagram else { return Ok(()) };
                let seen_as = datagram.seen_as;
                let real = match real_by_seen.get(&seen_as) {
                    Some(real) => *real,
                    None => {
                        let Ok(real) = real_address(&traffic, &datagram).await else {
                            continue;
                        };
                        if real_by_seen.len() >= MAX_PEERS {
                            real_by_seen.clear();
                            seen_by_real.clear();
                        }
                        real_by_seen.insert(seen_as, real);
                        seen_by_real.insert(real, seen_as);
                        real
                    }
                };
                // Errors belong to one destination or one moment, not to the flow.
                let _ = socket.send_to(&datagram.data, real).await;
                last_packet = Instant::now();
                meter.count(1, 0);
                continue;
            }
            received = socket.recv_from(&mut buf) => received,
            () = tokio::time::sleep_until(last_packet + IDLE) => return Ok(()),
            () = tokio::time::sleep(CALL_ENDS), if meter.call.is_some() => {
                meter.count(0, 0);
                continue;
            }
        };
        // Only from places the app has written to, as a home router would allow.
        let Ok((len, from)) = received else { continue };
        if let Some(seen_as) = seen_by_real.get(&from) {
            last_packet = Instant::now();
            meter.count(0, 1);
            if let Some(packet) = packet::udp(*seen_as, app, &buf[..len]) {
                replies.send(packet).await?;
            }
        }
    }
}

async fn real_address(traffic: &AppTraffic, datagram: &Datagram) -> Result<SocketAddr> {
    let port = datagram.seen_as.port();
    let Some(name) = &datagram.name else {
        return Ok(datagram.seen_as.into());
    };
    traffic
        .resolve_direct(name, port)
        .await?
        .into_iter()
        .find(IpAddr::is_ipv4)
        .map(|ip| SocketAddr::new(ip, port))
        .ok_or_else(|| anyhow!("no IPv4 address for {name}"))
}

/// Ask the network's own DNS servers in turn.
pub(crate) async fn ask_dns(servers: &[IpAddr], query: &[u8]) -> Option<Vec<u8>> {
    for server in servers {
        let answer = tokio::time::timeout(DNS_TIMEOUT, ask_one(*server, query)).await;
        if let Ok(Ok(answer)) = answer {
            return Some(answer);
        }
    }
    None
}

async fn ask_one(server: IpAddr, query: &[u8]) -> io::Result<Vec<u8>> {
    let any: IpAddr = match server {
        IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        IpAddr::V6(_) => std::net::Ipv6Addr::UNSPECIFIED.into(),
    };
    let socket = UdpSocket::bind((any, 0)).await?;
    socket.connect((server, 53)).await?;
    socket.send(query).await?;
    let mut buf = vec![0u8; 4096];
    loop {
        let len = socket.recv(&mut buf).await?;
        if buf[..len].get(..2) == query.get(..2) {
            buf.truncate(len);
            return Ok(buf);
        }
    }
}
