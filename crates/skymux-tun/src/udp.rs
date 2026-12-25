//! App UDP traffic, sent from a socket of SkyMux's own: straight to its destination, or through the
//! relay's path for calls.

use crate::packet;
use anyhow::{anyhow, Result};
use ring::rand::{SecureRandom, SystemRandom};
use skymux_client::{is_call_server_port, AppTraffic, Call, CallFlow};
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

/// How long the network has to show that it lets an app's datagrams through by itself.
const PROOF_TIME: Duration = Duration::from_secs(3);
/// How long the relay has to bring something after the network did, or the app would wait for a relay
/// that can't reach the other end.
const RELAY_TIME: Duration = Duration::from_secs(1);
/// Answers kept until it has.
const MAX_HELD: usize = 32;
/// How often it has to show that again.
const CHECK_EVERY: Duration = Duration::from_secs(5);
/// Questions in a row that may stay without a direct answer. On the worst links one in eight does.
const MAX_UNANSWERED: u32 = 5;
/// When silence of the relay makes a call ask directly, to find out whether the network is gone too.
const DOUBT: Duration = Duration::from_secs(3);
const ASK_EVERY: Duration = Duration::from_secs(1);
/// How long the relay may be silent if nobody answers such questions.
const RELAY_SILENT: Duration = Duration::from_secs(5);
/// A destination that the app has not written to for this long is no longer part of the call.
const IN_USE: Duration = Duration::from_secs(10);

/// Marks the messages with which call apps find a way to each other (STUN, RFC 8489).
const STUN_COOKIE: [u8; 4] = [0x21, 0x12, 0xa4, 0x42];
const STUN_HEAD: usize = 20;

/// Whether a datagram is a STUN question, which every call begins with and repeats every few seconds.
fn is_question(data: &[u8]) -> bool {
    data.len() >= STUN_HEAD
        && data[0] & 0xc1 == 0
        && data[1] & 0x10 == 0
        && data[4..8] == STUN_COOKIE
}

/// An app socket's way through the relay, which repairs what the link loses.
///
/// Some airlines forbid calls and block them. The relay must not become a way around that, so it
/// carries only what the network lets through anyway: the first datagrams go out both ways, and the
/// relay's answers count once an answer came directly too. From then on a question goes out directly
/// every few seconds. Without direct answers everything goes directly, as if there were no relay.
#[derive(Default)]
struct Proof {
    /// When the flow began.
    since: Option<Instant>,
    next_check: Option<Instant>,
    peers: HashMap<SocketAddrV4, Peer>,
    /// When the first direct answer came.
    answered: Option<Instant>,
    /// The relay has brought something.
    relay_works: bool,
    held: Vec<(SocketAddrV4, Vec<u8>)>,
    doubt: Option<Doubt>,
}

/// What to do about a relay that is silent.
#[derive(Debug, PartialEq)]
enum Silence {
    /// Stay on it, and ask these questions directly.
    Wait(Vec<(SocketAddrV4, Vec<u8>)>),
    /// This socket moves on without it. Others may know better.
    Leave,
    /// The network works and the relay doesn't, so all calls leave it.
    Broken,
}

/// The relay has been silent for a while.
struct Doubt {
    asked: Option<Instant>,
    /// When the first direct answer came since then.
    answered: Option<Instant>,
}

/// Someone the app writes to.
struct Peer {
    first: Instant,
    last: Instant,
    /// It answered directly.
    proven: bool,
    /// Questions it was asked directly since then.
    unanswered: u32,
    asked: Instant,
    /// The number of SkyMux's own last question, and whether it answers those.
    own: [u8; 12],
    answers_own: bool,
}

impl Peer {
    /// Asks for one's own address, which needs no password.
    fn question(&mut self) -> Vec<u8> {
        self.own = random();
        let mut question = vec![0, 1, 0, 0];
        question.extend(STUN_COOKIE);
        question.extend(self.own);
        question
    }
}

impl Proof {
    fn proven(&self) -> impl Iterator<Item = &Peer> {
        self.peers.values().filter(|peer| peer.proven)
    }

    /// Servers of call apps are what a network would block, so each has to answer by itself. Other
    /// people's phones often can't, because their own router expects only the relay.
    fn allows(&self, peer: SocketAddrV4) -> bool {
        self.peers.get(&peer).is_some_and(|p| p.proven)
            || !is_call_server_port(peer.port()) && self.proven().next().is_some()
    }

