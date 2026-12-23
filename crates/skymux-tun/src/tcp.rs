//! App connections, ended on this phone by a small TCP stack.

use crate::packet::Ipv4;
use skymux_client::AppStream;
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{self, Checksum, Device, DeviceCapabilities, Medium};
use smoltcp::socket::tcp::{Socket, SocketBuffer, State};
use smoltcp::time::{Duration as SmolDuration, Instant as SmolInstant};
use smoltcp::wire::{HardwareAddress, IpAddress, IpCidr, IpEndpoint, Ipv4Address};
use std::collections::VecDeque;
use std::io::{self, ErrorKind};
use std::net::SocketAddrV4;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::Notify;

/// Per connection, from the app and to it. The app is on the same phone, so there is no round
/// trip to cover and more would only add memory. Pages are touched only as data arrives.
const FROM_APP: usize = 64 * 1024;
const TO_APP: usize = 128 * 1024;
const MAX_CONNECTIONS: usize = 1024;
/// Gives up on an app that stops acknowledging. Paused apps still acknowledge.
const DEAD_APP: SmolDuration = SmolDuration::from_secs(60);
/// How long a finished connection waits for the app to close its side.
const CLOSE_WAIT: Duration = Duration::from_secs(30);

pub(crate) struct NewConnection {
    pub(crate) stream: TunStream,
    pub(crate) destination: SocketAddrV4,
}

/// Packets waiting between the VPN interface and the TCP stack.
struct Queues {
    incoming: Option<Vec<u8>>,
    outgoing: VecDeque<Vec<u8>>,
    mtu: usize,
}

struct Incoming(Vec<u8>);
struct Outgoing<'a>(&'a mut VecDeque<Vec<u8>>);

impl phy::RxToken for Incoming {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

impl phy::TxToken for Outgoing<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut packet = vec![0; len];
        let result = f(&mut packet);
        self.0.push_back(packet);
        result
    }
}

impl Device for Queues {
    type RxToken<'a> = Incoming;
    type TxToken<'a> = Outgoing<'a>;

    fn receive(&mut self, _: SmolInstant) -> Option<(Incoming, Outgoing<'_>)> {
        let packet = self.incoming.take()?;
        Some((Incoming(packet), Outgoing(&mut self.outgoing)))
    }

    fn transmit(&mut self, _: SmolInstant) -> Option<Outgoing<'_>> {
        Some(Outgoing(&mut self.outgoing))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ip;
        caps.max_transmission_unit = self.mtu;
        // Packets come from this phone's own kernel, so there is nothing to verify.
        caps.checksum.ipv4 = Checksum::Tx;
        caps.checksum.tcp = Checksum::Tx;
        caps
    }
}

struct Inner {
    interface: Interface,
    sockets: SocketSet<'static>,
    queues: Queues,
    /// Handshakes in progress.
    opening: Vec<(SocketHandle, SocketAddrV4)>,
    /// Connections whose stream is gone but whose last packets are still being exchanged.
    closing: Vec<(SocketHandle, Instant)>,
    connections: usize,
    started: Instant,
}

/// The TCP stack, shared by the packet loop and every open stream.
pub(crate) struct TcpStack {
    inner: Mutex<Inner>,
    /// Signalled when a stream has given the stack something to send.
    pub(crate) work: Notify,
}

impl Inner {
    fn now(&self) -> SmolInstant {
        SmolInstant::from_micros(self.started.elapsed().as_micros() as i64)
    }

    fn socket(&mut self, handle: SocketHandle) -> &mut Socket<'static> {
        self.sockets.get_mut(handle)
    }

    fn remove(&mut self, handle: SocketHandle) {
        self.sockets.remove(handle);
        self.connections -= 1;
    }

    fn is_known(&self, app: SocketAddrV4, destination: SocketAddrV4) -> bool {
        let (app, destination) = (endpoint(app), endpoint(destination));
        self.sockets.iter().any(|(_, socket)| {
            let smoltcp::socket::Socket::Tcp(socket) = socket;
            socket.remote_endpoint() == Some(app) && socket.local_endpoint() == Some(destination)
        })
    }

    fn listen(&mut self, destination: SocketAddrV4) -> Option<SocketHandle> {
        if self.connections >= MAX_CONNECTIONS {
            return None;
        }
        let mut socket = Socket::new(
            SocketBuffer::new(vec![0; FROM_APP]),
            SocketBuffer::new(vec![0; TO_APP]),
        );
        socket.set_nagle_enabled(false);
        // Packets are handled in batches, which already groups acknowledgements.
        socket.set_ack_delay(None);
        socket.set_timeout(Some(DEAD_APP));
        socket.listen(endpoint(destination)).ok()?;
        self.connections += 1;
        Some(self.sockets.add(socket))
    }
}

