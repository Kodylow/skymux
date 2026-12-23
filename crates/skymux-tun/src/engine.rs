//! The loop between the VPN interface and everything that handles its packets.

use crate::dns::{Code, Plan, Query};
use crate::names::{Destination, Names, DNS_SERVER};
use crate::packet::{self, Ipv4};
use crate::tcp::{NewConnection, TcpStack};
use crate::udp::{ask_dns, Datagram, Flows, Replies};
use anyhow::Result;
use skymux_client::AppTraffic;
use std::collections::VecDeque;
use std::io::{self, ErrorKind};
use std::net::{IpAddr, SocketAddrV4};
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::unix::AsyncFd;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::debug;

/// Packets read before acknowledgements and data for apps are sent.
const BATCH: usize = 64;
const MAX_PACKET: usize = 64 * 1024;
const REPLY_QUEUE: usize = 256;
const DNS_PORT: u16 = 53;
/// TCP carries HTTPS on this port, and UDP carries QUIC.
const HTTPS_PORT: u16 = 443;

pub struct TunConfig {
    pub mtu: usize,
    /// The network's own DNS servers, asked only for record types SkyMux can't answer.
    pub dns_servers: Vec<IpAddr>,
}

/// A running VPN interface. Dropping it closes the interface.
pub struct Tun {
    task: JoinHandle<()>,
}

impl Tun {
    /// Take over `fd`, a VPN interface that carries plain IP packets, and carry its traffic
    /// until this is dropped. Call it inside a Tokio runtime. `fd` is closed on failure too.
    pub fn start(fd: OwnedFd, config: TunConfig, traffic: Arc<AppTraffic>) -> io::Result<Self> {
        set_nonblocking(&fd)?;
        let (replies, reply_queue) = mpsc::channel(REPLY_QUEUE);
        let router = Router {
            tcp: TcpStack::new(config.mtu),
            flows: Flows::new(traffic.clone(), replies.clone()),
            names: Names::default(),
            dns_servers: config.dns_servers.into(),
            traffic,
            replies,
        };
        // SAFETY: the `AsyncFd` owns `fd`, which stays open under one number until it is dropped.
        let fd = unsafe { AsyncFd::register(fd) }?;
        let task = tokio::spawn(async move {
            if let Err(e) = run(fd, router, reply_queue).await {
                debug!(error = %e, "VPN interface closed");
            }
        });
        Ok(Self { task })
    }
}

impl Drop for Tun {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn set_nonblocking(fd: &OwnedFd) -> io::Result<()> {
    // SAFETY: `fd` is open for the whole call, and these commands touch no memory of ours.
    let ok = unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        flags >= 0 && libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) >= 0
    };
    ok.then_some(()).ok_or_else(io::Error::last_os_error)
}

fn read_packet(fd: &OwnedFd, buf: &mut [u8]) -> io::Result<usize> {
    // SAFETY: the pointer and length describe `buf`, which outlives the call.
    let len = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
    usize::try_from(len).map_err(|_| io::Error::last_os_error())
}

fn write_packet(fd: &OwnedFd, packet: &[u8]) {
    // A packet that does not fit is lost, which TCP and UDP apps both cope with.
    // SAFETY: the pointer and length describe `packet`, which outlives the call.
    unsafe { libc::write(fd.as_raw_fd(), packet.as_ptr().cast(), packet.len()) };
}

