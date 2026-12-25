//! Random lives of one connection, checked against what TCP promises: every byte arrives once and in
//! order, both ends are orderly, and nothing is left over, whatever is lost, late, repeated or
//! stopped on the way.

use super::*;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::Arc;
use std::task::{Wake, Waker};

const LIVES: u64 = 200;
/// The app has at most this long to answer before a question is asked again, see `DEAD_APP`.
const BETWEEN_LOSSES: Duration = Duration::from_secs(150);

const RST: u8 = 4;

/// SplitMix64: small, and the same everywhere, so a failing seed can be run again.
struct Random(u64);

impl Random {
    fn below(&mut self, end: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % end
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }

    /// Mostly moments, sometimes minutes, seldom an hour.
    fn pause(&mut self) -> Duration {
        Duration::from_millis(match self.below(10) {
            0..=5 => self.below(50),
            6..=7 => self.below(5_000),
            8 => self.below(400_000),
            _ => self.below(4_000_000),
        })
    }
}

/// Knows whether a stream was woken. It is polled only then, so a missed wake shows as a hang.
struct Woken(AtomicBool);

impl Wake for Woken {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl Woken {
    fn take(&self) -> bool {
        self.0.swap(false, Ordering::SeqCst)
    }
}

/// One direction of the interface. The time a packet arrives, and its number to keep order.
#[derive(Default)]
struct Link {
    under_way: BinaryHeap<Reverse<(Instant, u64, Vec<u8>)>>,
    sent: u64,
    /// Nothing overtakes what is under way, as on a real interface.
    is_queue: bool,
    latest: Option<Instant>,
}

/// What can go wrong on the way, in percent. A busy interface loses packets at random. A quiet one
/// has room, so a lone packet is lost only now and then.
struct Trouble {
    percent: u64,
    last_loss: Option<Instant>,
}

impl Link {
    fn send(&mut self, packets: Vec<Vec<u8>>, trouble: &mut Trouble, random: &mut Random) {
        let now = Instant::now();
        let is_busy = packets.len() > 3;
        for packet in packets {
            let may_lose = is_busy || trouble.last_loss.is_none_or(|at| now - at > BETWEEN_LOSSES);
            if may_lose && random.chance(trouble.percent) {
                trouble.last_loss = Some(now);
                continue;
            }
            let copies = 1 + u64::from(random.chance(trouble.percent));
            for _ in 0..copies {
                let is_late = random.chance(trouble.percent);
                let late = random.below(if is_late { 1_500 } else { 2 });
                let mut at = now + Duration::from_millis(late);
                if self.is_queue {
                    at = at.max(self.latest.unwrap_or(at));
                    self.latest = Some(at);
                }
                self.sent += 1;
                self.under_way
                    .push(Reverse((at, self.sent, packet.clone())));
            }
        }
    }

    fn arrived(&mut self) -> Option<Vec<u8>> {
        let Reverse((at, ..)) = self.under_way.peek()?;
        if *at > Instant::now() {
            return None;
        }
        self.under_way.pop().map(|Reverse((.., packet))| packet)
    }

    fn next(&self) -> Option<Instant> {
        self.under_way.peek().map(|Reverse((at, ..))| *at)
    }
}

/// What one side does with its sending or receiving half.
struct Half {
    /// Bytes moved so far, of `total`. Each byte's value follows from its place.
    moved: usize,
    total: usize,
    over: bool,
    /// It does nothing before this.
    resume: Instant,
}

impl Half {
    fn new(total: usize) -> Self {
        Self {
            moved: 0,
            total,
            over: false,
            resume: Instant::now(),
        }
    }

    fn is_due(&self) -> bool {
        !self.over && self.resume <= Instant::now()
    }

    fn chunk(&self, random: &mut Random) -> Vec<u8> {
        let len = (self.total - self.moved).min(1 + random.below(60_000) as usize);
        (self.moved..self.moved + len).map(byte_at).collect()
    }

