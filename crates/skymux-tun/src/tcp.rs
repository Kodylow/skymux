//! App connections, ended on this phone by a small TCP stack.

use crate::packet::Ipv4;
use skymux_client::AppStream;
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{self, Checksum, Device, DeviceCapabilities, Medium};
use smoltcp::socket::tcp::{Socket, SocketBuffer, State};
use smoltcp::time::{Duration as SmolDuration, Instant as SmolInstant};
use smoltcp::wire::{HardwareAddress, IpAddress, IpCidr, IpEndpoint, Ipv4Address};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::io::{self, ErrorKind};
use std::net::SocketAddrV4;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::Notify;
use tokio::time::Instant;

#[cfg(test)]
mod tests;

/// Per connection, from the app and to it. The app is on the same phone, so there is no round
/// trip to cover and more would only add memory. Pages are touched only as data arrives.
const FROM_APP: usize = 64 * 1024;
const TO_APP: usize = 128 * 1024;
const MAX_CONNECTIONS: usize = 1024;
/// Connections beyond this many take the place of one that is `QUIET`. A relay carries 256 streams on
/// each carrier, and a phone may have only one.
const CROWDED: usize = 192;
/// How far their number may go beyond `MAX_CONNECTIONS`, because a connection that has to go needs a moment.
const LEAVING: usize = 64;
/// How long an app has been silent when its idle connection may be closed to make room.
const QUIET: SmolDuration = SmolDuration::from_secs(60);
/// Gives up on an app that owes an answer and stays silent.
const DEAD_APP: SmolDuration = SmolDuration::from_secs(60);
/// The same while the stack keeps asking. It asks an app that has stopped reading only once a
/// minute, so this leaves room for a lost question.
const ASKED_APP: SmolDuration = SmolDuration::from_secs(180);
/// Timers this late mean that the engine itself was stopped. Answers may be waiting unread, so
/// every app gets its full time again.
const STOPPED: SmolDuration = SmolDuration::from_secs(1);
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

/// The app's address and the address it connected to.
type Pair = (SocketAddrV4, SocketAddrV4);
type Id = u64;

enum Phase {
    /// The handshake is in progress.
    Opening,
    Open,
    /// The stream is gone, but the last packets are still being exchanged.
    Closing(Instant),
}

/// One connection. smoltcp looks through a whole socket set for every packet and every poll, so
/// each connection has a set of its own. That keeps the work the same however many are open.
struct Entry {
    sockets: SocketSet<'static>,
    handle: SocketHandle,
    pair: Pair,
    phase: Phase,
    /// When the app last sent a packet that counts.
    heard: SmolInstant,
    /// While the app owes an answer: since when it has had the chance to give one.
    asked: Option<SmolInstant>,
    /// Its place in `Inner::timers`.
    timer: Option<SmolInstant>,
    /// It is already in `Inner::ready`.
    ready: bool,
}

impl Entry {
    fn socket(&mut self) -> &mut Socket<'static> {
        self.sockets.get_mut(self.handle)
    }

    fn state(&self) -> State {
        self.sockets.get::<Socket>(self.handle).state()
    }

    /// Whether the app still has to acknowledge data, or the start or end of the connection. Once the
    /// server has ended it, the app is also to send more or end it, unless that waits for the server.
    fn owes_answer(&self) -> bool {
        let socket = self.sockets.get::<Socket>(self.handle);
        match socket.state() {
            State::SynReceived | State::FinWait1 | State::Closing | State::LastAck => true,
            State::FinWait2 => socket.recv_queue() == 0,
            State::Established | State::CloseWait => socket.send_queue() > 0,
            _ => false,
        }
    }

    /// When to give up on the app, if the stack next has something to do after `delay`.
    fn give_up_at(&self, delay: Option<SmolDuration>) -> Option<SmolInstant> {
        let patience = if delay.is_some() { ASKED_APP } else { DEAD_APP };
        self.asked.map(|asked| asked + patience)
    }

    /// Whether nothing is under way and the stream would notice at once if the socket closed.
    fn is_idle(&self) -> bool {
        let socket = self.sockets.get::<Socket>(self.handle);
        matches!(self.phase, Phase::Open)
            && matches!(socket.state(), State::Established | State::FinWait2)
            && socket.send_queue() == 0
            && socket.recv_queue() == 0
    }
}

