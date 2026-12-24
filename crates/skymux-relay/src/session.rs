//! The relay's end of a session: the streams of one device, shared by its carriers.
//!
//! A stream lives as long as its device, not as long as any carrier. When all carriers are gone it
//! waits a while for the device to come back.

use crate::app::App;
use crate::calls::{CallServer, OpenPath};
use crate::config::RelayConfig;
use crate::owner::{Owner, SealedStreams};
use crate::sisters::{KnownExits, Sisters};
use bytes::Bytes;
use skymux_proto::flow::RecvHalf;
use skymux_proto::session::{Outbox, SendHalf};
use skymux_proto::{Frame, FrameType, Join, Network, Purpose, DEFAULT_STREAM_WINDOW};
use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::task::AbortHandle;
use tokio::time::Instant;

/// Most bytes kept for one session, so a client that never acknowledges anything cannot fill the
/// relay's memory.
const MAX_MEMORY: usize = 64 * 1024 * 1024;
/// Carriers a new session needs before the relay finds out how fast the link is.
const PROBE_AT: usize = 4;
/// After a device has been gone for this long, its streams only stay if there is room for them.
const SHORT_GRACE: Duration = Duration::from_secs(60);
/// Streams kept for devices that have been gone for longer than that, over all of them.
const MAX_HELD: usize = 4096;
/// Most bytes that all streams together save up for devices that are away. See [`crate::stream`].
const MAX_SAVED: usize = 128 * 1024 * 1024;
/// Ended streams remembered in one session. See [`Streams::has_ended`].
const MAX_ENDED: usize = 4096;

pub(crate) struct RelayStream {
    pub(crate) id: u32,
    pub(crate) send: SendHalf,
    pub(crate) recv: RecvHalf,
    outbox: Arc<Outbox>,
}

impl RelayStream {
    /// Sends a frame about this stream, ahead of data.
    pub(crate) fn control(&self, frame: Frame) {
        self.outbox.send(frame);
    }

    /// Lets the device send more, if enough was used up to be worth a frame.
    pub(crate) fn open_window(&self) {
        if let Some(limit) = self.recv.update_due(DEFAULT_STREAM_WINDOW) {
            self.control(Frame::window_update(self.id, limit));
        }
    }
}

struct Live {
    stream: Arc<RelayStream>,
    task: Option<AbortHandle>,
}

#[derive(Default)]
struct Streams {
    live: HashMap<u32, Live>,
    ended: BTreeSet<u32>,
    /// Every stream up to here counts as ended.
    ended_below: u32,
    /// For each network.
    carriers: [usize; 2],
    /// How often the last carrier has left.
    departures: u64,
}

impl Streams {
    /// A request to open a stream can arrive twice. Acting on it again could repeat a request
    /// that the destination already handled, so an ended stream stays ended.
    fn has_ended(&self, sid: u32) -> bool {
        sid <= self.ended_below || self.ended.contains(&sid)
    }
}

pub(crate) enum Opened {
    /// Connect it to its destination, then call [`Session::run`].
    New(Arc<RelayStream>),
    /// A second copy of a request that was already handled.
    Known,
    Refused,
}

pub(crate) struct Session {
    /// Tells it apart from every other session of this relay.
    pub(crate) number: u64,
    pub(crate) outbox: Arc<Outbox>,
    streams: Mutex<Streams>,
    /// For each network.
    probed: [AtomicBool; 2],
    /// Where its calls go, once it was offered.
    calls: Mutex<Option<OpenPath>>,
    /// When anything last arrived from the device.
    heard_at: Mutex<Instant>,
    away_after: Duration,
    /// Which way its websites were reached. Never shared between devices: it says where someone was.
    pub(crate) exits: KnownExits,
    /// Bytes that may still come from sisters before the device has taken what came before.
    pub(crate) detour_room: Arc<Semaphore>,
}

