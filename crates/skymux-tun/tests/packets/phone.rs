//! A stand-in for the phone's kernel, and servers for its apps to reach.

use skymux_client::direct::DirectAccelerator;
use skymux_client::{AppTraffic, DirectSites};
use skymux_core::{CarrierPool, PoolConfig};
use skymux_net::{
    build_client_tls_config, build_server_tls_config, generate_mtls_pki, EgressPolicy,
};
use skymux_relay::{run_relay, RelayConfig};
use skymux_tun::{Names, Tun, TunConfig, DNS_SERVER};
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{ChecksumCapabilities, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp::{RecvError, Socket, SocketBuffer};
use smoltcp::time::Instant as SmolInstant;
use smoltcp::wire::{HardwareAddress, IpAddress, IpCidr, IpProtocol, Ipv4Packet, UdpPacket};
use std::future::{poll_fn, Future};
use std::io::{Error, ErrorKind};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixDatagram;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

pub const MTU: usize = 1500;
const PHONE: Ipv4Addr = Ipv4Addr::new(10, 88, 0, 2);
const DEADLINE: Duration = Duration::from_secs(20);

pub enum Site {
    /// Read one request, send this and close.
    Reply(Vec<u8>),
    /// Send everything back once the client has finished sending.
    EchoAfterEnd,
    /// Read one request, send this and reset the connection.
    ResetAfter(Vec<u8>),
}

pub async fn serve(site: Site) -> SocketAddrV4 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let SocketAddr::V4(addr) = listener.local_addr().unwrap() else {
        unreachable!()
    };
    let site = Arc::new(site);
    tokio::spawn(async move {
        while let Ok((conn, _)) = listener.accept().await {
            tokio::spawn(answer(conn, site.clone()));
        }
    });
    addr
}

async fn answer(mut conn: TcpStream, site: Arc<Site>) -> std::io::Result<()> {
    let mut request = vec![0; 4096];
    match &*site {
        Site::Reply(body) => {
            let _ = conn.read(&mut request).await?;
            conn.write_all(body).await?;
            conn.shutdown().await
        }
        Site::EchoAfterEnd => {
            request.clear();
            conn.read_to_end(&mut request).await?;
            conn.write_all(&request).await?;
            conn.shutdown().await
        }
        Site::ResetAfter(body) => {
            let _ = conn.read(&mut request).await?;
            conn.write_all(body).await?;
            tokio::time::sleep(Duration::from_millis(50)).await;
            conn.set_zero_linger()
        }
    }
}

/// A relay on loopback and a pool connected to it.
pub async fn relay_pool() -> Arc<CarrierPool> {
    start_relay(None).await
}

/// A relay that carries calls, once the path for them works.
pub async fn calling_relay_pool() -> Arc<CarrierPool> {
    let pool = start_relay(Some("127.0.0.1:0".to_string())).await;
    let deadline = Instant::now() + DEADLINE;
    while pool.open_call_flow().is_none() {
        assert!(Instant::now() < deadline, "no path for calls");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    pool
}

async fn start_relay(calls_listen: Option<String>) -> Arc<CarrierPool> {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("skymux-tun-test-{}-{n}", std::process::id()));
    generate_mtls_pki(&dir, &["localhost".to_string()]).unwrap();
    let ca = dir.join("ca.crt");
    let server =
        build_server_tls_config(&ca, &dir.join("relay.crt"), &dir.join("relay.key")).unwrap();
    let client =
        build_client_tls_config(&ca, &dir.join("client.crt"), &dir.join("client.key")).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();

    // Below the range the kernel hands out, so an outgoing connection can't take it first.
    let relay_addr = (0..)
        .map(|_| {
            let n = u32::from(NEXT.fetch_add(1, Ordering::Relaxed));
            let offset = std::process::id().wrapping_mul(101).wrapping_add(n) % 20_000;
            SocketAddr::from(([127, 0, 0, 1], 10_000 + offset as u16))
        })
        // Another test program holds the UDP port when its own server is about to use the number.
        .find(|addr| {
            std::net::UdpSocket::bind(addr).is_ok() && std::net::TcpListener::bind(addr).is_ok()
        })
        .unwrap()
        .to_string();
    let relay = RelayConfig {
        listen_addr: relay_addr.clone(),
        calls_listen,
        egress_policy: EgressPolicy {
            allow_loopback: true,
            ..EgressPolicy::default()
        },
        ..RelayConfig::default()
    };
    // The relay binds its port the first time it is polled.
    let mut relay = Box::pin(run_relay(relay, server));
    let started = poll_fn(|cx| Poll::Ready(relay.as_mut().poll(cx))).await;
    assert!(started.is_pending(), "relay stopped: {started:?}");
    tokio::spawn(relay);
    let mut config = PoolConfig::default();
    config.relay_addr = relay_addr;
    config.num_carriers = 2;
    let pool = CarrierPool::start(config, client).unwrap();
    let deadline = Instant::now() + DEADLINE;
    while pool.metrics().await.healthy_carriers < 2 {
        assert!(Instant::now() < deadline, "relay never connected");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    pool
}

/// A pool whose relay never answers.
pub fn unreachable_relay() -> Arc<CarrierPool> {
    let mut config = PoolConfig::default();
    config.relay_addr = "ws://127.0.0.1:9".to_string();
    CarrierPool::start_ws(config).unwrap()
}

struct Link<'a>(&'a UnixDatagram);
struct Received(Vec<u8>);