struct Inner {
    interface: Interface,
    queues: Queues,
    entries: HashMap<Id, Entry>,
    by_pair: HashMap<Pair, Id>,
    next_id: Id,
    /// Connections that a packet or a stream has touched since the last poll.
    ready: Vec<Id>,
    /// When each waiting connection needs a poll without being touched.
    timers: BTreeSet<(SmolInstant, Id)>,
    /// When the engine last went on after it was stopped.
    woke: SmolInstant,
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

    fn touch(&mut self, id: Id) {
        let Some(entry) = self.entries.get_mut(&id) else {
            return;
        };
        if !std::mem::replace(&mut entry.ready, true) {
            self.ready.push(id);
        }
    }

    fn remove(&mut self, id: Id) {
        let Some(entry) = self.entries.remove(&id) else {
            return;
        };
        if let Some(at) = entry.timer {
            self.timers.remove(&(at, id));
        }
        // The app may have used the same port for a newer connection.
        if self.by_pair.get(&entry.pair) == Some(&id) {
            self.by_pair.remove(&entry.pair);
        }
    }

    /// The connection a packet belongs to. One that is over no longer owns its addresses, even
    /// if its stream is still open.
    fn find(&self, pair: Pair) -> Option<Id> {
        let id = *self.by_pair.get(&pair)?;
        let entry = self.entries.get(&id)?;
        let socket = entry.sockets.get::<Socket>(entry.handle);
        socket.remote_endpoint().is_some().then_some(id)
    }

    /// Reset the connection that has been quiet the longest, if one has been quiet long enough.
    fn make_room(&mut self, now: SmolInstant) -> bool {
        let quiet = self
            .entries
            .iter_mut()
            .filter(|(_, entry)| entry.is_idle() && now >= entry.heard + QUIET);
        let Some((&id, entry)) = quiet.min_by_key(|(_, entry)| entry.heard) else {
            return false;
        };
        entry.socket().abort();
        self.touch(id);
        true
    }

    fn listen(&mut self, pair: Pair, now: SmolInstant) -> Option<Id> {
        let made_room = self.entries.len() >= CROWDED && self.make_room(now);
        let most = MAX_CONNECTIONS + if made_room { LEAVING } else { 0 };
        if self.entries.len() >= most {
            return None;
        }
        let mut socket = Socket::new(
            SocketBuffer::new(vec![0; FROM_APP]),
            SocketBuffer::new(vec![0; TO_APP]),
        );
        socket.set_nagle_enabled(false);
        // Packets are handled in batches, which already groups acknowledgements.
        socket.set_ack_delay(None);
        socket.listen(endpoint(pair.1)).ok()?;
        let mut sockets = SocketSet::new(Vec::with_capacity(1));
        let handle = sockets.add(socket);
        let id = self.next_id;
        self.next_id += 1;
        self.entries.insert(
            id,
            Entry {
                sockets,
                handle,
                pair,
                phase: Phase::Opening,
                heard: now,
                asked: None,
                timer: None,
                ready: false,
            },
        );
        self.by_pair.insert(pair, id);
        Some(id)
    }

