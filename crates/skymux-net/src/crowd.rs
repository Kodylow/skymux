//! Takes a fair share of a queue that other people keep full.
//!
//! BBR keeps as little on the way as the link could hold without a queue. That is right on a link
//! that loses packets, and on one of our own. Where someone else's downloads fill the queue at the
//! access point, a share of the link is a share of that queue, and BBR ends up with next to
//! nothing. Cubic fills the queue as they do.

use std::io::{self, IoSlice};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

/// Least time between two looks at a connection.
const LOOK_EVERY: Duration = Duration::from_millis(500);
/// Looks in a row that have to agree. A queue of BBR's own making passes sooner, as does a pause of
/// the radio.
#[cfg(any(target_os = "linux", test))]
const LOOKS: u32 = 3;
/// How many times longer than its shortest a round trip has to be. BBR alone adds at most 1.9 of
/// them while it starts up, and 1 later on.
#[cfg(any(target_os = "linux", test))]
const CROWDED: u32 = 3;
/// How much longer at least. Below this, a short queue is enough to reach `CROWDED`.
#[cfg(any(target_os = "linux", test))]
const MIN_WAIT: Duration = Duration::from_millis(150);
/// With a round trip below this many of the shortest, nobody fills the queue any more.
#[cfg(any(target_os = "linux", test))]
const EMPTY: u32 = 2;
/// Of 100 packets, more than this many sent again means that the link loses packets. There Cubic
/// would be several times slower.
#[cfg(any(target_os = "linux", test))]
const MAX_LOST: u32 = 2;

/// What the system knows about a connection.
#[derive(Clone, Copy, Default)]
#[cfg(any(target_os = "linux", test))]
struct Look {
    round_trip: Duration,
    shortest: Duration,
    /// Since it opened.
    packets: u32,
    sent_again: u32,
}

#[derive(Clone, Copy, PartialEq, Debug)]
#[cfg(any(target_os = "linux", test))]
enum Algorithm {
    Bbr,
    Cubic,
}

/// Decides which algorithm fits.
#[cfg(any(target_os = "linux", test))]
struct Crowd {
    using: Algorithm,
    last: Look,
    /// Looks in a row that spoke for the other one.
    against: u32,
}

#[cfg(any(target_os = "linux", test))]
impl Crowd {
    fn new() -> Self {
        Self {
            using: Algorithm::Bbr,
            last: Look::default(),
            against: 0,
        }
    }

    /// Returns the algorithm to change to.
    fn look(&mut self, look: Look) -> Option<Algorithm> {
        let packets = look.packets.wrapping_sub(self.last.packets);
        let lost = look.sent_again.wrapping_sub(self.last.sent_again);
        self.last = look;
        if packets == 0 {
            return None;
        }
        let other = match self.using {
            Algorithm::Bbr => {
                let waits = look.round_trip >= look.shortest * CROWDED
                    && look.round_trip >= look.shortest + MIN_WAIT;
                let loses = lost.saturating_mul(100) > packets.saturating_mul(MAX_LOST);
                (waits && !loses).then_some(Algorithm::Cubic)
            }
            Algorithm::Cubic => (look.round_trip < look.shortest * EMPTY).then_some(Algorithm::Bbr),
        };
        let Some(other) = other else {
            self.against = 0;
            return None;
        };
        self.against += 1;
        if self.against < LOOKS {
            return None;
        }
        self.against = 0;
        self.using = other;
        Some(other)
    }
}

#[derive(Default)]
struct Shared {
    started: AtomicBool,
    crowded: AtomicBool,
}

/// The other side of a [`CrowdStream`].
pub struct CrowdWatch(Arc<Shared>);

impl CrowdWatch {
    /// Has the connection look out for crowds from now on. Not before the other end has signed in,
    /// so that strangers cause no work.
    pub fn start(&self) {
        self.0.started.store(true, Ordering::Relaxed);
    }

    /// Whether the connection now competes with others for room in a queue.
    pub fn crowded(&self) -> bool {
        self.0.crowded.load(Ordering::Relaxed)
    }
}

/// A connection that changes to the algorithm that fits, whenever something is written to it.
pub struct CrowdStream {
    tcp: TcpStream,
    shared: Arc<Shared>,
    #[cfg(target_os = "linux")]
    crowd: Crowd,
    /// `None` once there is nothing to decide, because the system has no BBR for example.
    next_look: Option<Instant>,
}

impl CrowdStream {
    pub fn new(tcp: TcpStream) -> (Self, CrowdWatch) {
        let shared = Arc::<Shared>::default();
        let stream = Self {
            tcp,
            shared: shared.clone(),
            #[cfg(target_os = "linux")]
            crowd: Crowd::new(),
            next_look: Some(Instant::now()),
        };
        (stream, CrowdWatch(shared))
    }

    fn look_if_due(&mut self) {
        if !self.shared.started.load(Ordering::Relaxed) {
            return;
        }
        let now = Instant::now();
        if self.next_look.is_some_and(|at| at <= now) {
            self.next_look = self.look().map(|()| now + LOOK_EVERY);
        }
    }