impl RxToken for Received {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

impl TxToken for Link<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut packet = vec![0; len];
        let result = f(&mut packet);
        // Dropped when the socket is full, like a real interface.
        let _ = self.0.send(&packet);
        result
    }
}

impl Device for Link<'_> {
    type RxToken<'a>
        = Received
    where
        Self: 'a;
    type TxToken<'a>
        = Link<'a>
    where
        Self: 'a;

    fn receive(&mut self, _: SmolInstant) -> Option<(Received, Link<'_>)> {
        let mut buf = vec![0; 65_536];
        let len = self.0.recv(&mut buf).ok()?;
        buf.truncate(len);
        Some((Received(buf), Link(self.0)))
    }

    fn transmit(&mut self, _: SmolInstant) -> Option<Link<'_>> {
        Some(Link(self.0))
    }

    /// Checks every checksum, as a kernel does.
    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ip;
        caps.max_transmission_unit = MTU;
        caps
    }
}

struct Kernel {
    link: UnixDatagram,
    interface: Interface,
    sockets: SocketSet<'static>,
    started: Instant,
}

impl Kernel {
    fn poll(&mut self) {
        let now = SmolInstant::from_micros(self.started.elapsed().as_micros() as i64);
        let mut link = Link(&self.link);
        self.interface.poll(now, &mut link, &mut self.sockets);
    }
}

pub struct Phone {
    kernel: Arc<Mutex<Kernel>>,
    next_port: u16,
    names: Names,
    _tun: Tun,
}

fn traffic(relay: Option<Arc<CarrierPool>>, sites: Arc<DirectSites>) -> Arc<AppTraffic> {
    let direct = Arc::new(DirectAccelerator::new().allow_loopback());
    let traffic = AppTraffic::new(relay, direct).relay_any_port();
    Arc::new(traffic.with_direct_sites(sites))
}

/// Start the engine on one end of a socket pair and return the other.
fn start_tun(
    relay: Option<Arc<CarrierPool>>,
    dns: Vec<IpAddr>,
    names: Names,
    sites: Arc<DirectSites>,
) -> (Tun, UnixDatagram) {
    let (engine, phone) = UnixDatagram::pair().unwrap();
    phone.set_nonblocking(true).unwrap();
    let config = TunConfig {
        mtu: MTU,
        dns_servers: dns,
        names,
    };
    let tun = Tun::start(OwnedFd::from(engine), config, traffic(relay, sites)).unwrap();
    (tun, phone)
}

impl Phone {
    pub fn direct() -> Self {
        Self::start(None, Arc::new(DirectSites::none()))
    }

    pub fn with_relay(pool: Arc<CarrierPool>) -> Self {
        Self::with_direct_sites(pool, Arc::new(DirectSites::none()))
    }

    pub fn with_direct_sites(pool: Arc<CarrierPool>, sites: Arc<DirectSites>) -> Self {
        Self::start(Some(pool), sites)
    }