    /// When to [`check`](Self::check).
    fn due(&self) -> Option<Instant> {
        let proof = self.since? + PROOF_TIME;
        let relay = self.answered.filter(|_| !self.relay_works);
        let first = relay.map_or(proof, |at| proof.min(at + RELAY_TIME));
        Some(self.next_check.unwrap_or(first))
    }

    /// Returns questions to ask directly, or `None` if it is time to give up on the relay.
    fn check(&mut self, now: Instant) -> Option<Vec<(SocketAddrV4, Vec<u8>)>> {
        if !self.relay_works || self.proven().next().is_none() {
            return None;
        }
        self.next_check = Some(now + CHECK_EVERY);
        let in_use = |peer: &Peer| peer.proven && now - peer.last < IN_USE;
        let any_in_use = self.peers.values().any(in_use);
        // While the relay is silent too, the network is gone rather than closed to calls.
        let counts = self.doubt.is_none();
        let mut questions = Vec::new();
        for (addr, peer) in &mut self.peers {
            // In a call between two phones, only the server they met at may have answered.
            if !peer.proven || any_in_use && !in_use(peer) {
                continue;
            }
            if peer.unanswered >= MAX_UNANSWERED {
                return None;
            }
            peer.unanswered += u32::from(peer.answers_own && counts);
            questions.push((*addr, peer.question()));
        }
        Some(questions)
    }

    /// Call it with how long the relay has been silent. A call can rarely change its way: the servers
    /// it goes through know it by its address. So it stays while the network is gone too.
    fn relay_silent(&mut self, silence: Duration, now: Instant) -> Silence {
        if silence < DOUBT {
            self.doubt = None;
            return Silence::Wait(Vec::new());
        }
        let doubt = self.doubt.get_or_insert(Doubt {
            asked: None,
            answered: None,
        });
        let network_works = doubt.answered.is_some_and(|at| now - at >= RELAY_TIME);
        let due = doubt.asked.is_none_or(|at| now - at >= ASK_EVERY);
        if due {
            doubt.asked = Some(now);
        }
        if silence >= RELAY_SILENT {
            if network_works {
                return Silence::Broken;
            }
            // A socket that nobody has answered yet has its own limit, `PROOF_TIME`.
            if self.proven().next().is_some() && !self.proven().any(|p| p.answers_own) {
                return Silence::Leave;
            }
        }
        let asked = self.peers.iter_mut().filter(|(_, p)| due && p.answers_own);
        Silence::Wait(asked.map(|(addr, p)| (*addr, p.question())).collect())
    }

    /// Notes that something goes to `peer` through the relay. Returns whether it has to go out
    /// directly too.
    fn sending(&mut self, peer: SocketAddrV4, data: &[u8], now: Instant) -> bool {
        self.since.get_or_insert(now);
        if self.peers.len() >= MAX_PEERS && !self.peers.contains_key(&peer) {
            self.peers
                .retain(|_, peer| peer.proven || now - peer.last < IN_USE);
        }
        let peer = self.peers.entry(peer).or_insert(Peer {
            first: now,
            last: now,
            proven: false,
            unanswered: 0,
            asked: now,
            own: [0; 12],
            answers_own: false,
        });
        peer.last = now;
        if !peer.proven {
            return now - peer.first < PROOF_TIME;
        }
        let ask = is_question(data) && now - peer.asked >= CHECK_EVERY;
        if ask {
            peer.asked = now;
            peer.unanswered += u32::from(self.doubt.is_none());
        }
        ask
    }

    /// Takes an answer from the relay, and returns it if the app may have it.
    fn arrived(&mut self, peer: SocketAddrV4, data: Vec<u8>) -> Option<Vec<u8>> {
        self.relay_works = true;
        self.doubt = None;
        if self.allows(peer) {
            return Some(data);
        }
        if self.held.len() < MAX_HELD {
            self.held.push((peer, data));
        }
        None
    }

