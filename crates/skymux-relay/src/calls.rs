//! Carries calls: UDP between a device and the people it talks to. See [`skymux_proto::calls`].
//!
//! An open UDP relay is a gift to attackers, so this one is closed on every side:
//! - A path exists only inside a signed-in session, and its keys are sent there. Any packet that they
//!   don't open is dropped without an answer.
//! - Destinations are public addresses other than this server's own, never on the ports of servers
//!   that amplify attacks.
//! - An address that doesn't answer gets a few datagrams from each person and then no more, and
//!   each person can try only so many. New sessions don't change that.
//! - Only destinations that the device wrote to can write back, as behind a home router.
//! - A device that seems to have moved gets little until it sends back a random value that was sent
//!   there, so nobody can point someone else's address at a flood.
//! - Each path has a rate that suits a video call, and each person a few paths.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use ring::rand::{SecureRandom, SystemRandom};
use skymux_net::EgressPolicy;
use skymux_proto::calls::{is_call_port, path_id, Arrived, CallEnd, CallPath, Challenge, Datagram};
use tokio::net::UdpSocket;
use tokio::task::AbortHandle;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use crate::owner::Owner;

/// Paths one person can have: a few devices, or one that reconnected.
const MAX_PATHS_PER_OWNER: usize = 4;
/// App sockets on one path. A call uses one to three.
const MAX_FLOWS: usize = 32;
/// Destinations of one app socket. Finding a way to the other person tries a dozen.
const MAX_PEERS: usize = 64;
/// Datagrams that an address gets from one person without answering, on all of its ports. Call apps
/// repeat a question about 10 times on each of a few ports.
const UNANSWERED: u32 = 60;
/// Addresses that one person can write to without an answer.
const MAX_SILENT: usize = 128;
/// How long both are remembered.
const SILENCE_COUNTS: Duration = Duration::from_secs(300);
/// How long an answer allows more. Call apps ask every few seconds whether the other is still there.
const ANSWER_HOLDS: Duration = Duration::from_secs(60);
/// Paths of everyone with the operator's own token or certificate, who can't be told apart.
const MAX_OPERATOR_PATHS: usize = 64;
/// Closes an app socket's flow. RFC 4787 asks for at least two minutes.
const IDLE: Duration = Duration::from_secs(120);
/// What a path may carry each way, in bytes a second. A sharp group call takes half of it.
const RATE: f64 = 750_000.0;
/// The same in datagrams a second.
const PACKETS: f64 = 1500.0;
/// How much more than it sent a device gets at an address that it has not proven.
const UNPROVEN_FACTOR: usize = 3;
/// Longest datagram taken from a destination, which is what Ethernet carries. The longest go to the
/// device in two pieces, because the destination does not know that the way back is narrower.
const MAX_ANSWER: usize = 1472;
const PACKET_BUFFER: usize = 2048;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Allows a second's worth at once.
struct Budget {
    bytes: f64,
    packets: f64,
    updated: Instant,
}

impl Budget {
    fn new() -> Self {
        Self {
            bytes: RATE,
            packets: PACKETS,
            updated: Instant::now(),
        }
    }

    fn take(&mut self, bytes: usize) -> bool {
        let now = Instant::now();
        let passed = (now - self.updated).as_secs_f64();
        self.updated = now;
        self.bytes = (self.bytes + passed * RATE).min(RATE);
        self.packets = (self.packets + passed * PACKETS).min(PACKETS);
        if self.bytes < bytes as f64 || self.packets < 1.0 {
            return false;
        }
        self.bytes -= bytes as f64;
        self.packets -= 1.0;
        true
    }
}

/// Where a device is reached.
struct Device {
    addr: SocketAddr,
    /// What it has to send back.
    challenge: Challenge,
    proven: bool,
    /// Bytes it may still get before that.
    credit: usize,
}

#[derive(Default)]
struct Peer {
    answered: Option<Instant>,
    /// Datagrams counted against its address since then.
    unanswered: u32,
}

/// What each person sent to addresses that have not answered.
#[derive(Default)]
struct Silent(HashMap<Owner, HashMap<Ipv4Addr, (u32, Instant)>>);