    /// `None` if looking again is no use.
    #[cfg(target_os = "linux")]
    fn look(&mut self) -> Option<()> {
        let socket = socket2::SockRef::from(&self.tcp);
        if self.crowd.last.packets == 0 && !socket.tcp_congestion().ok()?.starts_with(b"bbr\0") {
            return None;
        }
        if let Some(other) = self.crowd.look(look(&socket)?) {
            let name: &[u8] = match other {
                Algorithm::Bbr => b"bbr",
                Algorithm::Cubic => b"cubic",
            };
            socket.set_tcp_congestion(name).ok()?;
            let crowded = other == Algorithm::Cubic;
            self.shared.crowded.store(crowded, Ordering::Relaxed);
        }
        Some(())
    }

    /// Only Linux lets a program choose BBR.
    #[cfg(not(target_os = "linux"))]
    fn look(&mut self) -> Option<()> {
        None
    }
}

impl AsyncRead for CrowdStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_read(cx, buf)
    }
}

impl AsyncWrite for CrowdStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.look_if_due();
        Pin::new(&mut self.tcp).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        self.look_if_due();
        Pin::new(&mut self.tcp).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.tcp.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_shutdown(cx)
    }
}

#[cfg(target_os = "linux")]
fn look(socket: &socket2::Socket) -> Option<Look> {
    use std::os::fd::AsRawFd;
    const IPPROTO_TCP: i32 = 6;
    const TCP_INFO: i32 = 11;
    /// Where `struct tcp_info` of the kernel keeps these, in steps of four bytes.
    const ROUND_TRIP: usize = 17;
    const SENT_AGAIN: usize = 25;
    const SHORTEST: usize = 37;
    const PACKETS: usize = 39;
    let mut info = [0u32; PACKETS + 1];
    let mut len = size_of_val(&info) as u32;
    // SAFETY: both pointers are to live buffers, and the kernel writes at most `len` bytes.
    let failed = unsafe {
        crate::socket::getsockopt_raw(
            socket.as_raw_fd(),
            IPPROTO_TCP,
            TCP_INFO,
            info.as_mut_ptr().cast(),
            &mut len,
        )
    };
    // Kernels before 4.6 know less.
    if failed != 0 || (len as usize) < size_of_val(&info) {
        return None;
    }
    Some(Look {
        round_trip: Duration::from_micros(info[ROUND_TRIP].into()),
        shortest: Duration::from_micros(info[SHORTEST].into()),
        packets: info[PACKETS],
        sent_again: info[SENT_AGAIN],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    /// Looks at a connection `times` times, with 100 more packets sent each time.
    fn watch(crowd: &mut Crowd, trip: u64, shortest: u64, lost: u32, times: u32) -> Algorithm {
        for _ in 0..times {
            let last = crowd.last;
            crowd.look(Look {
                round_trip: ms(trip),
                shortest: ms(shortest),
                packets: last.packets + 100,
                sent_again: last.sent_again + lost,
            });
        }
        crowd.using
    }

    #[test]
    fn a_queue_that_others_fill_calls_for_cubic_until_it_is_gone() {
        let mut crowd = Crowd::new();
        assert_eq!(watch(&mut crowd, 700, 80, 0, LOOKS - 1), Algorithm::Bbr);
        assert_eq!(watch(&mut crowd, 700, 80, 0, 1), Algorithm::Cubic);
        assert_eq!(watch(&mut crowd, 700, 80, 10, 20), Algorithm::Cubic);
        assert_eq!(watch(&mut crowd, 100, 80, 0, LOOKS), Algorithm::Bbr);
    }

    #[test]
    fn a_link_that_loses_packets_keeps_bbr() {
        assert_eq!(watch(&mut Crowd::new(), 700, 80, 6, 20), Algorithm::Bbr);
    }

    #[test]
    fn a_queue_of_its_own_keeps_bbr() {
        assert_eq!(watch(&mut Crowd::new(), 1700, 600, 0, 20), Algorithm::Bbr);
        assert_eq!(watch(&mut Crowd::new(), 100, 10, 0, 20), Algorithm::Bbr);
    }

    #[test]
    fn a_connection_without_traffic_says_nothing() {
        let mut crowd = Crowd::new();
        let look = Look {
            round_trip: ms(700),
            shortest: ms(80),
            packets: 5,
            sent_again: 0,
        };
        for _ in 0..20 {
            assert_eq!(crowd.look(look), None);
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn looks_only_once_started_and_opens_no_file() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let near = TcpStream::connect(listener.local_addr().unwrap());
        let (near, far) = tokio::join!(near, listener.accept());
        let (near, (mut far, _)) = (near.unwrap(), far.unwrap());
        // Has something to watch only where the system has BBR.
        let uses_bbr = crate::tune_tcp_stream(&near).congestion_control == "bbr";
        let (mut near, watch) = CrowdStream::new(near);

        near.write_all(b"hello").await.unwrap();
        far.read_exact(&mut [0; 5]).await.unwrap();
        assert_eq!(near.crowd.last.packets, 0);
        watch.start();
        near.write_all(b"hello").await.unwrap();
        far.read_exact(&mut [0; 5]).await.unwrap();
        assert_eq!(near.crowd.last.packets > 0, uses_bbr);
        assert!(!watch.crowded());

        let known = look(&socket2::SockRef::from(&near.tcp)).unwrap();
        assert!(known.packets >= 1 && known.sent_again == 0);
        assert!(known.shortest > Duration::ZERO && known.shortest <= known.round_trip * 2);

        // Nothing else holds the connection open.
        drop(near);
        let end = tokio::time::timeout(ms(2000), far.read(&mut [0; 1])).await;
        assert_eq!(end.unwrap().unwrap(), 0);
        drop(watch);
    }
}