    fn check(&mut self, data: &[u8]) {
        for (i, &byte) in data.iter().enumerate() {
            assert_eq!(byte, byte_at(self.moved + i), "wrong byte or order");
        }
        self.moved += data.len();
        assert!(self.moved <= self.total, "more than was sent");
    }
}

fn byte_at(place: usize) -> u8 {
    (place ^ (place >> 8) ^ (place >> 16)) as u8
}

/// Runs one connection to its end. `vanishes` cuts the app off at a random moment.
async fn live(seed: u64, vanishes: bool) {
    let random = &mut Random(seed);
    let mut trouble = Trouble {
        percent: [0, 2, 10, 25][random.below(4) as usize],
        last_loss: None,
    };
    let stack = TcpStack::new(1500);
    let begin = Instant::now();
    let now = stack.lock().now();
    let mut app = App::new(FIRST_PORT, now);
    let (mut to_stack, mut to_app) = (Link::default(), Link::default());
    let is_queue = random.chance(50);
    (to_stack.is_queue, to_app.is_queue) = (is_queue, is_queue);
    let mut size = || {
        let most = [1, 3_000, 300_000][random.below(3) as usize];
        random.below(most) as usize
    };
    let (down, up) = (size(), size());
    let (mut site_sends, mut app_reads) = (Half::new(down), Half::new(down));
    let (mut app_sends, mut site_reads) = (Half::new(up), Half::new(up));
    let (can_read, can_write) = (
        Arc::new(Woken(AtomicBool::new(true))),
        Arc::new(Woken(AtomicBool::new(true))),
    );
    let (read_waker, write_waker) = (
        Waker::from(can_read.clone()),
        Waker::from(can_write.clone()),
    );
    let mut stream: Option<(TunReader, TunWriter)> = None;
    let vanish_at = vanishes.then(|| begin + random.pause() + Duration::from_millis(200));
    let mut stopped_until = begin;
    let mut unsent: Vec<u8> = Vec::new();
    let mut app_spoke = begin;
    let mut ended_at = None;
    let mut may_end = false;

    for _ in 0..1_000_000 {
        let now = Instant::now();
        let gone = vanish_at.is_some_and(|at| at <= now);
        let halves = [&app_reads, &app_sends, &site_reads, &site_sends];
        let mut wake_ups = Vec::from_iter(halves.map(|half| half.resume));
        wake_ups.extend(vanish_at);
        wake_ups.push(stopped_until);
        // Those in the past have had their effect.
        wake_ups.retain(|at| *at > now);

        // The engine, in the order of its loop: timers and sending first, then reading.
        if now >= stopped_until {
            let stopped_asking = has_stopped_asking(&stack);
            let was_open = is_open(&stack);
            let last_ack = state(&stack) == Some(State::LastAck);
            let mut out = VecDeque::new();
            let next = stack.poll(&mut out);
            wake_ups.extend(next.map(|delay| now + delay));
            if was_open && out.iter().any(|packet| packet[33] & RST != 0) {
                // An app is given up on only once it is silent for long. If it is still there, only
                // when the stack could do no more: the site has ended, or smoltcp forgot to ask.
                let silent = now - app_spoke;
                may_end = if stopped_asking {
                    silent >= Duration::from(DEAD_APP)
                } else {
                    // After both ends, only what an app acknowledges counts.
                    (gone || last_ack) && silent >= Duration::from(ASKED_APP)
                };
                assert!(may_end, "reset an app that spoke {silent:?} ago");
            }
            to_app.send(out.into(), &mut trouble, random);
            for _ in 0..64 {
                let Some(packet) = to_stack.arrived() else {
                    break;
                };
                let before = (state(&stack), unacknowledged(&stack));
                if let Some(connection) = stack.receive(packet, true) {
                    assert!(stream.is_none(), "opened twice");
                    stream = Some(connection.stream.into_halves());
                }
                if before.0 != Some(State::LastAck) || unacknowledged(&stack) < before.1 {
                    app_spoke = now;
                }
                wake_ups.push(now);
            }
            if random.below(3_000) == 0 {
                stopped_until = now + random.pause();
            }
        }

        // The site's side. Its halves are only polled when woken.
        if state(&stack) == Some(State::TimeWait) {
            // The same for a site that has already sent its end. It has ten seconds to read the rest.
            site_reads.resume = now;
        }
        if let Some((reader, writer)) = &mut stream {
            if site_reads.is_due() && can_read.take() {
                let mut data = vec![0; 1 + random.below(20_000) as usize];
                let mut data = ReadBuf::new(&mut data);
                let mut cx = Context::from_waker(&read_waker);
                match Pin::new(reader).poll_read(&mut cx, &mut data) {
                    Poll::Ready(Ok(())) if data.filled().is_empty() => {
                        assert_eq!(site_reads.moved, up, "upload cut short");
                        site_reads.over = true;
                    }
                    Poll::Ready(Ok(())) => {
                        site_reads.check(data.filled());
                        can_read.0.store(true, Ordering::SeqCst);
                        if random.chance(10) {
                            site_reads.resume = now + random.pause();
                        }
                    }
                    Poll::Ready(Err(e)) => {
                        assert!(may_end, "reset while the app was there: {e}");
                        return check_forgotten(&stack, stream);
                    }
                    Poll::Pending => {}
                }
                wake_ups.push(now);
            }
            if site_sends.is_due() && can_write.take() {
                if unsent.is_empty() {
                    unsent = site_sends.chunk(random);
                }
                let mut cx = Context::from_waker(&write_waker);
                if unsent.is_empty() {
                    assert!(Pin::new(writer).poll_shutdown(&mut cx).is_ready());
                    ended_at = Some(now);
                    site_sends.over = true;
                } else {
                    match Pin::new(writer).poll_write(&mut cx, &unsent) {
                        Poll::Ready(Ok(len)) => {
                            unsent.drain(..len);
                            site_sends.moved += len;
                            can_write.0.store(true, Ordering::SeqCst);
                            if random.chance(20) {
                                site_sends.resume = now + random.pause();
                            }
                        }
                        Poll::Ready(Err(e)) => {
                            assert!(may_end, "reset while the app was there: {e}");
                            return check_forgotten(&stack, stream);
                        }
                        Poll::Pending => {}
                    }
                }
                wake_ups.push(now);
            }
        }
        if site_reads.over && site_sends.over {
            stream = None;
        }

        // The app and its kernel.
        if gone {
            to_app.under_way.clear();
            if stack.lock().entries.is_empty() {
                return;
            }
            // From when it owes an answer, it is given up on in time.
            let waits_for_site = site_reads.resume.max(stopped_until).min(now);
            let since = now - ended_at.unwrap_or(now).max(app_spoke).max(waits_for_site);
            let limit = Duration::from(ASKED_APP) + Duration::from_secs(5);
            assert!(
                since < limit || !is_open(&stack),
                "still waits for an app that is gone"
            );
        } else {
            while let Some(packet) = to_app.arrived() {
                app.queues.incoming = Some(packet);
                app.interface
                    .poll(stack.lock().now(), &mut app.queues, &mut app.sockets);
            }
            if app.socket().state() == State::TimeWait {
                // smoltcp soon forgets what is unread then. A real kernel does not.
                app_reads.resume = now;
            }
            if app_reads.is_due() {
                let limit = 1 + random.below(30_000) as usize;
                let mut data = vec![0; limit];
                let socket = app.socket();
                match socket.recv_slice(&mut data) {
                    Ok(0) => {}
                    Ok(len) => {
                        app_reads.check(&data[..len]);
                        if random.chance(10) {
                            app_reads.resume = now + random.pause();
                        }
                        wake_ups.push(now);
                    }
                    Err(smoltcp::socket::tcp::RecvError::Finished) => {
                        assert_eq!(app_reads.moved, down, "download cut short");
                        app_reads.over = true;
                    }
                    Err(_) if app.socket().state() == State::SynSent => {}
                    Err(e) => {
                        assert!(may_end, "the app was reset: {e:?}");
                        return check_forgotten(&stack, stream);
                    }
                }
            }
            if app_sends.is_due() && app.socket().may_send() {
                let chunk = app_sends.chunk(random);
                if chunk.is_empty() {
                    app.socket().close();
                    app_sends.over = true;
                } else {
                    let len = app.socket().send_slice(&chunk).unwrap();
                    app_sends.moved += len;
                    if len > 0 {
                        wake_ups.push(now);
                    }
                    if len > 0 && random.chance(20) {
                        app_sends.resume = now + random.pause();
                    }
                }
            }
            let at = stack.lock().now();
            app.interface.poll(at, &mut app.queues, &mut app.sockets);
            let packets = std::mem::take(&mut app.queues.outgoing).into();
            to_stack.send(packets, &mut trouble, random);
            let delay = app.interface.poll_delay(at, &app.sockets);
            wake_ups.extend(delay.map(|delay| now + Duration::from(delay)));
            if app_reads.over && app_sends.over && stack.lock().entries.is_empty() {
                assert!(site_reads.over && site_sends.over);
                return;
            }
        }
        wake_ups.extend(to_stack.next().map(|at| at.max(stopped_until)));
        wake_ups.extend(to_app.next());
        // At least a moment passes, as in a real loop.
        let Some(next) = wake_ups.into_iter().min() else {
            assert!(may_end, "everyone waits for ever");
            return;
        };
        let moment = Duration::from_micros(100);
        tokio::time::advance((next - now).max(moment)).await;
    }
    panic!("never came to an end");
}

#[tokio::test(start_paused = true)]
async fn nothing_that_happens_on_the_way_changes_what_arrives() {
    for seed in 0..LIVES {
        live(seed, seed % 4 == 3).await;
    }
}

/// Whether an app owes an answer but smoltcp has no timer to ask again. That is right once the site
/// has ended and the app has not. Otherwise it is a fault of smoltcp 0.14: it forgets to ask when
/// the app's window closes while data is lost, and when the third repeated acknowledgement arrives
/// while only the end is missing.
fn has_stopped_asking(stack: &TcpStack) -> bool {
    let inner = &mut *stack.lock();
    let now = inner.now();
    inner.entries.values().any(|entry| {
        entry.owes_answer() && inner.interface.poll_delay(now, &entry.sockets).is_none()
    })
}

/// Of the first connection. A late copy of its first packet may open another, which comes to nothing.
fn state(stack: &TcpStack) -> Option<State> {
    stack.lock().entries.get(&0).map(Entry::state)
}

fn is_open(stack: &TcpStack) -> bool {
    state(stack).is_some_and(|state| state != State::Closed)
}

fn unacknowledged(stack: &TcpStack) -> usize {
    let mut inner = stack.lock();
    let entry = inner.entries.get_mut(&0);
    entry.map_or(0, |entry| entry.socket().send_queue())
}

/// Once its stream is dropped, nothing of a connection remains.
fn check_forgotten(stack: &Arc<TcpStack>, stream: Option<(TunReader, TunWriter)>) {
    drop(stream);
    stack.poll(&mut VecDeque::new());
    assert!(stack.lock().entries.is_empty(), "left behind");
}