    fn start(relay: Option<Arc<CarrierPool>>, sites: Arc<DirectSites>) -> Self {
        let names = Names::default();
        let (tun, link) = start_tun(relay, Vec::new(), names.clone(), sites);
        let mut config = Config::new(HardwareAddress::Ip);
        config.random_seed = 7;
        let mut interface = Interface::new(config, &mut Link(&link), SmolInstant::ZERO);
        interface.update_ip_addrs(|a| {
            a.push(IpCidr::new(IpAddress::Ipv4(PHONE), 32)).unwrap();
        });
        interface
            .routes_mut()
            .add_default_ipv4_route(PHONE)
            .unwrap();
        let kernel = Arc::new(Mutex::new(Kernel {
            link,
            interface,
            sockets: SocketSet::new(Vec::new()),
            started: Instant::now(),
        }));
        let polled = Arc::downgrade(&kernel);
        tokio::spawn(async move {
            while let Some(kernel) = polled.upgrade() {
                kernel.lock().unwrap().poll();
                drop(kernel);
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });
        Self {
            kernel,
            next_port: 20_000,
            names,
            _tun: tun,
        }
    }

    /// Replace the engine and its interface, as when someone turns on Boost.
    pub fn restart_engine(&mut self, relay: Option<Arc<CarrierPool>>) {
        let (tun, link) = start_tun(
            relay,
            Vec::new(),
            self.names.clone(),
            Arc::new(DirectSites::none()),
        );
        self.kernel.lock().unwrap().link = link;
        self._tun = tun;
    }

    /// Look a name up as the engine's first, and return the placeholder it is known to give.
    pub fn look_up_first(&mut self, name: &str) -> Ipv4Addr {
        let packet = datagram(SocketAddrV4::new(DNS_SERVER, 53), &query(name, 1));
        self.kernel.lock().unwrap().link.send(&packet).unwrap();
        Ipv4Addr::new(198, 18, 1, 0)
    }

    pub fn connect(&mut self, to: SocketAddrV4) -> App {
        self.next_port += 1;
        self.connect_from(self.next_port, to)
    }

    pub fn connect_from(&mut self, port: u16, to: SocketAddrV4) -> App {
        let handle = {
            let mut kernel = self.kernel.lock().unwrap();
            let kernel = &mut *kernel;
            let buffer = || SocketBuffer::new(vec![0; 64 * 1024]);
            let mut socket = Socket::new(buffer(), buffer());
            let remote = (IpAddress::Ipv4(*to.ip()), to.port());
            socket
                .connect(kernel.interface.context(), remote, port)
                .unwrap();
            kernel.sockets.add(socket)
        };
        App {
            kernel: self.kernel.clone(),
            handle,
        }
    }
}

/// One connection, as an app sees it.
pub struct App {
    kernel: Arc<Mutex<Kernel>>,
    handle: SocketHandle,
}

impl App {
    async fn with_socket<T>(
        &self,
        mut f: impl FnMut(&mut Socket<'static>, &std::task::Waker) -> Poll<T>,
    ) -> T {
        let ready = poll_fn(|cx| {
            let mut kernel = self.kernel.lock().unwrap();
            f(kernel.sockets.get_mut(self.handle), cx.waker())
        });
        tokio::time::timeout(DEADLINE, ready)
            .await
            .expect("the connection stalled")
    }

    pub async fn send(&self, mut data: &[u8]) {
        while !data.is_empty() {
            let sent = self
                .with_socket(|socket, waker| {
                    if socket.can_send() {
                        return Poll::Ready(socket.send_slice(data).unwrap());
                    }
                    socket.register_send_waker(waker);
                    Poll::Pending
                })
                .await;
            data = &data[sent..];
        }
    }

    pub async fn finish(&self) {
        self.with_socket(|socket, _| {
            socket.close();
            Poll::Ready(())
        })
        .await;
    }

    /// Everything up to an orderly end, or an error if the connection was reset or refused.
    pub async fn read_to_end(&self) -> std::io::Result<Vec<u8>> {
        let mut all = Vec::new();
        loop {
            let chunk = self
                .with_socket(|socket, waker| {
                    if socket.can_recv() {
                        let chunk = socket.recv(|data| (data.len(), data.to_vec())).unwrap();
                        return Poll::Ready(Ok(Some(chunk)));
                    }
                    let connecting = socket.state() == smoltcp::socket::tcp::State::SynSent;
                    if connecting || socket.may_recv() {
                        socket.register_recv_waker(waker);
                        return Poll::Pending;
                    }
                    Poll::Ready(match socket.recv(|_| (0, ())) {
                        Err(RecvError::Finished) => Ok(None),
                        _ => Err(Error::from(ErrorKind::ConnectionReset)),
                    })
                })
                .await?;
            match chunk {
                Some(chunk) => all.extend(chunk),
                None => return Ok(all),
            }
        }
    }
}

const APP_PORT: u16 = 40_000;

fn datagram(to: SocketAddrV4, data: &[u8]) -> Vec<u8> {
    let mut packet = vec![0; 28 + data.len()];
    let mut ip = Ipv4Packet::new_unchecked(&mut packet);
    ip.set_version(4);
    ip.set_header_len(20);
    ip.set_total_len(28 + data.len() as u16);
    ip.set_hop_limit(64);
    ip.set_next_header(IpProtocol::Udp);
    ip.set_src_addr(PHONE);
    ip.set_dst_addr(*to.ip());
    ip.fill_checksum();
    let mut udp = UdpPacket::new_unchecked(ip.payload_mut());
    udp.set_src_port(APP_PORT);
    udp.set_dst_port(to.port());
    udp.set_len(8 + data.len() as u16);
    udp.payload_mut().copy_from_slice(data);
    packet
}

/// An interface for UDP packets written by hand.
pub struct RawPhone {
    link: tokio::net::UnixDatagram,
    _tun: Tun,
}

#[derive(Debug, PartialEq)]
pub enum Answer {
    Udp(Vec<u8>),
    PortUnreachable,
}

impl RawPhone {
    pub fn start(relay: Option<Arc<CarrierPool>>, dns: Vec<IpAddr>) -> Self {
        let (tun, link) = start_tun(relay, dns, Names::default(), Arc::new(DirectSites::none()));
        let link = tokio::net::UnixDatagram::from_std(link).unwrap();
        Self { link, _tun: tun }
    }