impl Silent {
    /// Counts a datagram to `ip`, unless there were too many.
    fn count(&mut self, owner: &Owner, ip: Ipv4Addr) -> Result<()> {
        let now = Instant::now();
        let addresses = self.0.entry(owner.clone()).or_default();
        if addresses.len() >= MAX_SILENT {
            addresses.retain(|_, (_, since)| now - *since < SILENCE_COUNTS);
        }
        if addresses.len() >= MAX_SILENT && !addresses.contains_key(&ip) {
            return Err(anyhow!("too many addresses that do not answer"));
        }
        let (count, since) = addresses.entry(ip).or_insert((0, now));
        if now - *since >= SILENCE_COUNTS {
            (*count, *since) = (0, now);
        }
        if *count >= UNANSWERED {
            return Err(anyhow!("the destination does not answer"));
        }
        *count += 1;
        Ok(())
    }

    /// Forgets `datagrams` to `ip`, because they were answered.
    fn answered(&mut self, owner: &Owner, ip: Ipv4Addr, datagrams: u32) {
        let Some(addresses) = self.0.get_mut(owner) else {
            return;
        };
        if let Some((count, _)) = addresses.get_mut(&ip) {
            *count = count.saturating_sub(datagrams);
            if *count == 0 {
                addresses.remove(&ip);
            }
        }
    }

    fn forget_old(&mut self) {
        let now = Instant::now();
        self.0.retain(|_, addresses| {
            addresses.retain(|_, (_, since)| now - *since < SILENCE_COUNTS);
            !addresses.is_empty()
        });
    }
}

struct Flow {
    socket: Arc<UdpSocket>,
    peers: Arc<Mutex<HashMap<SocketAddrV4, Peer>>>,
    used: Arc<Mutex<Instant>>,
    task: AbortHandle,
}

