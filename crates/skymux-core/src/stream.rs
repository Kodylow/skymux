use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use anyhow::Result;
use bytes::Bytes;
use skymux_proto::flow::{Received, RecvHalf, WindowTuner};
use skymux_proto::session::{Outbox, SendHalf};
use skymux_proto::{Frame, Network, Purpose, DEFAULT_STREAM_WINDOW, MAX_CHUNK_LEN};
use tokio::sync::oneshot;

use crate::tally::{Asking, Counter, Tally};

#[derive(Debug)]
pub enum StreamEvent {
    Data(Bytes),
    EdgeResp(Bytes),
    EdgeRespZstd(Bytes),
    Fin,
    Rst,
}

/// A stream that moved this much without a long pause is a transfer, and worth waiting for when the
/// connection is lost. Anything less is a page or a message, which is better asked for again.
const TRANSFER: u64 = 512 * 1024;
const LONG_PAUSE: Duration = Duration::from_secs(10);

/// What a stream has been used for lately.
#[derive(Default)]
struct Use {
    /// Bytes moved since the last long pause.
    moved: u64,
    moved_at: Option<Instant>,
    /// The app sent something and has heard nothing since.
    awaits_reply: bool,
}

impl Use {
    fn note(&mut self, bytes: usize, awaits_reply: bool) {
        let now = Instant::now();
        if self.moved_at.is_none_or(|at| now - at >= LONG_PAUSE) {
            self.moved = 0;
        }
        self.moved += bytes as u64;
        self.moved_at = Some(now);
        self.awaits_reply = awaits_reply;
    }
}

/// What the carriers need to know of a stream.
pub(crate) struct Stream {
    pub(crate) recv: RecvHalf,
    pub(crate) send: SendHalf,
    /// Told `true` once the relay reached the destination, and `false` if it says that nothing was
    /// sent there. Dropped when the stream ends otherwise, because then nobody knows.
    opened: Mutex<Option<oneshot::Sender<bool>>>,
    asking: Mutex<Asking>,
    lately: Mutex<Use>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Stream {
    pub(crate) fn set_opened(&self, reached: bool) {
        if let Some(tx) = lock(&self.opened).take() {
            let _ = tx.send(reached);
        }
    }

    /// Whether an app waits for something small enough to ask for again.
    fn awaits_answer(&self) -> bool {
        let lately = lock(&self.lately);
        lately.awaits_reply && lately.moved < TRANSFER
    }
}

/// How many times longer than its shortest a round trip takes in a queue that others keep full, and
/// by how many milliseconds at least.
const CROWDED: u32 = 3;
const CROWDED_MS: u32 = 150;

/// Every open stream of a pool, by id, and the outbox they send through.
pub(crate) struct StreamTable {
    streams: Mutex<HashMap<u32, Arc<Stream>>>,
    next_id: AtomicU32,
    pub(crate) outbox: Arc<Outbox>,
    /// The lowest round trip of any carrier of each network, which leaves out time spent in queues.
    min_rtt_ms: [AtomicU32; 2],
    /// The latest one, whatever carrier it was on.
    last_rtt_ms: [AtomicU32; 2],
    pub(crate) counter: Counter,
}

impl StreamTable {
    pub(crate) fn new(outbox: Arc<Outbox>) -> Self {
        Self {
            streams: Mutex::default(),
            next_id: AtomicU32::new(1),
            outbox,
            min_rtt_ms: [AtomicU32::new(u32::MAX), AtomicU32::new(u32::MAX)],
            last_rtt_ms: [AtomicU32::new(0), AtomicU32::new(0)],
            counter: Counter::default(),
        }
    }

    pub(crate) fn next_id(&self) -> u32 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    pub(crate) fn note_rtt(&self, network: Network, sample_ms: u64) {
        let sample = sample_ms.max(1) as u32;
        self.min_rtt_ms[network as usize].fetch_min(sample, Ordering::Relaxed);
        self.last_rtt_ms[network as usize].store(sample, Ordering::Relaxed);
    }

    /// A new network may be slower.
    pub(crate) fn forget_rtt(&self, network: Network) {
        self.min_rtt_ms[network as usize].store(u32::MAX, Ordering::Relaxed);
    }

    pub(crate) fn main_rtt(&self) -> Option<Duration> {
        let ms = self.min_rtt_ms[Network::Main as usize].load(Ordering::Relaxed);
        (ms != u32::MAX).then(|| Duration::from_millis(ms.into()))
    }

    pub(crate) fn tally(&self) -> Option<Tally> {
        // A stream holds `asking` while it counts, so let go of them all before reading the count.
        let asked: Vec<_> = lock(&self.streams)
            .values()
            .filter_map(|s| lock(&s.asking).since())
            .collect();
        self.counter.read(&asked)
    }