    /// Send a datagram and wait for what comes back to the same app from the same place.
    pub async fn ask(&self, to: SocketAddrV4, data: &[u8]) -> Answer {
        let packet = datagram(to, data);
        self.link.send(&packet).await.unwrap();

        let mut buf = vec![0; 65_536];
        let len = tokio::time::timeout(DEADLINE, self.link.recv(&mut buf))
            .await
            .expect("no answer")
            .unwrap();
        let ip = Ipv4Packet::new_checked(&buf[..len]).unwrap();
        assert!(ip.verify_checksum(), "bad IP checksum");
        assert_eq!((ip.src_addr(), ip.dst_addr()), (*to.ip(), PHONE));
        match ip.next_header() {
            IpProtocol::Udp => {
                let udp = UdpPacket::new_checked(ip.payload()).unwrap();
                assert_eq!((udp.src_port(), udp.dst_port()), (to.port(), APP_PORT));
                Answer::Udp(udp.payload().to_vec())
            }
            IpProtocol::Icmp => {
                assert_eq!(ip.payload()[..2], [3, 3]);
                // The app's own packet has to be quoted, or the kernel can't match it to a socket.
                assert_eq!(ip.payload()[8..], packet[..28]);
                let caps = ChecksumCapabilities::default();
                let icmp = smoltcp::wire::Icmpv4Packet::new_checked(ip.payload()).unwrap();
                assert!(caps.icmpv4.rx() && icmp.verify_checksum());
                Answer::PortUnreachable
            }
            other => panic!("unexpected protocol {other}"),
        }
    }

    /// Look up an address the way Android would.
    pub async fn look_up(&self, name: &str) -> Option<Ipv4Addr> {
        let to = SocketAddrV4::new(DNS_SERVER, 53);
        let Answer::Udp(reply) = self.ask(to, &query(name, 1)).await else {
            panic!("DNS refused");
        };
        (reply[7] == 1).then(|| {
            let tail: [u8; 4] = *reply.last_chunk().unwrap();
            tail.into()
        })
    }
}

pub fn query(name: &str, kind: u16) -> Vec<u8> {
    let mut q = vec![0x12, 0x34, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in name.split('.') {
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    q.push(0);
    q.extend_from_slice(&kind.to_be_bytes());
    q.extend_from_slice(&[0, 1]);
    q
}