async fn run(
    fd: AsyncFd<OwnedFd>,
    mut router: Router,
    mut replies: mpsc::Receiver<Vec<u8>>,
) -> Result<()> {
    let mut buf = vec![0u8; MAX_PACKET];
    let mut out = VecDeque::new();
    loop {
        let next = router.tcp.poll(&mut out);
        for packet in out.drain(..) {
            write_packet(fd.get_ref(), &packet);
        }
        tokio::select! {
            ready = fd.readable() => {
                let mut ready = ready?;
                for _ in 0..BATCH {
                    match ready.try_io(|fd| read_packet(fd.get_ref(), &mut buf)) {
                        Ok(Ok(0)) => return Ok(()),
                        Ok(Ok(len)) => {
                            if let Some(reply) = router.route(&buf[..len]) {
                                write_packet(fd.get_ref(), &reply);
                            }
                        }
                        Ok(Err(e)) if e.kind() == ErrorKind::Interrupted => {}
                        Ok(Err(e)) => return Err(e.into()),
                        Err(_would_block) => break,
                    }
                }
            }
            Some(packet) = replies.recv() => write_packet(fd.get_ref(), &packet),
            () = router.tcp.work.notified() => {}
            () = tokio::time::sleep(next.unwrap_or(Duration::MAX)), if next.is_some() => {}
        }
    }
}

struct Router {
    tcp: Arc<TcpStack>,
    flows: Flows,
    names: Names,
    dns_servers: Arc<[IpAddr]>,
    traffic: Arc<AppTraffic>,
    replies: Replies,
}

impl Router {
    /// Handle one packet from an app, returning a packet to answer it with at once.
    fn route(&mut self, packet: &[u8]) -> Option<Vec<u8>> {
        let ip = Ipv4::parse(packet)?;
        let (app, to) = ip.endpoints()?;
        match ip.protocol {
            packet::TCP => {
                self.route_tcp(packet, to);
                None
            }
            packet::UDP if *to.ip() == DNS_SERVER && to.port() == DNS_PORT => {
                self.answer_dns(app, to, ip.udp_data()?)
            }
            packet::UDP => {
                let name = match self.names.destination(*to.ip()) {
                    Destination::Name(name) => Some(name),
                    Destination::Address(_) => None,
                    Destination::Unknown => return packet::port_unreachable(packet),
                };
                // The relay carries only TCP. Refusing QUIC makes apps use TCP, and so the relay.
                if to.port() == HTTPS_PORT && self.traffic.uses_relay() {
                    return packet::port_unreachable(packet);
                }
                let data = ip.udp_data()?.to_vec();
                let datagram = Datagram {
                    seen_as: to,
                    name,
                    data,
                };
                self.flows.send(app, datagram);
                None
            }
            _ => None,
        }
    }

    fn route_tcp(&mut self, packet: &[u8], to: SocketAddrV4) {
        let known = !matches!(self.names.destination(*to.ip()), Destination::Unknown);
        let Some(connection) = self.tcp.receive(packet.to_vec(), known) else {
            return;
        };
        let NewConnection {
            stream,
            destination,
        } = connection;
        let (host, named): (Arc<str>, bool) = match self.names.destination(*destination.ip()) {
            Destination::Name(name) => (name, true),
            Destination::Address(ip) => (ip.to_string().into(), false),
            Destination::Unknown => return,
        };
        let traffic = self.traffic.clone();
        tokio::spawn(async move {
            let replied = stream.replied();
            if let Err(e) = traffic.carry(stream, &host, destination.port()).await {
                debug!(error = %e, "app connection ended");
            }
            if named && destination.port() == HTTPS_PORT && !replied.load(Ordering::Relaxed) {
                traffic.check_if_on_board(&host).await;
            }
        });
    }

    fn answer_dns(
        &mut self,
        app: SocketAddrV4,
        server: SocketAddrV4,
        message: &[u8],
    ) -> Option<Vec<u8>> {
        let query = Query::parse(message)?;
        let reply = match query.plan() {
            Plan::Placeholder(name) => query.reply_with_address(self.names.placeholder(name)),
            Plan::Reply(code) => query.reply(code),
            Plan::Forward => {
                let failure = query.reply(Code::ServerFailed);
                let (message, servers) = (query.message().to_vec(), self.dns_servers.clone());
                let replies = self.replies.clone();
                tokio::spawn(async move {
                    let answer = ask_dns(&servers, &message).await.unwrap_or(failure);
                    if let Some(packet) = packet::udp(server, app, &answer) {
                        let _ = replies.send(packet).await;
                    }
                });
                return None;
            }
        };
        packet::udp(server, app, &reply)
    }
}