impl Drop for Flow {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Path {
    owner: Owner,
    end: CallEnd,
    device: Option<Device>,
    flows: HashMap<u16, Flow>,
    up: Budget,
    down: Budget,
}

struct Paths {
    by_id: HashMap<[u8; 8], Arc<Mutex<Path>>>,
    by_owner: HashMap<Owner, usize>,
}

/// The relay's UDP port for calls, shared by every session.
pub(crate) struct CallServer {
    socket: UdpSocket,
    port: u16,
    policy: EgressPolicy,
    /// This server as the internet sees it, where that differs from what it sees itself.
    own: Vec<IpAddr>,
    paths: Mutex<Paths>,
    silent: Mutex<Silent>,
}

/// The one to count for. Whoever has the operator's token could make up any number of sessions.
fn person(owner: &Owner) -> Owner {
    match owner {
        Owner::Session(_) => Owner::Session(0),
        other => other.clone(),
    }
}

/// Looks up the server's own name, or gives nothing if that fails.
async fn addresses_of(name: &str) -> Vec<IpAddr> {
    if let Ok(ip) = name.parse() {
        return vec![ip];
    }
    match tokio::net::lookup_host((name, 0)).await {
        Ok(found) => found.map(|addr| addr.ip()).collect(),
        Err(e) => {
            warn!(name, error = %e, "cannot look up this server's own address");
            Vec::new()
        }
    }
}

/// Whether `ip` is an address of this machine, which the system then also uses as the sender.
fn is_this_machine(ip: Ipv4Addr) -> io::Result<bool> {
    let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    // Sends nothing.
    socket.connect((ip, 9))?;
    Ok(socket.local_addr()?.ip() == ip)
}

/// A session's path. Dropping it closes the path.
pub(crate) struct OpenPath {
    server: Arc<CallServer>,
    owner: Owner,
    pub(crate) path: CallPath,
}

impl Drop for OpenPath {
    fn drop(&mut self) {
        let mut paths = lock(&self.server.paths);
        let closed = paths.by_id.remove(&self.path.id);
        if let Some(open) = paths.by_owner.get_mut(&self.owner) {
            *open -= 1;
            if *open == 0 {
                paths.by_owner.remove(&self.owner);
            }
        }
        drop(paths);
        // Its flows hold on to the path, so end them here.
        if let Some(path) = closed {
            lock(&path).flows.clear();
        }
    }
}

impl CallServer {
    /// Serves calls on `addr`. `policy` is the one for everything that devices reach, except that
    /// calls have ports of their own. `public_address` is this server's name or address.
    pub(crate) async fn start(
        addr: &str,
        policy: &EgressPolicy,
        public_address: Option<&str>,
    ) -> Result<Arc<Self>> {
        let socket = UdpSocket::bind(addr)
            .await
            .with_context(|| format!("cannot listen for calls on UDP {addr}"))?;
        let server = Arc::new(Self {
            port: socket.local_addr()?.port(),
            socket,
            policy: EgressPolicy {
                allowed_ports: None,
                ..policy.clone()
            },
            paths: Mutex::new(Paths {
                by_id: HashMap::new(),
                by_owner: HashMap::new(),
            }),
            own: match public_address {
                Some(name) => addresses_of(name).await,
                None => Vec::new(),
            },
            silent: Mutex::default(),
        });
        info!(port = server.port, "carrying calls over UDP");
        let receiving = server.clone();
        tokio::spawn(async move {
            let mut buf = vec![0; PACKET_BUFFER];
            loop {
                match receiving.socket.recv_from(&mut buf).await {
                    Ok((len, from)) => receiving.receive(&mut buf[..len], from),
                    Err(e) => {
                        debug!(error = %e, "UDP receive failed");
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }
            }
        });
        Ok(server)
    }

    /// Makes a path for a session. `None` if `owner` has too many.
    pub(crate) fn open(self: &Arc<Self>, owner: &Owner) -> Option<OpenPath> {
        let mut path = CallPath {
            port: self.port,
            id: [0; 8],
            to_relay: [0; 32],
            to_device: [0; 32],
        };
        let random = SystemRandom::new();
        random.fill(&mut path.id).ok()?;
        random.fill(&mut path.to_relay).ok()?;
        random.fill(&mut path.to_device).ok()?;

        lock(&self.silent).forget_old();
        let owner = person(owner);
        let most = match owner {
            Owner::Session(_) => MAX_OPERATOR_PATHS,
            _ => MAX_PATHS_PER_OWNER,
        };
        let mut paths = lock(&self.paths);
        let open = paths.by_owner.get(&owner).copied().unwrap_or(0);
        if open >= most || paths.by_id.contains_key(&path.id) {
            return None;
        }
        paths.by_owner.insert(owner.clone(), open + 1);
        let state = Path {
            owner: owner.clone(),
            end: CallEnd::relay(&path),
            device: None,
            flows: HashMap::new(),
            up: Budget::new(),
            down: Budget::new(),
        };
        paths.by_id.insert(path.id, Arc::new(Mutex::new(state)));
        Some(OpenPath {
            server: self.clone(),
            owner,
            path,
        })
    }

    fn receive(self: &Arc<Self>, packet: &mut [u8], from: SocketAddr) {
        let Some(shared) = path_id(packet).and_then(|id| lock(&self.paths).by_id.get(&id).cloned())
        else {
            return;
        };
        let len = packet.len();
        let mut path = lock(&shared);
        let Some(arrived) = path.end.receive(packet) else {
            return;
        };
        path.heard_from(from, len, &arrived);
        if arrived.hello && arrived.newest {
            // The device asks whether the path works.
            let hello = path.end.hello(Instant::now());
            self.send_to_device(&mut path, &hello);
        }
        for datagram in arrived.datagrams {
            if let Err(e) = self.forward(&shared, &mut path, &datagram) {
                debug!(error = %e, "call datagram dropped");
            }
        }
    }

    fn forward(
        self: &Arc<Self>,
        shared: &Arc<Mutex<Path>>,
        path: &mut Path,
        datagram: &Datagram,
    ) -> Result<()> {
        if !is_call_port(datagram.peer.port()) {
            return Err(anyhow!("not a port that calls use"));
        }
        let ip = *datagram.peer.ip();
        self.policy.check_addr(datagram.peer.into())?;
        let known = path.flows.get(&datagram.flow);
        if !known.is_some_and(|flow| lock(&flow.peers).contains_key(&datagram.peer))
            && !ip.is_loopback()
            && (self.own.contains(&ip.into()) || is_this_machine(ip)?)
        {
            return Err(anyhow!("this server's own address"));
        }
        if !path.up.take(datagram.data.len()) {
            return Err(anyhow!("more than a call needs"));
        }
        if !path.flows.contains_key(&datagram.flow) {
            path.flows.retain(|_, flow| !flow.task.is_finished());
            if path.flows.len() >= MAX_FLOWS {
                return Err(anyhow!("too many app sockets"));
            }
            let flow = self.start_flow(shared.clone(), path.owner.clone(), datagram.flow)?;
            path.flows.insert(datagram.flow, flow);
        }
        let flow = &path.flows[&datagram.flow];
        let mut peers = lock(&flow.peers);
        if peers.len() >= MAX_PEERS && !peers.contains_key(&datagram.peer) {
            return Err(anyhow!("too many destinations"));
        }
        let peer = peers.entry(datagram.peer).or_default();
        if peer.answered.is_none_or(|at| at.elapsed() >= ANSWER_HOLDS) {
            lock(&self.silent).count(&path.owner, ip)?;
            peer.unanswered += 1;
        }
        *lock(&flow.used) = Instant::now();
        let (socket, to) = (&flow.socket, datagram.peer);
        match socket.try_send_to(&datagram.data, to.into()) {
            // Tokio does not know yet that a new socket is ready.
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let (socket, data) = (socket.clone(), datagram.data.clone());
                tokio::spawn(async move { socket.send_to(&data, to).await });
            }
            sent => {
                sent?;
            }
        }
        Ok(())
    }