impl Session {
    fn new(config: &RelayConfig) -> Arc<Self> {
        static NEXT_NUMBER: AtomicU64 = AtomicU64::new(0);
        Arc::new(Self {
            number: NEXT_NUMBER.fetch_add(1, Ordering::Relaxed),
            outbox: Outbox::new(MAX_MEMORY, config.priority_scheduling),
            streams: Mutex::default(),
            probed: Default::default(),
            calls: Mutex::default(),
            heard_at: Mutex::new(Instant::now()),
            away_after: config.away_after,
            exits: KnownExits::default(),
            detour_room: Arc::new(Semaphore::new(MAX_MEMORY)),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Streams> {
        self.streams.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Notes that something arrived from the device.
    pub(crate) fn heard(&self) {
        *self.heard_at.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
    }

    /// Whether the device has lost its connection, as far as anyone can tell.
    pub(crate) fn is_away(&self) -> bool {
        let heard_at = *self.heard_at.lock().unwrap_or_else(PoisonError::into_inner);
        heard_at.elapsed() >= self.away_after
    }

    /// Tells the device where to send its calls, once.
    pub(crate) fn offer_calls(&self, server: &Arc<CallServer>, owner: &Owner) {
        let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        if calls.is_none() {
            *calls = server.open(owner);
            if let Some(open) = &*calls {
                self.outbox.send(open.path.to_frame());
            }
        }
    }

    /// Tells the device what the relay has learned.
    pub(crate) fn teach(&self, lesson: Bytes) {
        if !lesson.is_empty() {
            self.outbox.send(Frame::new(FrameType::Lesson, 0, lesson));
        }
    }

    pub(crate) fn get(&self, sid: u32) -> Option<Arc<RelayStream>> {
        self.lock().live.get(&sid).map(|l| l.stream.clone())
    }

    pub(crate) fn has_ended(&self, sid: u32) -> bool {
        self.lock().has_ended(sid)
    }

    pub(crate) fn open(
        &self,
        sid: u32,
        limit: u64,
        purpose: Purpose,
        config: &RelayConfig,
    ) -> Opened {
        let mut streams = self.lock();
        if streams.live.contains_key(&sid) || streams.has_ended(sid) {
            return Opened::Known;
        }
        let max_streams =
            config.max_streams_per_carrier * streams.carriers.iter().sum::<usize>().max(1);
        if streams.live.len() >= max_streams {
            return Opened::Refused;
        }
        let stream = Arc::new(RelayStream {
            id: sid,
            send: self.outbox.stream_for(purpose, sid, limit, None),
            recv: RecvHalf::new(DEFAULT_STREAM_WINDOW.into()),
            outbox: self.outbox.clone(),
        });
        let live = Live {
            stream: stream.clone(),
            task: None,
        };
        streams.live.insert(sid, live);
        Opened::New(stream)
    }

    /// Runs `work` for a new stream, which ends with it.
    pub(crate) fn run(self: &Arc<Self>, sid: u32, work: impl Future<Output = ()> + Send + 'static) {
        let session = self.clone();
        let mut streams = self.lock();
        let Some(live) = streams.live.get_mut(&sid) else {
            return;
        };
        let task = tokio::spawn(async move {
            work.await;
            session.end(sid);
        });
        live.task = Some(task.abort_handle());
    }

    /// Ends a stream and closes its connection to the destination.
    pub(crate) fn end(&self, sid: u32) {
        let mut streams = self.lock();
        streams.ended.insert(sid);
        if streams.ended.len() > MAX_ENDED {
            streams.ended_below = streams.ended.pop_first().unwrap_or_default();
        }
        let Some(live) = streams.live.remove(&sid) else {
            return;
        };
        drop(streams);
        live.stream.send.close();
        live.stream.recv.reset();
        if let Some(task) = live.task {
            task.abort();
        }
    }

    fn end_all(&self) {
        let ids: Vec<u32> = self.lock().live.keys().copied().collect();
        for sid in ids {
            self.end(sid);
        }
    }
}

/// The sessions of all devices, by their secret id.
pub(crate) struct Sessions {
    by_id: Mutex<HashMap<[u8; 16], Arc<Session>>>,
    pub(crate) sealed: SealedStreams,
    pub(crate) calls: Option<Arc<CallServer>>,
    pub(crate) sisters: Option<Arc<Sisters>>,
    pub(crate) app: Option<Arc<dyn App>>,
    /// A permit for each stream that may wait longer for a device that is gone.
    held: Arc<Semaphore>,
    /// A permit for each byte that may be saved up for devices that are away.
    pub(crate) savings: Arc<Semaphore>,
}

impl Default for Sessions {
    fn default() -> Self {
        Self {
            by_id: Mutex::default(),
            sealed: SealedStreams::default(),
            calls: None,
            sisters: None,
            app: None,
            held: Arc::new(Semaphore::new(MAX_HELD)),
            savings: Arc::new(Semaphore::new(MAX_SAVED)),
        }
    }
}

impl Sessions {
    pub(crate) async fn new(
        config: &RelayConfig,
        app: Option<Arc<dyn App>>,
    ) -> anyhow::Result<Self> {
        let calls = match &config.calls_listen {
            Some(addr) => {
                let own = config.public_address.as_deref();
                Some(CallServer::start(addr, &config.egress_policy, own).await?)
            }
            None => None,
        };
        Ok(Self {
            calls,
            app,
            ..Self::default()
        })
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<[u8; 16], Arc<Session>>> {
        self.by_id.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Tells every device what the app learns from now on. Returns when it never will again.
    pub(crate) async fn teach_all(&self) {
        let Some(mut lessons) = self.app.as_ref().and_then(|app| app.lessons()) else {
            return;
        };
        while lessons.changed().await.is_ok() {
            let lesson = lessons.borrow_and_update().clone();
            for session in self.lock().values() {
                session.teach(lesson.clone());
            }
        }
    }

    /// Adds a carrier to the session it names. Returns `None` if the device knew that session but
    /// this relay does not.
    pub(crate) fn join(
        self: &Arc<Self>,
        join: Join,
        config: &Arc<RelayConfig>,
    ) -> Option<Membership> {
        let mut sessions = self.lock();
        if join.known && !sessions.contains_key(&join.session) {
            return None;
        }
        let session = sessions
            .entry(join.session)
            .or_insert_with(|| {
                let session = Session::new(config);
                if let Some(lessons) = self.app.as_ref().and_then(|app| app.lessons()) {
                    session.teach(lessons.borrow().clone());
                }
                session
            })
            .clone();
        let carriers = {
            let mut streams = session.lock();
            let carriers = &mut streams.carriers[join.network as usize];
            *carriers += 1;
            *carriers
        };
        session.outbox.open_lane(join.lane, join.network);
        let probed = &session.probed[join.network as usize];
        if carriers == PROBE_AT && !probed.swap(true, Ordering::Relaxed) {
            session.outbox.probe(join.network);
        }
        Some(Membership {
            session,
            lane: join.lane,
            network: join.network,
            joined: Some((self.clone(), join.session, config.stream_grace)),
        })
    }

    fn leave(
        self: Arc<Self>,
        id: [u8; 16],
        session: Arc<Session>,
        network: Network,
        grace: Duration,
    ) {
        // Without a runtime the relay is shutting down.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let departure = {
            let mut streams = session.lock();
            streams.carriers[network as usize] -= 1;
            if streams.carriers != [0; 2] {
                return;
            }
            streams.departures += 1;
            streams.departures
        };
        runtime.spawn(async move {
            let short = grace.min(SHORT_GRACE);
            tokio::time::sleep(short).await;
            let streams = session.lock().live.len() as u32;
            let held = self.held.clone().try_acquire_many_owned(streams);
            let is_gone = || {
                let streams = session.lock();
                streams.carriers == [0; 2] && streams.departures == departure
            };
            if held.is_ok() && streams > 0 && is_gone() {
                tokio::time::sleep(grace - short).await;
            }
            // Joining takes this lock too, so no carrier can slip in between.
            let mut sessions = self.lock();
            let current = sessions.get(&id).is_some_and(|s| Arc::ptr_eq(s, &session));
            if current && is_gone() {
                sessions.remove(&id);
                drop(sessions);
                session.end_all();
            }
        });
    }
}

/// A carrier's part in a session, given up when dropped.
pub(crate) struct Membership {
    pub(crate) session: Arc<Session>,
    pub(crate) lane: u32,
    network: Network,
    joined: Option<(Arc<Sessions>, [u8; 16], Duration)>,
}

impl Membership {
    /// A session for a carrier that joined none. It ends with the carrier.
    pub(crate) fn private(config: &RelayConfig) -> Self {
        let session = Session::new(config);
        session.outbox.open_lane(0, Network::Main);
        Self {
            session,
            lane: 0,
            network: Network::Main,
            joined: None,
        }
    }
}

impl Drop for Membership {
    fn drop(&mut self) {
        self.session.outbox.close_lane(self.lane);
        match self.joined.take() {
            Some((sessions, id, grace)) => {
                sessions.leave(id, self.session.clone(), self.network, grace)
            }
            None => self.session.end_all(),
        }
    }
}