    /// What a receive window has to cover. Of the slower network, because a stream waits for what
    /// is on it.
    fn window_rtt(&self) -> Duration {
        let known = self.min_rtt_ms.iter().zip(&self.last_rtt_ms);
        let known = known.map(|(min, last)| {
            let (min, last) = (min.load(Ordering::Relaxed), last.load(Ordering::Relaxed));
            // Our own queue never gets this long, because the sender sees to that. Others keep one
            // like this full, and only what is in it brings a share of the link.
            let crowded = min != u32::MAX && last / CROWDED >= min && last - min >= CROWDED_MS;
            if crowded {
                last
            } else {
                min
            }
        });
        let slowest = known.filter(|ms| *ms != u32::MAX).max();
        Duration::from_millis(slowest.unwrap_or(600).into())
    }

    /// Opens a stream with the frame that `request` makes for its id. The receiver learns whether
    /// the relay reached the destination, or nothing if the stream ends in another way.
    pub(crate) fn open(
        self: &Arc<Self>,
        purpose: Purpose,
        request: impl FnOnce(u32) -> Frame,
    ) -> (MuxStream, oneshot::Receiver<bool>) {
        let id = self.next_id();
        let (opened, reached) = oneshot::channel();
        let window = DEFAULT_STREAM_WINDOW.into();
        // Held until the stream is in the table. A relay close by can answer before that, and what
        // arrives for an unknown stream is thrown away.
        let mut streams = lock(&self.streams);
        let stream = Arc::new(Stream {
            recv: RecvHalf::new(window),
            send: self
                .outbox
                .stream_for(purpose, id, window, Some(request(id))),
            opened: Mutex::new(Some(opened)),
            asking: Mutex::new(Asking::No),
            lately: Mutex::default(),
        });
        streams.insert(id, stream.clone());
        drop(streams);
        let stream = MuxStream {
            id,
            stream,
            table: self.clone(),
            tuner: WindowTuner::default(),
            max_window: u32::MAX,
            fin_sent: false,
            over: false,
        };
        (stream, reached)
    }

    pub(crate) fn get(&self, id: u32) -> Option<Arc<Stream>> {
        lock(&self.streams).get(&id).cloned()
    }

    /// How many streams are open, and how many of those have no reply yet.
    pub(crate) fn count(&self) -> (usize, usize) {
        let streams = lock(&self.streams);
        let unanswered = streams.values().filter(|s| !s.recv.has_started()).count();
        (streams.len(), unanswered)
    }

    /// Ends a stream early. Its reader sees `Rst` after what already arrived.
    pub(crate) fn reset(&self, id: u32) {
        let stream = lock(&self.streams).remove(&id);
        if let Some(stream) = stream {
            lock(&stream.opened).take();
            stream.recv.reset();
            stream.send.close();
        }
    }

    /// Ends the streams that an app waits for, except large transfers.
    pub(crate) fn reset_waiting(&self) {
        let waiting: Vec<u32> = lock(&self.streams)
            .iter()
            .filter(|(_, stream)| stream.awaits_answer())
            .map(|(id, _)| *id)
            .collect();
        for id in waiting {
            self.reset(id);
            self.outbox.send(Frame::rst(id));
        }
    }

    pub(crate) fn reset_all(&self) {
        let ids: Vec<u32> = lock(&self.streams).keys().copied().collect();
        for id in ids {
            self.reset(id);
        }
    }
}

/// A connection to a destination through the relay. It uses every carrier and outlives them all.
pub struct MuxStream {
    id: u32,
    stream: Arc<Stream>,
    table: Arc<StreamTable>,
    tuner: WindowTuner,
    max_window: u32,
    fin_sent: bool,
    /// Nothing more to receive, and nothing to tell the relay.
    over: bool,
}

impl MuxStream {
    pub fn stream_id(&self) -> u32 {
        self.id
    }

    /// How much may be on its way here, or have arrived without being received, to keep up with the
    /// link.
    pub fn wanted_window(&self) -> u32 {
        self.tuner.target()
    }

    /// Keeps the window at `bytes` even if the link could fill more. A new stream has
    /// [`DEFAULT_STREAM_WINDOW`], and no window ever shrinks.
    pub fn limit_window(&mut self, bytes: u32) {
        self.max_window = bytes;
    }

    /// Notes that whoever opened this waits for an answer from now on.
    pub(crate) fn asks(&self) {
        lock(&self.stream.asking).asks();
    }

    pub fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Option<StreamEvent>> {
        // Asking for more tells the relay that the previous data was handled, so a caller that
        // stops asking pauses only this stream.
        if let Some(limit) = self
            .stream
            .recv
            .update_due(self.tuner.target().min(self.max_window))
        {
            self.table.outbox.send(Frame::window_update(self.id, limit));
        }
        let event = std::task::ready!(self.stream.recv.poll_next(cx));
        Poll::Ready(event.map(|event| match event {
            Received::Data(data) => {
                let rtt = self.table.window_rtt();
                self.tuner.consume(data.len(), rtt, Instant::now());
                lock(&self.stream.asking).receives(data.len(), &self.table.counter);
                lock(&self.stream.lately).note(data.len(), false);
                StreamEvent::Data(data)
            }
            Received::Fin => {
                self.over = self.fin_sent;
                StreamEvent::Fin
            }
            Received::Rst => {
                self.over = true;
                lock(&self.stream.asking).fails(&self.table.counter);
                StreamEvent::Rst
            }
        }))
    }

