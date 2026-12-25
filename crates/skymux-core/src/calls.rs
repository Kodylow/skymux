//! The device's end of the path that calls take to the relay. See [`skymux_proto::calls`].

use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use skymux_proto::calls::{CallEnd, CallPath, Datagram, MAX_DATAGRAM};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// When to ask again whether the path works, after asking the first time.
const RETRIES: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
];
/// After sending nothing for this long, a call waits anew for the relay.
const PAUSE: Duration = Duration::from_secs(5);
/// Datagrams waiting for an app. Half a second of a video call.
const QUEUE: usize = 128;
const PACKET_BUFFER: usize = 2048;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

type Arrivals = mpsc::Sender<(SocketAddrV4, Vec<u8>)>;

struct State {
    end: CallEnd,
    /// `None` until the relay has answered on the present network.
    socket: Option<Arc<UdpSocket>>,
    flows: HashMap<u16, Arrivals>,
    next_flow: u16,
    /// When the relay was last heard from, or when a call began to send after a pause.
    heard: Instant,
    sent: Instant,
}

impl State {
    fn stop(&mut self) {
        self.socket = None;
        self.flows.clear();
    }
}

/// A path the relay offered. Dropping it closes it, and calls on it move on without.
pub(crate) struct CallLink {
    state: Arc<Mutex<State>>,
    task: JoinHandle<()>,
}

impl Drop for CallLink {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn connect(relay: SocketAddr) -> std::io::Result<UdpSocket> {
    let any = match relay {
        SocketAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        SocketAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
    };
    let socket = UdpSocket::bind(any).await?;
    socket.connect(relay).await?;
    Ok(socket)
}

impl CallLink {
    /// Finds out whether `path` works, and uses it if so. `relay` is where the carriers connect.
    pub(crate) fn open(path: &CallPath, relay: SocketAddr) -> Self {
        let now = Instant::now();
        let state = Arc::new(Mutex::new(State {
            end: CallEnd::device(path),
            socket: None,
            flows: HashMap::new(),
            next_flow: 0,
            heard: now,
            sent: now,
        }));
        let relay = SocketAddr::new(relay.ip(), path.port);
        let task = tokio::spawn(run(state.clone(), relay));
        Self { state, task }
    }

    /// Leaves the present network. Calls that were on the path go on without it, because the next
    /// network has not shown yet that it allows them.
    pub(crate) fn stop(&self) {
        self.task.abort();
        lock(&self.state).stop();
    }

    /// Tries the path on another network.
    pub(crate) fn move_to(&mut self, relay: SocketAddr, port: u16) {
        self.stop();
        let relay = SocketAddr::new(relay.ip(), port);
        self.task = tokio::spawn(run(self.state.clone(), relay));
    }

    /// Gives an app socket a place on the path. `None` while it does not work.
    pub(crate) fn flow(&self) -> Option<CallFlow> {
        let mut state = lock(&self.state);
        state.socket.as_ref()?;
        let (tx, arrivals) = mpsc::channel(QUEUE);
        let id = (0..=u16::MAX)
            .map(|n| state.next_flow.wrapping_add(n))
            .find(|id| !state.flows.contains_key(id))?;
        state.next_flow = id.wrapping_add(1);
        state.flows.insert(id, tx);
        Some(CallFlow {
            id,
            state: self.state.clone(),
            arrivals,
        })
    }
}

async fn run(state: Arc<Mutex<State>>, relay: SocketAddr) {
    let Ok(socket) = connect(relay).await.map(Arc::new) else {
        return;
    };
    let mut retries = RETRIES.iter();
    let hello = || {
        let packet = lock(&state).end.hello(Instant::now());
        let socket = &socket;
        async move { socket.send(&packet).await }
    };
    let _ = hello().await;
    let mut buf = vec![0; PACKET_BUFFER];
    loop {
        let works = lock(&state).socket.is_some();
        let received = tokio::select! {
            received = socket.recv(&mut buf) => received,
            () = tokio::time::sleep(*retries.as_slice().first().unwrap_or(&Duration::ZERO)), if !works => {
                if retries.next().is_none() {
                    // This network or relay carries no UDP. Another network may.
                    return;
                }
                let _ = hello().await;
                continue;
            }
        };
        let Ok(len) = received else {
            // Nobody listens there, or not yet.
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        let mut st = lock(&state);
        let Some(arrived) = st.end.receive(&mut buf[..len]) else {
            continue;
        };
        st.heard = Instant::now();
        if st.socket.is_none() {
            st.socket = Some(socket.clone());
        }
        if arrived.challenged || !arrived.hello && st.end.owes_report(Instant::now()) {
            // The app may send nothing for a while that could carry it.
            let report = st.end.hello(Instant::now());
            let _ = socket.try_send(&report);
        }
        for Datagram { flow, peer, data } in arrived.datagrams {
            if let Some(app) = st.flows.get(&flow) {
                // An app that does not keep up loses datagrams, as on any network.
                let _ = app.try_send((peer, data));
            }
        }
    }
}

/// One app socket's place on the path.
pub struct CallFlow {
    id: u16,
    state: Arc<Mutex<State>>,
    arrivals: mpsc::Receiver<(SocketAddrV4, Vec<u8>)>,
}

impl CallFlow {
    /// Sends a datagram to `peer`. Returns false if the path can't take it, because it is broken or
    /// the datagram is too long.
    pub fn send(&self, peer: SocketAddrV4, data: &[u8]) -> bool {
        if data.len() > MAX_DATAGRAM {
            return false;
        }
        let now = Instant::now();
        let mut state = lock(&self.state);
        let Some(socket) = state.socket.clone() else {
            return false;
        };
        if now - state.sent >= PAUSE {
            state.heard = now;
        }
        state.sent = now;
        let datagram = Datagram {
            flow: self.id,
            peer,
            data: data.to_vec(),
        };
        let packet = state.end.send(&datagram, now);
        let _ = socket.try_send(&packet);
        true
    }

    /// How long the call has been sending without hearing from the relay, which answers four times a
    /// second.
    pub fn silence(&self) -> Duration {
        let state = lock(&self.state);
        state.sent.saturating_duration_since(state.heard)
    }

    /// Takes all calls off the path, because it is broken although the network works.
    pub fn give_up(&self) {
        lock(&self.state).stop();
    }

    /// The next datagram for the app and who sent it. `None` once the path is closed, broken or on
    /// another network. Cancel safe.
    pub async fn receive(&mut self) -> Option<(SocketAddrV4, Vec<u8>)> {
        self.arrivals.recv().await
    }
}

impl Drop for CallFlow {
    fn drop(&mut self) {
        lock(&self.state).flows.remove(&self.id);
    }
}