    fn start_flow(
        self: &Arc<Self>,
        shared: Arc<Mutex<Path>>,
        owner: Owner,
        id: u16,
    ) -> io::Result<Flow> {
        let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        socket.set_nonblocking(true)?;
        let socket = Arc::new(UdpSocket::from_std(socket)?);
        let peers = Arc::<Mutex<HashMap<_, _>>>::default();
        let used = Arc::new(Mutex::new(Instant::now()));
        let replies = Replies {
            server: self.clone(),
            owner,
            path: shared,
            flow: id,
            socket: socket.clone(),
            peers: peers.clone(),
            used: used.clone(),
        };
        Ok(Flow {
            socket,
            peers,
            used,
            task: tokio::spawn(replies.run()).abort_handle(),
        })
    }

    fn send_to_device(&self, path: &mut Path, packet: &[u8]) {
        let Some(device) = &mut path.device else {
            return;
        };
        if !device.proven {
            if device.credit < packet.len() {
                return;
            }
            device.credit -= packet.len();
        }
        // A full socket buffer loses the packet, as any busy network would.
        let _ = self.socket.try_send_to(packet, device.addr);
    }
}

impl Path {
    fn heard_from(&mut self, from: SocketAddr, bytes: usize, arrived: &Arrived) {
        let known = self.device.as_ref().is_some_and(|d| d.addr == from);
        if !known {
            let mut challenge = Challenge::default();
            if !arrived.newest || SystemRandom::new().fill(&mut challenge).is_err() {
                return;
            }
            self.end.challenge(Some(challenge));
            self.device = Some(Device {
                addr: from,
                challenge,
                proven: false,
                credit: 0,
            });
        }
        let device = self.device.as_mut().expect("set above");
        device.credit += bytes * UNPROVEN_FACTOR;
        if arrived.response == Some(device.challenge) {
            device.proven = true;
            self.end.challenge(None);
        }
    }
}

/// What comes back to one app socket.
struct Replies {
    server: Arc<CallServer>,
    owner: Owner,
    path: Arc<Mutex<Path>>,
    flow: u16,
    socket: Arc<UdpSocket>,
    peers: Arc<Mutex<HashMap<SocketAddrV4, Peer>>>,
    used: Arc<Mutex<Instant>>,
}

impl Replies {
    async fn run(self) {
        let mut buf = vec![0; PACKET_BUFFER];
        loop {
            let idle_at = *lock(&self.used) + IDLE;
            let (len, from) = tokio::select! {
                received = self.socket.recv_from(&mut buf) => match received {
                    Ok(received) => received,
                    // An unreachable destination says nothing about the others.
                    Err(_) => continue,
                },
                () = tokio::time::sleep_until(idle_at) => {
                    if *lock(&self.used) + IDLE <= Instant::now() {
                        return;
                    }
                    continue;
                }
            };
            let SocketAddr::V4(peer) = from else { continue };
            match lock(&self.peers).get_mut(&peer) {
                Some(known) => {
                    known.answered = Some(Instant::now());
                    let datagrams = std::mem::take(&mut known.unanswered);
                    if datagrams > 0 {
                        lock(&self.server.silent).answered(&self.owner, *peer.ip(), datagrams);
                    }
                }
                None => continue,
            }
            if len > MAX_ANSWER {
                continue;
            }
            *lock(&self.used) = Instant::now();
            let datagram = Datagram {
                flow: self.flow,
                peer,
                data: buf[..len].to_vec(),
            };
            let mut path = lock(&self.path);
            if !path.down.take(len) {
                continue;
            }
            let packet = path.end.send(&datagram, Instant::now());
            self.server.send_to_device(&mut path, &packet);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Caller {
        flow: u16,
        socket: UdpSocket,
        end: CallEnd,
        relay: SocketAddr,
    }

    impl Caller {
        async fn new(open: &OpenPath) -> Self {
            Self {
                flow: 1,
                socket: UdpSocket::bind("127.0.0.1:0").await.unwrap(),
                end: CallEnd::device(&open.path),
                relay: SocketAddr::from(([127, 0, 0, 1], open.path.port)),
            }
        }

        async fn send(&mut self, peer: SocketAddrV4, data: &[u8]) {
            let datagram = Datagram {
                flow: self.flow,
                peer,
                data: data.to_vec(),
            };
            let packet = self.end.send(&datagram, Instant::now());
            self.socket.send_to(&packet, self.relay).await.unwrap();
        }

        async fn receive(&mut self) -> Option<Vec<Datagram>> {
            let mut buf = [0; PACKET_BUFFER];
            let received = self.socket.recv_from(&mut buf);
            let received = tokio::time::timeout(Duration::from_millis(300), received).await;
            let (len, _) = received.ok()?.unwrap();
            Some(self.end.receive(&mut buf[..len]).unwrap().datagrams)
        }
    }

    async fn server(allow_loopback: bool) -> Arc<CallServer> {
        let policy = EgressPolicy {
            allow_loopback,
            ..EgressPolicy::default()
        };
        CallServer::start("127.0.0.1:0", &policy, Some("8.8.4.4"))
            .await
            .unwrap()
    }

    async fn peer() -> (UdpSocket, SocketAddrV4) {
        loop {
            let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let SocketAddr::V4(addr) = socket.local_addr().unwrap() else {
                unreachable!()
            };
            if is_call_port(addr.port()) {
                return (socket, addr);
            }
        }
    }

    /// Counts the datagrams that arrive until none do.
    async fn count(socket: &UdpSocket) -> usize {
        let mut buf = [0; PACKET_BUFFER];
        let mut count = 0;
        while tokio::time::timeout(Duration::from_millis(200), socket.recv_from(&mut buf))
            .await
            .is_ok()
        {
            count += 1;
        }
        count
    }

    #[tokio::test]
    async fn carries_a_call_and_nobody_elses_datagrams() {
        let server = server(true).await;
        let open = server.open(&Owner::Session(1)).unwrap();
        let mut caller = Caller::new(&open).await;
        let (friend, friend_addr) = peer().await;
        caller.send(friend_addr, b"hello").await;
        let mut buf = [0; 99];
        let (len, relay) = friend.recv_from(&mut buf).await.unwrap();
        assert_eq!(&buf[..len], b"hello");

        let (stranger, _) = peer().await;
        stranger.send_to(b"let me in", relay).await.unwrap();
        friend.send_to(b"hi", relay).await.unwrap();
        let got = caller.receive().await.unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].peer, &got[0].data[..]), (friend_addr, &b"hi"[..]));
        assert_eq!(caller.receive().await, None);
    }