    /// Notes that `peer` answered directly, and returns what the app may have now.
    fn answered(
        &mut self,
        peer: SocketAddrV4,
        data: &[u8],
        now: Instant,
    ) -> Vec<(SocketAddrV4, Vec<u8>)> {
        let Some(peer) = self.peers.get_mut(&peer) else {
            return Vec::new();
        };
        self.answered.get_or_insert(now);
        if let Some(doubt) = &mut self.doubt {
            doubt.answered.get_or_insert(now);
        }
        peer.proven = true;
        peer.unanswered = 0;
        peer.answers_own |= data.get(8..STUN_HEAD) == Some(&peer.own);
        let held = std::mem::take(&mut self.held);
        let (allowed, held) = held.into_iter().partition(|(peer, _)| self.allows(*peer));
        self.held = held;
        allowed
    }
}

fn random() -> [u8; 12] {
    let mut bytes = [0; 12];
    // Without random numbers the answer is still told apart from others by its sender.
    let _ = SystemRandom::new().fill(&mut bytes);
    bytes
}

fn v4(addr: SocketAddr) -> Option<SocketAddrV4> {
    match addr {
        SocketAddr::V4(addr) => Some(addr),
        SocketAddr::V6(_) => None,
    }
}

/// Where a flow's next event comes from.
enum Event {
    FromApp(Datagram),
    Direct(SocketAddr, usize),
    Relay(SocketAddrV4, Vec<u8>),
    RelayGone,
    ProofDue,
    Look,
    Nothing,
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
    // Until the first datagram, nobody knows whether this is a call.
    let mut relayed = None;
    let mut is_new = true;
    let mut buf = vec![0u8; 64 * 1024];
    let mut meter = CallMeter::new(traffic.clone());
    let mut last_packet = Instant::now();
    loop {
        let proof_due = relayed
            .as_ref()
            .and_then(|(_, proof): &(CallFlow, Proof)| proof.due());
        let event = tokio::select! {
            datagram = outgoing.recv() => match datagram {
                Some(datagram) => Event::FromApp(datagram),
                None => return Ok(()),
            },
            received = socket.recv_from(&mut buf) => match received {
                Ok((len, from)) => Event::Direct(from, len),
                Err(_) => Event::Nothing,
            },
            arrived = async { relayed.as_mut().expect("checked below").0.receive().await },
                if relayed.is_some() => match arrived {
                Some((peer, data)) => Event::Relay(peer, data),
                None => Event::RelayGone,
            },
            () = tokio::time::sleep_until(proof_due.unwrap_or(last_packet)), if proof_due.is_some() => Event::ProofDue,
            () = tokio::time::sleep_until(last_packet + IDLE) => return Ok(()),
            () = tokio::time::sleep(CALL_ENDS), if meter.call.is_some() => Event::Look,
        };
        // What the app gets now, by the real address that it came from.
        let mut answers: Vec<(SocketAddr, Vec<u8>)> = Vec::new();
        match event {
            Event::FromApp(datagram) => {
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
                last_packet = Instant::now();
                meter.count(1, 0);
                if std::mem::take(&mut is_new) && is_question(&datagram.data) {
                    relayed = traffic.call_flow().map(|flow| (flow, Proof::default()));
                }
                let mut directly = true;
                if let (Some((flow, proof)), Some(peer)) = (&mut relayed, v4(real)) {
                    if traffic.relay_carries_call_to(peer) {
                        if flow.send(peer, &datagram.data) {
                            directly = proof.sending(peer, &datagram.data, last_packet);
                            match proof.relay_silent(flow.silence(), last_packet) {
                                Silence::Wait(questions) => ask(&socket, questions).await,
                                verdict => {
                                    if verdict == Silence::Broken {
                                        flow.give_up();
                                    }
                                    relayed = None;
                                    directly = true;
                                }
                            }
                        } else {
                            relayed = None;
                        }
                    }
                }
                if directly {
                    // Errors belong to one destination or one moment, not to the flow.
                    let _ = socket.send_to(&datagram.data, real).await;
                }
            }
            Event::Direct(from, len) => match (&mut relayed, v4(from)) {
                // Only from places the app has written to, as a home router would allow.
                (Some((_, proof)), Some(peer)) if traffic.relay_carries_call_to(peer) => {
                    if seen_by_real.contains_key(&from) {
                        let allowed = proof
                            .answered(peer, &buf[..len], Instant::now())
                            .into_iter();
                        answers.extend(allowed.map(|(peer, data)| (peer.into(), data)));
                    }
                }
                _ => answers.push((from, buf[..len].to_vec())),
            },
            Event::Relay(peer, data) => {
                let (_, proof) = relayed.as_mut().expect("it sent this");
                answers.extend(proof.arrived(peer, data).map(|data| (peer.into(), data)));
            }
            Event::RelayGone => relayed = None,
            Event::ProofDue => {
                let (_, proof) = relayed.as_mut().expect("it is due");
                match proof.check(Instant::now()) {
                    Some(questions) => ask(&socket, questions).await,
                    None => relayed = None,
                }
            }
            Event::Look => meter.count(0, 0),
            Event::Nothing => {}
        }
        for (from, data) in answers {
            if let Some(seen_as) = seen_by_real.get(&from) {
                last_packet = Instant::now();
                meter.count(0, 1);
                if let Some(packet) = packet::udp(*seen_as, app, &data) {
                    replies.send(packet).await?;
                }
            }
        }
    }
}