    /// Send what one connection has to send, run its timers and note when it is next due.
    fn poll_one(&mut self, id: Id, now: SmolInstant) {
        let Some(entry) = self.entries.get_mut(&id) else {
            return;
        };
        entry.ready = false;
        if let Phase::Closing(since) = entry.phase {
            let socket = entry.socket();
            // The app is still sending to a connection nobody reads, or never closes it.
            if socket.can_recv()
                || (socket.state() == State::FinWait2 && since.elapsed() >= CLOSE_WAIT)
            {
                socket.abort();
            }
        }
        // smoltcp's own timeout also ends connections on which nothing is under way.
        entry.asked = entry
            .owes_answer()
            .then(|| entry.asked.unwrap_or(now).max(entry.heard).max(self.woke));
        let delay = self.interface.poll_delay(now, &entry.sockets);
        if entry.give_up_at(delay).is_some_and(|at| at <= now) {
            entry.socket().abort();
            entry.asked = None;
        }
        self.interface
            .poll(now, &mut self.queues, &mut entry.sockets);

        let state = entry.state();
        if !matches!(entry.phase, Phase::Open) && matches!(state, State::Closed | State::TimeWait) {
            self.remove(id);
            return;
        }
        let delay = self.interface.poll_delay(now, &entry.sockets);
        let mut due = delay
            .map(|delay| now + delay)
            .into_iter()
            .chain(entry.give_up_at(delay))
            .min();
        if let (Phase::Closing(since), State::FinWait2) = (&entry.phase, state) {
            let left = CLOSE_WAIT.saturating_sub(since.elapsed());
            let end = now + SmolDuration::from_micros(left.as_micros() as u64);
            due = Some(due.map_or(end, |due| due.min(end)));
        }
        let before = std::mem::replace(&mut entry.timer, due);
        if before != due {
            if let Some(at) = before {
                self.timers.remove(&(at, id));
            }
            if let Some(at) = due {
                self.timers.insert((at, id));
            }
        }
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
                queues,
                entries: HashMap::new(),
                by_pair: HashMap::new(),
                next_id: 0,
                ready: Vec::new(),
                timers: BTreeSet::new(),
                woke: SmolInstant::ZERO,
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
        let pair = ip.endpoints()?;
        let opens = ip.opens_connection();
        let mut guard = self.lock();
        let inner = &mut *guard;
        let now = inner.now();
        let id = match inner.find(pair) {
            None if opens && accept => inner.listen(pair, now),
            known => known,
        };
        inner.queues.incoming = Some(packet);
        let Some(id) = id else {
            // With no socket to take it, the stack answers that the connection is refused.
            let mut nobody = SocketSet::new(Vec::new());
            inner
                .interface
                .poll_ingress_single(now, &mut inner.queues, &mut nobody);
            return None;
        };
        inner.touch(id);
        let entry = inner.entries.get_mut(&id)?;
        let (state, unsent) = (entry.state(), entry.socket().send_queue());
        inner
            .interface
            .poll_ingress_single(now, &mut inner.queues, &mut entry.sockets);
        // Once both sides have ended, smoltcp ignores all but new acknowledgements. Counting others
        // would keep a connection that can't go on for as long as the app answers.
        if state != State::LastAck || entry.socket().send_queue() < unsent {
            entry.heard = now;
        }
        if !matches!(entry.phase, Phase::Opening) {
            return None;
        }
        match entry.state() {
            // The packet that finishes the handshake turns it into a connection.
            State::Established | State::CloseWait => entry.phase = Phase::Open,
            State::Listen => {
                inner.remove(id);
                return None;
            }
            _ => return None,
        }
        drop(guard);
        Some(NewConnection {
            stream: TunStream(Arc::new(Connection {
                stack: self.clone(),
                id,
                finished: AtomicBool::new(false),
            })),
            destination: pair.1,
        })
    }

