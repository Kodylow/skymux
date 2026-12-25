//! The relay's end of a session: the streams of one device, shared by its carriers.
//!
//! A stream lives as long as its device, not as long as any carrier. When all carriers are gone it
//! waits a while for the device to come back.

use crate::app::App;
use crate::calls::{CallServer, OpenPath};
use crate::config::RelayConfig;
use crate::owner::{Owner, SealedStreams};
use crate::people::{People, Person};
use crate::room::{Room, MAX_BYTES};
use crate::sisters::{KnownExits, Sisters};
use bytes::Bytes;
use skymux_proto::budget::Held;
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
/// How often the relay looks again whether it still has room for a device that is gone.
const CHECK_ROOM_EVERY: Duration = Duration::from_secs(5);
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
    /// Its place among the streams that its person may have.
    _place: Held,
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
    /// Who its device belongs to.
    person: Person,
    /// Which way its websites were reached. Never shared between devices: it says where someone was.
    pub(crate) exits: KnownExits,
    /// Bytes that may still come from sisters before the device has taken what came before.
    pub(crate) detour_room: Arc<Semaphore>,
}

impl Session {
    fn new(config: &RelayConfig, people: &People, owner: Option<&Owner>) -> Arc<Self> {
        static NEXT_NUMBER: AtomicU64 = AtomicU64::new(0);
        let number = NEXT_NUMBER.fetch_add(1, Ordering::Relaxed);
        let person = people.person(owner.unwrap_or(&Owner::Session(number)));
        let memory = person.memory.clone();
        Arc::new(Self {
            number,
            outbox: Outbox::sharing(MAX_MEMORY, config.priority_scheduling, memory),
            streams: Mutex::default(),
            probed: Default::default(),
            calls: Mutex::default(),
            heard_at: Mutex::new(Instant::now()),
            away_after: config.away_after,
            person,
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

    pub(crate) fn person(&self) -> Option<String> {
        self.person.name.clone()
    }

    /// Whether the device has lost its connection, as far as anyone can tell. One that is merely
    /// quiet, or whose app stopped reading, has acknowledged everything it got.
    pub(crate) fn is_away(&self) -> bool {
        let heard_at = *self.heard_at.lock().unwrap_or_else(PoisonError::into_inner);
        heard_at.elapsed() >= self.away_after
            && (!self.has_carriers() || self.outbox.is_overdue(self.away_after))
    }

    /// Counts what moved between a device and a website, and waits if that was more than its person may
    /// have at full speed.
    pub(crate) async fn pace(&self, bytes: usize) {
        if let Some(traffic) = &self.person.traffic {
            traffic.pace(bytes).await;
        }
    }

    fn has_carriers(&self) -> bool {
        self.lock().carriers != [0; 2]
    }

    /// How many streams it has, and the bytes that wait in the relay for either end of them.
    fn size(&self) -> (usize, usize) {
        let from_sisters = MAX_MEMORY.saturating_sub(self.detour_room.available_permits());
        let streams = self.lock();
        let uploads = streams.live.values().map(|l| l.stream.recv.buffered());
        let bytes = self.outbox.memory() + from_sisters + uploads.sum::<usize>();
        (streams.live.len(), bytes)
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
        let mut place = Held::new(self.person.streams.clone());
        if streams.live.len() >= max_streams || place.is_full() {
            return Opened::Refused;
        }
        place.add(1);
        let stream = Arc::new(RelayStream {
            id: sid,
            send: self.outbox.stream_for(purpose, sid, limit, None),
            recv: RecvHalf::sharing(DEFAULT_STREAM_WINDOW.into(), self.person.uploads.clone()),
            outbox: self.outbox.clone(),
        });
        let live = Live {
            stream: stream.clone(),
            task: None,
            _place: place,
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

    /// The stream to end before more of an upload is taken, if the person has too much waiting for
    /// websites: the one with the most. On a session of a sister relay it may be somebody else's.
    pub(crate) fn upload_to_end(&self, stream: &RelayStream) -> Option<u32> {
        if !stream.recv.is_full() {
            return None;
        }
        let streams = self.lock();
        let most = streams
            .live
            .values()
            .max_by_key(|l| l.stream.recv.buffered());
        most.map(|live| live.stream.id)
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
#[derive(Default)]
pub(crate) struct Sessions {
    by_id: Mutex<HashMap<[u8; 16], Arc<Session>>>,
    pub(crate) sealed: SealedStreams,
    pub(crate) calls: Option<Arc<CallServer>>,
    pub(crate) sisters: Option<Arc<Sisters>>,
    pub(crate) app: Option<Arc<dyn App>>,
    /// What it keeps for devices that are gone for longer than [`SHORT_GRACE`], and what it reads
    /// for those that are away. See [`crate::savings`].
    pub(crate) kept: Arc<Room>,
    people: People,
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
            kept: Arc::new(Room::new(config.kept_stream_limit(), MAX_BYTES)),
            people: People::new(config.website_limit()),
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

    /// Adds a carrier of `owner` to the session it names, which belongs to whoever began it. Returns `None` if the device knew that session but
    /// this relay does not.
    pub(crate) fn join(
        self: &Arc<Self>,
        join: Join,
        owner: Option<&Owner>,
        config: &Arc<RelayConfig>,
    ) -> Option<Membership> {
        let mut sessions = self.lock();
        if join.known && !sessions.contains_key(&join.session) {
            return None;
        }
        let session = sessions
            .entry(join.session)
            .or_insert_with(|| {
                let session = Session::new(config, &self.people, owner);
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
        let until = Instant::now() + grace;
        runtime.spawn(async move {
            let is_gone = || {
                let streams = session.lock();
                streams.carriers == [0; 2] && streams.departures == departure
            };
            tokio::time::sleep(grace.min(SHORT_GRACE)).await;
            // Given back as soon as this ends, also because the device returned.
            let mut place = self.kept.enter(session.person());
            while is_gone() && Instant::now() < until {
                let (streams, bytes) = session.size();
                if streams == 0 || !place.resize(streams, bytes) {
                    break;
                }
                let next = Instant::now() + CHECK_ROOM_EVERY;
                tokio::time::sleep_until(next.min(until)).await;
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
    pub(crate) fn private(
        sessions: &Sessions,
        owner: Option<&Owner>,
        config: &RelayConfig,
    ) -> Self {
        let session = Session::new(config, &sessions.people, owner);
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

#[cfg(test)]
mod tests {
    use super::*;
    use skymux_proto::budget::Budget;

    const JOIN: Join = Join {
        session: [7; 16],
        lane: 1,
        known: false,
        network: Network::Main,
    };

    #[tokio::test(start_paused = true)]
    async fn a_quiet_device_is_not_away_until_something_stays_unacknowledged() {
        let sessions = Arc::new(Sessions::default());
        let config = Arc::new(RelayConfig::default());
        let member = sessions.join(JOIN, None, &config).unwrap();
        let session = member.session.clone();
        tokio::time::advance(config.away_after * 3).await;
        assert!(!session.is_away(), "connected and quiet");

        let mut frames = Vec::new();
        session.outbox.send(Frame::rst(1));
        assert!(session.outbox.next(1, &mut frames).await);
        assert!(!session.is_away(), "it just went out");
        tokio::time::advance(config.away_after).await;
        assert!(session.is_away());
        session
            .outbox
            .acknowledge(&Frame::ack(1, frames.len() as u64));
        assert!(!session.is_away());
        drop(member);
        assert!(session.is_away(), "no connection is left");
    }

    #[tokio::test(start_paused = true)]
    async fn one_person_with_many_sessions_leaves_memory_for_others() {
        const CHUNK: usize = 1000;
        let sessions = Arc::new(Sessions {
            people: People::with(
                Budget::new(12 * CHUNK, usize::MAX, 0),
                Budget::new(1000, 1000, 0),
            ),
            ..Sessions::default()
        });
        let config = Arc::new(RelayConfig::default());
        let open = |id: u8, pass: &str| {
            let owner = Owner::Pass(pass.to_string());
            let join = Join {
                session: [id; 16],
                ..JOIN
            };
            let member = sessions.join(join, Some(&owner), &config).unwrap();
            let opened = member.session.open(1, 1 << 20, Purpose::Ordinary, &config);
            let Opened::New(stream) = opened else {
                panic!("refused");
            };
            (member, stream)
        };
        let may_write = async |stream: &RelayStream| {
            let ready = stream.send.ready();
            tokio::time::timeout(Duration::from_secs(1), ready)
                .await
                .is_ok()
        };
        let greedy = [open(1, "greedy"), open(2, "greedy")];
        let mut taken = 0;
        while may_write(&greedy[taken % 2].1).await {
            let chunk = Bytes::from(vec![0; CHUNK]);
            greedy[taken % 2].1.send.write(chunk).unwrap();
            taken += 1;
        }
        assert_eq!(taken, 6, "half of what there is");
        assert!(!greedy[0].1.recv.is_full(), "downloads end no upload");

        let (_member, other) = open(3, "other");
        assert!(may_write(&other).await);
        assert!(!other.recv.is_full());
        greedy[0].0.session.end(1);
        assert!(may_write(&greedy[1].1).await);
    }

    #[tokio::test]
    async fn a_full_person_loses_the_largest_upload_and_no_other_stream() {
        const CHUNK: usize = 1000;
        let sessions = Arc::new(Sessions {
            people: People::with(
                Budget::new(12 * CHUNK, usize::MAX, 0),
                Budget::new(1000, 1000, 0),
            ),
            ..Sessions::default()
        });
        let config = Arc::new(RelayConfig::default());
        let owner = Owner::Sister;
        let member = sessions.join(JOIN, Some(&owner), &config).unwrap();
        let session = &member.session;
        let [stuck, click] = [1, 2].map(|sid| {
            let opened = session.open(sid, 1 << 20, Purpose::Ordinary, &config);
            let Opened::New(stream) = opened else {
                panic!("refused");
            };
            stream
        });
        let chunk = || Bytes::from(vec![0; CHUNK]);
        click.recv.data(0, chunk()).unwrap();
        let mut taken = 0;
        while session.upload_to_end(&click).is_none() {
            assert!(taken < 12, "never full");
            stuck.recv.data((taken * CHUNK) as u64, chunk()).unwrap();
            taken += 1;
        }
        assert_eq!(session.upload_to_end(&click), Some(1));
        session.end(1);
        drop(stuck);
        assert_eq!(session.upload_to_end(&click), None, "there is room again");
    }

    #[tokio::test(start_paused = true)]
    async fn a_device_that_is_gone_takes_room_until_it_returns() {
        let sessions = Arc::new(Sessions {
            kept: Arc::new(Room::new(4, MAX_BYTES)),
            ..Sessions::default()
        });
        let config = Arc::new(RelayConfig::default());
        let owner = Owner::Device("phone".to_string());
        let leave = |id: u8, streams: u32| {
            let join = Join {
                session: [id; 16],
                ..JOIN
            };
            let member = sessions.join(join, Some(&owner), &config).unwrap();
            for sid in 1..=streams {
                let opened = member.session.open(sid, 0, Purpose::Ordinary, &config);
                assert!(matches!(opened, Opened::New(_)));
            }
        };
        let is_known = |id: u8| sessions.lock().contains_key(&[id; 16]);
        leave(1, 1);
        leave(2, 2);
        tokio::time::sleep(SHORT_GRACE - Duration::from_secs(1)).await;
        assert!(is_known(1) && is_known(2), "both may be gone for a minute");
        tokio::time::sleep(CHECK_ROOM_EVERY * 2).await;
        assert!(is_known(1));
        assert!(!is_known(2), "more than this person's share");

        let free = || sessions.kept.enter(owner.person()).resize(1, 0);
        assert!(!free());
        let join = Join {
            session: [1; 16],
            lane: 2,
            known: true,
            ..JOIN
        };
        let _member = sessions.join(join, Some(&owner), &config).unwrap();
        tokio::time::sleep(CHECK_ROOM_EVERY * 2).await;
        assert!(free());
        assert!(is_known(1));
    }
}
