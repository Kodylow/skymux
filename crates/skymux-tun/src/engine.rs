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
use std::net::{SocketAddr, SocketAddrV4};
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::io::unix::AsyncFd;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::debug;

/// Packets read before acknowledgements and data for apps are sent.
const BATCH: usize = 64;
/// Packets the interface holds for us to read, on Linux and Android. It drops any more.
const INTERFACE_QUEUE: usize = 500;
/// Packets written before reading again. Apps' answers to them have to fit in `INTERFACE_QUEUE`.
/// One connection never has this many on the way, so a single download is not interrupted.
const MAX_UNREAD: usize = 128;
const MAX_PACKET: usize = 64 * 1024;
const REPLY_QUEUE: usize = 256;
const DNS_PORT: u16 = 53;
/// TCP carries HTTPS on this port, and UDP carries QUIC.
const HTTPS_PORT: u16 = 443;

pub struct TunConfig {
    pub mtu: usize,
    /// The network's own DNS servers, asked only for record types SkyMux can't answer.
    /// They can change later, see [`Tun::use_dns_servers`].
    pub dns_servers: Vec<SocketAddr>,
    pub names: Names,
}

/// A running VPN interface. Dropping it closes the interface.
pub struct Tun {
    task: JoinHandle<()>,
    dns_servers: DnsServers,
}

/// Shared by the packet loop and whoever hears that the network changed.
type DnsServers = Arc<Mutex<Arc<[SocketAddr]>>>;

impl Tun {
    /// Take over `fd`, a VPN interface that carries plain IP packets, and carry its traffic
    /// until this is dropped. Call it inside a Tokio runtime. `fd` is closed on failure too.
    pub fn start(fd: OwnedFd, config: TunConfig, traffic: Arc<AppTraffic>) -> io::Result<Self> {
        set_nonblocking(&fd)?;
        let (replies, reply_queue) = mpsc::channel(REPLY_QUEUE);
        let dns_servers: DnsServers = Arc::new(Mutex::new(config.dns_servers.into()));
        let router = Router {
            tcp: TcpStack::new(config.mtu),
            flows: Flows::new(traffic.clone(), replies.clone()),
            names: config.names,
            dns_servers: dns_servers.clone(),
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
        Ok(Self { task, dns_servers })
    }

    /// Ask these servers from now on. Call it when the device moves to another network, because the
    /// servers of the last one often answer only there.
    pub fn use_dns_servers(&self, servers: Vec<SocketAddr>) {
        *self
            .dns_servers
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = servers.into();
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

/// Handle packets that are waiting, up to `limit`. `WouldBlock` means that none are left.
fn read_waiting(fd: &OwnedFd, router: &mut Router, buf: &mut [u8], limit: usize) -> io::Result<()> {
    for _ in 0..limit {
        match read_packet(fd, buf) {
            Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
            Ok(len) => {
                if let Some(reply) = router.route(&buf[..len]) {
                    write_packet(fd, &reply);
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Write every packet in `out`, and call `read` each time `MAX_UNREAD` have been written since
/// everything was last read. `unread` counts them. Returns whether it called `read`.
///
/// Apps acknowledge what is written at once. A connection whose acknowledgements are lost, because
/// too many wait in the interface, stops for a second or more.
fn write_all(
    out: &mut VecDeque<Vec<u8>>,
    unread: &mut usize,
    mut write: impl FnMut(&[u8]),
    mut read: impl FnMut() -> io::Result<()>,
) -> io::Result<bool> {
    let mut has_read = false;
    for packet in out.drain(..) {
        write(&packet);
        *unread += 1;
        if *unread >= MAX_UNREAD {
            *unread = 0;
            has_read = true;
            match read() {
                Err(e) if e.kind() != ErrorKind::WouldBlock => return Err(e),
                _ => {}
            }
        }
    }
    Ok(has_read)
}

async fn run(
    fd: AsyncFd<OwnedFd>,
    mut router: Router,
    mut replies: mpsc::Receiver<Vec<u8>>,
) -> Result<()> {
    let mut buf = vec![0u8; MAX_PACKET];
    let mut out = VecDeque::new();
    let mut unread = 0;
    loop {
        let next = router.tcp.poll(&mut out);
        let has_read = write_all(
            &mut out,
            &mut unread,
            |packet| write_packet(fd.get_ref(), packet),
            || {
                // Calls don't wait for the rest of the downloads either.
                for _ in 0..REPLY_QUEUE {
                    let Ok(packet) = replies.try_recv() else {
                        break;
                    };
                    write_packet(fd.get_ref(), &packet);
                }
                read_waiting(fd.get_ref(), &mut router, &mut buf, INTERFACE_QUEUE)
            },
        )?;
        tokio::select! {
            ready = fd.readable() => {
                match ready?.try_io(|fd| read_waiting(fd.get_ref(), &mut router, &mut buf, BATCH)) {
                    Ok(read) => read?,
                    Err(_would_block) => unread = 0,
                }
            }
            Some(packet) = replies.recv() => write_packet(fd.get_ref(), &packet),
            () = router.tcp.work.notified() => {}
            // What was just read may have given the TCP stack more to send.
            () = tokio::task::yield_now(), if has_read => {}
            () = tokio::time::sleep(next.unwrap_or(Duration::MAX)), if next.is_some() => {}
        }
    }
}

struct Router {
    tcp: Arc<TcpStack>,
    flows: Flows,
    names: Names,
    dns_servers: DnsServers,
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
        let host: Arc<str> = match self.names.destination(*destination.ip()) {
            Destination::Name(name) => name,
            Destination::Address(ip) => ip.to_string().into(),
            Destination::Unknown => return,
        };
        let traffic = self.traffic.clone();
        tokio::spawn(async move {
            if let Err(e) = traffic.carry(stream, &host, destination.port()).await {
                debug!(error = %e, "app connection ended");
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
                let message = query.message().to_vec();
                let servers = self
                    .dns_servers
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn many_downloads_do_not_overflow_the_interface_with_acknowledgements() {
        let (waiting, lost, written) = (Cell::new(0), Cell::new(0), Cell::new(0));
        let mut unread = 0;
        // One large burst, then small ones that never fill a batch by themselves.
        for burst in [5_000].into_iter().chain([MAX_UNREAD - 1; 50]) {
            let mut out = VecDeque::from(vec![vec![0]; burst]);
            write_all(
                &mut out,
                &mut unread,
                |_| {
                    written.set(written.get() + 1);
                    // The kernel acknowledges, and the app reads, which opens the window.
                    for _ in 0..2 {
                        if waiting.get() < INTERFACE_QUEUE {
                            waiting.set(waiting.get() + 1);
                        } else {
                            lost.set(lost.get() + 1);
                        }
                    }
                },
                || {
                    waiting.set(waiting.get().saturating_sub(INTERFACE_QUEUE));
                    Ok(())
                },
            )
            .unwrap();
        }
        assert_eq!(written.get(), 5_000 + 50 * (MAX_UNREAD - 1));
        assert_eq!(lost.get(), 0);
    }
}