    /// Receives the next event. Cancel safe.
    pub async fn recv(&mut self) -> Option<StreamEvent> {
        std::future::poll_fn(|cx| self.poll_recv(cx)).await
    }

    /// Tells when this stream may send, without borrowing it.
    pub fn send_room(&self) -> SendRoom {
        SendRoom(self.stream.clone())
    }

    /// Tells whether an app waits for this stream, without borrowing it.
    pub fn watch(&self) -> StreamWatch {
        StreamWatch(self.stream.clone())
    }

    /// Sends data, waiting for room when the carriers or the relay have fallen behind.
    pub async fn send_data(&mut self, data: &[u8]) -> Result<()> {
        self.asks();
        for chunk in data.chunks(MAX_CHUNK_LEN) {
            self.stream.send.ready().await;
            self.stream.send.write(Bytes::copy_from_slice(chunk))?;
            lock(&self.stream.lately).note(chunk.len(), true);
        }
        Ok(())
    }

    pub fn send_fin(&mut self) {
        if !self.fin_sent && !self.over {
            self.fin_sent = true;
            self.stream.send.finish();
        }
    }

    pub fn send_rst(&mut self) {
        if !self.over {
            self.over = true;
            self.table.reset(self.id);
            self.table.outbox.send(Frame::rst(self.id));
        }
    }
}

/// See [`MuxStream::watch`].
pub struct StreamWatch(Arc<Stream>);

impl StreamWatch {
    pub(crate) fn awaits_answer(&self) -> bool {
        self.0.awaits_answer()
    }
}

/// See [`MuxStream::send_room`].
pub struct SendRoom(Arc<Stream>);

impl SendRoom {
    /// Waits until there is room for more data, or the stream is over. Wait for it before reading
    /// data to send, so that a paused upload does not stop the caller from receiving.
    pub async fn ready(&self) {
        self.0.send.ready().await;
    }
}

impl Drop for MuxStream {
    fn drop(&mut self) {
        // The relay keeps a stream until its destination is done or it hears this.
        self.send_rst();
        self.table.reset(self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_answer_that_comes_at_once_finds_its_stream() {
        let table = Arc::new(StreamTable::new(Outbox::new(usize::MAX, true)));
        let (tell, found) = std::sync::mpsc::channel();
        let relay = table.clone();
        let _stream = table.open(Purpose::Ordinary, |id| {
            // The relay answers before the opener gets any further.
            std::thread::spawn(move || tell.send(relay.get(id).is_some()));
            let early = found.recv_timeout(Duration::from_millis(100));
            assert_ne!(early, Ok(false), "the answer would be thrown away");
            Frame::open(id, "example.com", 443, Purpose::Ordinary)
        });
    }

    #[tokio::test]
    async fn giving_up_on_answers_spares_transfers_and_quiet_connections() {
        let table = Arc::new(StreamTable::new(Outbox::new(usize::MAX, true)));
        let request = |id| Frame::open(id, "example.com", 443, Purpose::Ordinary);
        let open = || table.open(Purpose::Ordinary, request).0;
        let (mut page, mut upload, mut chat) = (open(), open(), open());
        let quiet = open();
        page.send_data(b"GET /").await.unwrap();
        lock(&upload.stream.lately).note(TRANSFER as usize, true);
        upload.send_data(b"more").await.unwrap();
        chat.send_data(b"hello").await.unwrap();
        let answer = Bytes::from_static(b"hi");
        table.get(chat.id).unwrap().recv.data(0, answer).unwrap();
        assert!(matches!(chat.recv().await, Some(StreamEvent::Data(_))));

        table.reset_waiting();
        assert!(matches!(page.recv().await, Some(StreamEvent::Rst)));
        for kept in [&upload, &chat, &quiet] {
            assert!(table.get(kept.id).is_some());
        }
    }

    #[tokio::test]
    async fn only_a_refusal_says_that_nothing_was_sent() {
        let table = Arc::new(StreamTable::new(Outbox::new(1 << 20, false)));
        let open = || {
            table.open(Purpose::Ordinary, |id| {
                Frame::open(id, "site", 443, Purpose::Ordinary)
            })
        };

        let (stream, reached) = open();
        table.get(stream.stream_id()).unwrap().set_opened(false);
        table.reset(stream.stream_id());
        assert_eq!(reached.await, Ok(false));

        let (_stream, reached) = open();
        table.reset_all();
        assert!(reached.await.is_err(), "a lost session says nothing");
    }
}