fn endpoint(addr: SocketAddrV4) -> IpEndpoint {
    IpEndpoint::new(IpAddress::Ipv4(*addr.ip()), addr.port())
}

impl TcpStack {
    pub(crate) fn new(mtu: usize) -> Arc<Self> {
        let mut queues = Queues {
            incoming: None,
            outgoing: VecDeque::new(),
            mtu,
        };
        let mut config = Config::new(HardwareAddress::Ip);
        config.random_seed = std::hash::BuildHasher::hash_one(&std::hash::RandomState::new(), 0);
        let mut interface = Interface::new(config, &mut queues, SmolInstant::ZERO);
        // Together these make the stack answer for every address, not only its own.
        let own = Ipv4Address::new(198, 18, 0, 2);
        interface.update_ip_addrs(|addrs| {
            let _ = addrs.push(IpCidr::new(IpAddress::Ipv4(own), 32));
        });
        let _ = interface.routes_mut().add_default_ipv4_route(own);
        interface.set_any_ip(true);
        Arc::new(Self {
            inner: Mutex::new(Inner {
                interface,
                sockets: SocketSet::new(Vec::new()),
                queues,
                opening: Vec::new(),
                closing: Vec::new(),
                connections: 0,
                started: Instant::now(),
            }),
            work: Notify::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Handle one TCP packet from an app. A new connection is accepted only if `accept` is set;
    /// otherwise the app is told that it was refused.
    pub(crate) fn receive(
        self: &Arc<Self>,
        packet: Vec<u8>,
        accept: bool,
    ) -> Option<NewConnection> {
        let ip = Ipv4::parse(&packet)?;
        let (app, destination) = ip.endpoints()?;
        let opens = ip.opens_connection();
        let mut guard = self.lock();
        let inner = &mut *guard;
        let listener = if opens && accept && !inner.is_known(app, destination) {
            inner.listen(destination)
        } else {
            None
        };
        inner.queues.incoming = Some(packet);
        let now = inner.now();
        inner
            .interface
            .poll_ingress_single(now, &mut inner.queues, &mut inner.sockets);
        if let Some(handle) = listener {
            if inner.socket(handle).state() == State::SynReceived {
                inner.opening.push((handle, destination));
            } else {
                inner.remove(handle);
            }
        }
        // Only the packet that finishes a handshake can turn one into a connection.
        let done = inner.opening.iter().position(|(handle, to)| {
            *to == destination
                && matches!(
                    inner.sockets.get::<Socket>(*handle).state(),
                    State::Established | State::CloseWait
                )
        })?;
        let (handle, destination) = inner.opening.swap_remove(done);
        drop(guard);
        Some(NewConnection {
            stream: TunStream(Arc::new(Connection {
                stack: self.clone(),
                handle,
                finished: AtomicBool::new(false),
                replied: Arc::default(),
            })),
            destination,
        })
    }

    /// Run timers and collect the packets to give to apps. Returns when to call this again,
    /// or `None` if nothing is due until a packet or a stream needs it.
    pub(crate) fn poll(&self, out: &mut VecDeque<Vec<u8>>) -> Option<Duration> {
        let mut guard = self.lock();
        let inner = &mut *guard;
        for (handle, since) in &inner.closing {
            let socket = inner.sockets.get_mut::<Socket>(*handle);
            // The app is still sending to a connection nobody reads, or never closes it.
            if socket.can_recv()
                || (socket.state() == State::FinWait2 && since.elapsed() >= CLOSE_WAIT)
            {
                socket.abort();
            }
        }
        let now = inner.now();
        inner
            .interface
            .poll(now, &mut inner.queues, &mut inner.sockets);
        out.append(&mut inner.queues.outgoing);

        let mut gone = Vec::new();
        let sockets = &inner.sockets;
        let is_over = |handle: SocketHandle| {
            matches!(
                sockets.get::<Socket>(handle).state(),
                State::Closed | State::TimeWait
            )
        };
        inner.closing.retain(|(handle, _)| {
            let over = is_over(*handle);
            gone.extend(over.then_some(*handle));
            !over
        });
        inner.opening.retain(|(handle, _)| {
            let over = is_over(*handle);
            gone.extend(over.then_some(*handle));
            !over
        });
        for handle in gone {
            inner.remove(handle);
        }

        let timer = inner
            .interface
            .poll_delay(now, &inner.sockets)
            .map(|delay| Duration::from_micros(delay.total_micros()));
        let closing = inner
            .closing
            .iter()
            .filter(|(handle, _)| inner.sockets.get::<Socket>(*handle).state() == State::FinWait2)
            .map(|(_, since)| CLOSE_WAIT.saturating_sub(since.elapsed()))
            .min();
        // Everything due now has just been done, so waiting a moment can't stall anything.
        [timer, closing]
            .into_iter()
            .flatten()
            .min()
            .map(|delay| delay.max(Duration::from_millis(1)))
    }
}

struct Connection {
    stack: Arc<TcpStack>,
    handle: SocketHandle,
    /// The stream was closed in an orderly way, not abandoned.
    finished: AtomicBool,
    /// The app has been sent something.
    replied: Arc<AtomicBool>,
}

impl Connection {
    fn with_socket<R>(&self, f: impl FnOnce(&mut Socket<'static>) -> R) -> R {
        f(self.stack.lock().socket(self.handle))
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let mut inner = self.stack.lock();
        if !*self.finished.get_mut() {
            inner.socket(self.handle).abort();
        }
        inner.closing.push((self.handle, Instant::now()));
        drop(inner);
        self.stack.work.notify_one();
    }
}

/// One app connection. Dropping it without shutting it down resets the connection, so the app
/// never mistakes a cut-off download for a complete one.
pub(crate) struct TunStream(Arc<Connection>);
pub(crate) struct TunReader(Arc<Connection>);
pub(crate) struct TunWriter(Arc<Connection>);

impl TunStream {
    /// Turns true once the app has been sent something. Outlives the stream.
    pub(crate) fn replied(&self) -> Arc<AtomicBool> {
        self.0.replied.clone()
    }
}

impl AppStream for TunStream {
    type Reader = TunReader;
    type Writer = TunWriter;

    fn into_halves(self) -> (TunReader, TunWriter) {
        (TunReader(self.0.clone()), TunWriter(self.0))
    }

    fn reset(_: TunReader, writer: TunWriter) {
        writer.0.with_socket(Socket::abort);
        writer.0.stack.work.notify_one();
    }
}

impl AsyncRead for TunReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let ready = self.0.with_socket(|socket| {
            if socket.can_recv() {
                let room = buf.initialize_unfilled();
                let read = socket.recv_slice(room).unwrap_or(0);
                buf.advance(read);
                return Poll::Ready(Ok(true));
            }
            if socket.may_recv() {
                socket.register_recv_waker(cx.waker());
                return Poll::Pending;
            }
            match socket.recv(|_| (0, ())) {
                Err(smoltcp::socket::tcp::RecvError::Finished) => Poll::Ready(Ok(false)),
                _ => Poll::Ready(Err(ErrorKind::ConnectionReset.into())),
            }
        });
        ready.map_ok(|took_data| {
            if took_data {
                // The app may be waiting to hear that there is room again.
                self.0.stack.work.notify_one();
            }
        })
    }
}

impl AsyncWrite for TunWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let ready = self.0.with_socket(|socket| {
            if !socket.may_send() {
                return Poll::Ready(Err(ErrorKind::BrokenPipe.into()));
            }
            if !socket.can_send() {
                socket.register_send_waker(cx.waker());
                return Poll::Pending;
            }
            Poll::Ready(Ok(socket.send_slice(data).unwrap_or(0)))
        });
        if ready.is_ready() {
            self.0.replied.store(true, Ordering::Relaxed);
            self.0.stack.work.notify_one();
        }
        ready
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.0.with_socket(Socket::close);
        self.0.finished.store(true, Ordering::Relaxed);
        self.0.stack.work.notify_one();
        Poll::Ready(Ok(()))
    }
}