    #[tokio::test]
    async fn stops_writing_to_someone_who_does_not_answer() {
        let server = server(true).await;
        let (victim, victim_addr) = peer().await;
        // Neither another app socket nor another session starts the count over.
        for session in 0..3 {
            let open = server.open(&Owner::Session(session)).unwrap();
            let mut caller = Caller::new(&open).await;
            for n in 0..150 {
                caller.flow = n % 3;
                caller.send(victim_addr, b"flood").await;
                tokio::task::yield_now().await;
            }
        }
        assert_eq!(count(&victim).await, UNANSWERED as usize);
    }

    #[tokio::test]
    async fn private_addresses_and_abused_ports_are_out_of_reach() {
        let server = server(false).await;
        let open = server.open(&Owner::Session(1)).unwrap();
        let mut caller = Caller::new(&open).await;
        let (inside, inside_addr) = peer().await;
        caller.send(inside_addr, b"secret?").await;
        assert_eq!(count(&inside).await, 0);
        let shared = lock(&server.paths).by_id[&open.path.id].clone();
        let mut path = lock(&shared);
        for bad in [
            "169.254.169.254:5000",
            "10.0.0.1:5000",
            "8.8.8.8:53",
            "8.8.8.8:11211",
            "8.8.4.4:5000",
        ] {
            let datagram = Datagram {
                flow: 1,
                peer: bad.parse().unwrap(),
                data: vec![1],
            };
            assert!(
                server.forward(&shared, &mut path, &datagram).is_err(),
                "{bad}"
            );
        }
        assert!(path.flows.is_empty());
    }