async fn ask(socket: &UdpSocket, questions: Vec<(SocketAddrV4, Vec<u8>)>) {
    for (peer, question) in questions {
        let _ = socket.send_to(&question, peer).await;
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
pub(crate) async fn ask_dns(servers: &[SocketAddr], query: &[u8]) -> Option<Vec<u8>> {
    for server in servers {
        let answer = tokio::time::timeout(DNS_TIMEOUT, ask_one(*server, query)).await;
        if let Ok(Ok(answer)) = answer {
            return Some(answer);
        }
    }
    None
}

async fn ask_one(server: SocketAddr, query: &[u8]) -> io::Result<Vec<u8>> {
    let any: IpAddr = match server {
        SocketAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        SocketAddr::V6(_) => std::net::Ipv6Addr::UNSPECIFIED.into(),
    };
    let socket = UdpSocket::bind((any, 0)).await?;
    socket.connect(server).await?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::Range;

    const SERVER: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(93, 184, 216, 34), 3478);
    const PERSON: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(93, 184, 216, 35), 40_000);

    fn question() -> Vec<u8> {
        let mut question = vec![0, 1, 0, 0];
        question.extend(STUN_COOKIE);
        question.extend([9; 12]);
        question
    }

    #[test]
    fn the_relay_gives_nothing_that_the_network_blocks() {
        let now = Instant::now();
        let mut proof = Proof::default();
        assert!(
            proof.sending(SERVER, &question(), now),
            "asked directly too"
        );
        assert_eq!(proof.arrived(SERVER, vec![1]), None);
        assert_eq!(proof.due(), Some(now + PROOF_TIME));
        // Some other server is not blocked, which doesn't open this one.
        let other = SocketAddrV4::new(*PERSON.ip(), 19302);
        proof.sending(other, &question(), now);
        assert!(proof.answered(other, &[], now).is_empty());
        assert_eq!(proof.arrived(SERVER, vec![2]), None);

        let mut blocked = Proof::default();
        blocked.sending(SERVER, &question(), now);
        blocked.arrived(SERVER, vec![1]);
        assert!(blocked.check(now + PROOF_TIME).is_none());

        let mut unreachable = Proof::default();
        unreachable.sending(SERVER, &question(), now);
        unreachable.answered(SERVER, &[], now);
        assert_eq!(unreachable.due(), Some(now + RELAY_TIME));
        assert!(unreachable.check(now + RELAY_TIME).is_none());
    }

    #[test]
    fn a_call_uses_the_relay_once_the_network_lets_it_through() {
        let now = Instant::now();
        let mut proof = Proof::default();
        proof.sending(SERVER, &question(), now);
        proof.arrived(SERVER, vec![1]);
        assert_eq!(proof.answered(SERVER, &[], now), [(SERVER, vec![1])]);
        assert!(
            !proof.sending(SERVER, b"sound", now),
            "no longer sent twice"
        );
        assert_eq!(proof.arrived(SERVER, vec![2]), Some(vec![2]));
        // The other person's router lets only the relay in.
        assert!(proof.sending(PERSON, &question(), now));
        assert_eq!(proof.arrived(PERSON, vec![3]), Some(vec![3]));
        assert!(!proof.sending(PERSON, &question(), now + PROOF_TIME));
    }

    /// Runs a call for a minute. Returns when it left the relay, in seconds. The network blocks it
    /// after `blocked` seconds.
    fn call(app_asks: bool, server_answers_own: bool, blocked: u64) -> Option<u64> {
        let start = Instant::now();
        let mut proof = Proof::default();
        proof.sending(SERVER, &question(), start);
        proof.arrived(SERVER, vec![1]);
        proof.answered(SERVER, &question(), start);
        for second in 1..60 {
            let now = start + Duration::from_secs(second);
            let mut answers = Vec::new();
            if app_asks && proof.sending(SERVER, &question(), now) {
                answers.push(question());
            }
            proof.sending(SERVER, b"sound", now);
            if proof.due().unwrap() <= now {
                let Some(questions) = proof.check(now) else {
                    return Some(second);
                };
                if server_answers_own {
                    answers.extend(questions.into_iter().map(|(_, question)| question));
                }
            }
            if second < blocked {
                for answer in answers {
                    proof.answered(SERVER, &answer, now);
                }
            }
        }
        None
    }

    #[test]
    fn a_call_leaves_the_relay_when_the_network_blocks_it_later() {
        for (app_asks, server_answers_own) in [(true, true), (true, false), (false, true)] {
            assert_eq!(call(app_asks, server_answers_own, 99), None);
            let left = call(app_asks, server_answers_own, 20).unwrap();
            assert!((25..=50).contains(&left), "{left}");
        }
        // Some servers answer only the app.
        assert_eq!(call(false, false, 99), None);
    }

    /// The relay falls silent. `network` says when questions are answered directly, in seconds after
    /// that, and `relay_back` when the relay is heard again. Returns when the call left the relay.
    fn silent(answers_own: bool, network: Range<u64>, relay_back: u64) -> Option<u64> {
        let start = Instant::now();
        let mut proof = Proof::default();
        proof.sending(SERVER, &question(), start);
        proof.arrived(SERVER, vec![1]);
        proof.answered(SERVER, &question(), start);
        if answers_own {
            let (_, asked) = proof.check(start).unwrap().remove(0);
            proof.answered(SERVER, &asked, start);
        }
        for tick in 0..100 * 5 {
            let gone = Duration::from_millis(200 * tick);
            let (now, second) = (start + gone, gone.as_secs());
            let silence = if second < relay_back {
                gone
            } else {
                Duration::ZERO
            };
            let mut questions = Vec::new();
            if proof.due().unwrap() <= now {
                match proof.check(now) {
                    Some(due) => questions.extend(due),
                    None => return Some(second),
                }
            }
            match proof.relay_silent(silence, now) {
                Silence::Wait(due) => questions.extend(due),
                verdict => {
                    assert_eq!(verdict == Silence::Broken, answers_own);
                    return Some(second);
                }
            }
            if answers_own && network.contains(&second) {
                for (server, question) in questions {
                    proof.answered(server, &question, now);
                }
            }
        }
        None
    }

    #[test]
    fn a_call_stays_on_the_relay_while_the_network_is_gone_too() {
        assert_eq!(silent(true, 8..999, 8), None);
        assert_eq!(silent(true, 60..999, 60), None);
        // Only the relay is gone.
        assert_eq!(silent(true, 0..999, 999), Some(5));
        // It didn't come back with the network.
        assert_eq!(silent(true, 20..999, 999), Some(21));
        // Nobody can tell.
        assert_eq!(silent(false, 0..0, 999), Some(5));
        // The network came back without letting calls through.
        let left = silent(true, 0..0, 30).unwrap();
        assert!((50..=65).contains(&left), "{left}");
        // A new socket can't tell anything about the relay, so other calls keep it.
        let (now, gone) = (Instant::now(), Duration::from_secs(8));
        let mut new = Proof::default();
        new.sending(SERVER, &question(), now);
        assert_eq!(new.relay_silent(gone, now), Silence::Wait(Vec::new()));
        assert!(new.check(now + PROOF_TIME).is_none());
    }

    #[test]
    fn only_calls_begin_with_a_question() {
        assert!(is_question(&question()));
        assert!(!is_question(&question()[..19]));
        let mut answer = question();
        answer[0] = 1;
        assert!(!is_question(&answer));
        assert!(!is_question(&[0; 40]));
    }
}