    /// Run timers and collect the packets to give to apps. Returns when to call this again,
    /// or `None` if nothing is due until a packet or a stream needs it.
    pub(crate) fn poll(&self, out: &mut VecDeque<Vec<u8>>) -> Option<Duration> {
        let mut guard = self.lock();
        let inner = &mut *guard;
        let now = inner.now();
        if inner
            .timers
            .first()
            .is_some_and(|(at, _)| *at + STOPPED <= now)
        {
            inner.woke = now;
        }
        // Collected first, so a connection that is due again at once waits for the next call.
        let mut due = std::mem::take(&mut inner.ready);
        while let Some(&(at, id)) = inner.timers.first() {
            if at > now {
                break;
            }
            inner.timers.pop_first();
            if let Some(entry) = inner.entries.get_mut(&id) {
                entry.timer = None;
            }
            due.push(id);
        }
        for id in due {
            inner.poll_one(id, now);
        }
        out.append(&mut inner.queues.outgoing);
        // Everything due now has just been done, so waiting a moment can't stall anything.
        let (at, _) = inner.timers.first()?;
        let delay = Duration::from_micros((*at - now).total_micros());
        Some(delay.max(Duration::from_millis(1)))
    }
}

struct Connection {
    stack: Arc<TcpStack>,
    id: Id,
    /// The stream was closed in an orderly way, not abandoned.
    finished: AtomicBool,
}

impl Connection {
    /// Use the socket. `f` also says whether that left the stack something to do.
    fn with_socket<R>(&self, f: impl FnOnce(&mut Socket<'static>) -> (R, bool)) -> R {
        let mut inner = self.stack.lock();
        let entry = inner
            .entries
            .get_mut(&self.id)
            .expect("a connection stays until its stream is dropped");
        let (result, work) = f(entry.socket());
        if work {
            inner.touch(self.id);
            drop(inner);
            self.stack.work.notify_one();
        }
        result
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let mut inner = self.stack.lock();
        if let Some(entry) = inner.entries.get_mut(&self.id) {
            if !*self.finished.get_mut() {
                entry.socket().abort();
            }
            entry.phase = Phase::Closing(Instant::now());
        }
        inner.touch(self.id);
        drop(inner);
        self.stack.work.notify_one();
    }
}

/// One app connection. Dropping it without shutting it down resets the connection, so the app
/// never mistakes a cut-off download for a complete one.
pub(crate) struct TunStream(Arc<Connection>);
pub(crate) struct TunReader(Arc<Connection>);
pub(crate) struct TunWriter(Arc<Connection>);

impl AppStream for TunStream {
    type Reader = TunReader;
    type Writer = TunWriter;

    fn into_halves(self) -> (TunReader, TunWriter) {
        (TunReader(self.0.clone()), TunWriter(self.0))
    }

    fn reset(_: TunReader, writer: TunWriter) {
        writer.0.with_socket(|socket| (socket.abort(), true));
    }
}

impl AsyncRead for TunReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.0.with_socket(|socket| {
            if socket.can_recv() {
                let room = buf.initialize_unfilled();
                let read = socket.recv_slice(room).unwrap_or(0);
                buf.advance(read);
                // The app may be waiting to hear that there is room again.
                return (Poll::Ready(Ok(())), true);
            }
            if socket.may_recv() {
                socket.register_recv_waker(cx.waker());
                return (Poll::Pending, false);
            }
            let end = match socket.recv(|_| (0, ())) {
                Err(smoltcp::socket::tcp::RecvError::Finished) => Ok(()),
                _ => Err(ErrorKind::ConnectionReset.into()),
            };
            (Poll::Ready(end), false)
        })
    }
}

impl AsyncWrite for TunWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.0.with_socket(|socket| {
            if !socket.may_send() {
                return (Poll::Ready(Err(ErrorKind::BrokenPipe.into())), false);
            }
            if !socket.can_send() {
                socket.register_send_waker(cx.waker());
                return (Poll::Pending, false);
            }
            (Poll::Ready(Ok(socket.send_slice(data).unwrap_or(0))), true)
        })
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.0.finished.store(true, Ordering::Relaxed);
        self.0.with_socket(|socket| (socket.close(), true));
        Poll::Ready(Ok(()))
    }
}