    #[tokio::test]
    async fn a_new_address_gets_little_until_it_proves_itself() {
        let server = server(true).await;
        let open = server.open(&Owner::Session(1)).unwrap();
        let mut caller = Caller::new(&open).await;
        let (friend, friend_addr) = peer().await;
        caller.send(friend_addr, b"hello").await;
        let mut buf = [0; 99];
        let (_, relay) = friend.recv_from(&mut buf).await.unwrap();
        let shared = lock(&server.paths).by_id[&open.path.id].clone();
        let proven = || lock(&shared).device.as_ref().unwrap().proven;
        for _ in 0..2 {
            assert!(!proven());
            let hello = caller.end.hello(Instant::now());
            caller.socket.send_to(&hello, caller.relay).await.unwrap();
            // The answer brings a challenge, which the next packet responds to.
            caller.receive().await;
        }
        assert!(proven());

        // The next packets seem to come from someone who asked for nothing.
        let (victim, _) = peer().await;
        for _ in 0..2 {
            let packet = caller.end.hello(Instant::now());
            victim.send_to(&packet, caller.relay).await.unwrap();
        }
        for _ in 0..50 {
            friend.send_to(&[1; 1200], relay).await.unwrap();
            tokio::task::yield_now().await;
        }
        let packets = count(&victim).await;
        assert!(packets <= 2, "{packets} packets");
        assert!(!proven());
    }

    #[tokio::test]
    async fn one_person_gets_a_few_paths_and_closed_ones_count_no_more() {
        let server = server(true).await;
        let (greedy, other) = (Owner::Pass("a".to_string()), Owner::Session(1));
        let mut paths: Vec<_> = (0..MAX_PATHS_PER_OWNER)
            .map(|_| server.open(&greedy).unwrap())
            .collect();
        assert!(server.open(&greedy).is_none());
        assert!(server.open(&other).is_some());
        paths.pop();
        assert!(server.open(&greedy).is_some());
        drop(paths);
        assert!(lock(&server.paths).by_id.is_empty());
        assert!(lock(&server.paths).by_owner.is_empty());
    }
}
