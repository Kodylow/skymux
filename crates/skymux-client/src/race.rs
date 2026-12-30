//! Opens a connection both ways at once, through the relay and directly, and keeps one.
//!
//! The app hears at once that it is connected, as always with a relay, so its first message is here
//! before anyone knows which way is better. If that message starts encryption, it can safely go both
//! ways: a site answers it, but does nothing because of it. So a site far away loses no time once
//! its address is known, and one close by answers as soon as without SkyMux. Anything else goes one
//! way only, once that is chosen.

use crate::app_stream::AppStream;
use skymux_core::{CarrierPool, MuxStream, StreamEvent};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio::time::Instant;

/// The longest first message that is kept. The usual ones have up to 2 kB.
const MAX_FIRST: usize = 16 * 1024;
/// How long a site may take to answer the start of encryption. By then a lost packet was sent again
/// several times, so some filter on the way probably dropped it.
const ANSWER_WAIT: Duration = Duration::from_secs(1);
/// The part of the relay's time in which a direct connection has to open. The relay makes up for a
/// detour in other ways: with 0.8, sites on Starlink planes, trains and 4G opened directly, and their pages
/// showed text a tenth later.
const SHARE: f64 = 0.6;
/// The same for finding out the address.
const LOOK_UP_SHARE: f64 = 2.0;
/// How long a direct connection waits to see whether the relay was just as quick.
const MOST_MARGIN: Duration = Duration::from_millis(15);

/// The kinds of TLS record that matter here.
const ALERT: u8 = 21;
const HANDSHAKE: u8 = 22;

/// How many of the first bytes from an app only start encryption. Data that an app sends along with
/// that ("early data") doesn't count, because a site may act on it.
fn hello_len(first: &[u8]) -> usize {
    let mut end = 0;
    while let Some(&[kind, ref rest @ ..]) = first.get(end..).filter(|left| !left.is_empty()) {
        if kind != HANDSHAKE || rest.first().is_some_and(|version| *version != 3) {
            return end;
        }
        let &[_, _, high, low, ..] = rest else {
            return first.len();
        };
        end += 5 + usize::from(u16::from_be_bytes([high, low]));
    }
    end.min(first.len())
}

/// An app's connection and the first bytes that came from it.
pub(crate) struct Opened<S: AppStream> {
    reader: S::Reader,
    writer: S::Writer,
    pub(crate) first: Vec<u8>,
    ended: bool,
}

impl<S: AppStream> AppStream for Opened<S> {
    type Reader = S::Reader;
    type Writer = S::Writer;

    fn into_halves(self) -> (Self::Reader, Self::Writer) {
        (self.reader, self.writer)
    }

    fn reset(reader: Self::Reader, writer: Self::Writer) {
        S::reset(reader, writer);
    }
}

impl<S: AppStream> Opened<S> {
    pub(crate) fn new(app: S, first: Vec<u8>) -> Self {
        let (reader, writer) = app.into_halves();
        Self {
            reader,
            writer,
            first,
            ended: false,
        }
    }

    /// Whether everything so far may be sent again on another connection.
    pub(crate) fn is_repeatable(&self) -> bool {
        hello_len(&self.first) == self.first.len()
    }

    fn takes_more(&self) -> bool {
        !self.ended && self.first.len() < MAX_FIRST && self.is_repeatable()
    }

    /// Cancel safe.
    async fn read_more(&mut self) -> io::Result<()> {
        self.first.reserve(2048);
        self.ended = self.reader.read_buf(&mut self.first).await? == 0;
        Ok(())
    }

    pub(crate) async fn forward_reply(&mut self, data: &[u8]) -> io::Result<()> {
        self.writer.write_all(data).await
    }

    pub(crate) async fn close_reply(&mut self) -> io::Result<()> {
        self.writer.shutdown().await
    }
}

pub(crate) type Dialing = Pin<Box<dyn Future<Output = Option<TcpStream>> + Send>>;

/// What the relay says about how long it took to reach a site.
struct RelayTime {
    /// `None` once it has said something, or never will.
    word: Option<oneshot::Receiver<Duration>>,
    said: Option<Duration>,
}

impl RelayTime {
    /// Never returns if the relay can't reach the site. Cancel safe.
    async fn get(&mut self) -> Duration {
        if let Some(word) = &mut self.word {
            self.said = word.await.ok();
            self.word = None;
        }
        match self.said {
            Some(time) => time,
            None => std::future::pending().await,
        }
    }

    /// Returns once `start` is `share` of the relay's time ago, or too long.
    async fn is_over(&mut self, start: Instant, share: f64) {
        let over = async {
            let most = self.get().await.mul_f64(share);
            tokio::time::sleep_until(start + most).await;
        };
        let _ = tokio::time::timeout_at(start + ANSWER_WAIT, over).await;
    }
}

/// Opens a direct connection to a site, but gives up once that is no quicker than the relay, which says
/// in `relay_took` how long it needed. Nothing comes there if the relay can't reach the site.
///
/// Looking up the address doesn't count, because the way to the name server says nothing about the way
/// to the site.
pub(crate) async fn dial_sooner<A>(
    look_up: impl Future<Output = anyhow::Result<A>>,
    dial: impl Future<Output = anyhow::Result<TcpStream>>,
    relay_took: oneshot::Receiver<Duration>,
) -> Option<TcpStream> {
    let mut relay = RelayTime {
        word: Some(relay_took),
        said: None,
    };
    tokio::select! {
        looked_up = look_up => drop(looked_up.ok()?),
        () = relay.is_over(Instant::now(), LOOK_UP_SHARE) => return None,
    }
    let start = Instant::now();
    let site = tokio::select! {
        biased;
        site = dial => site.ok()?,
        () = relay.is_over(start, SHARE) => return None,
    };
    // The relay's word may be a moment behind.
    let took = start.elapsed();
    let margin = (took.div_f64(SHARE) - took).min(MOST_MARGIN);
    match tokio::time::timeout(margin, relay.get()).await {
        Ok(relay_took) if took > relay_took.mul_f64(SHARE) => None,
        _ => Some(site),
    }
}

/// A stream through the relay beside a direct connection that is still being opened.
pub(crate) struct Race {
    pub(crate) relay: MuxStream,
    /// Gives up by itself when the relay has become the better way.
    pub(crate) direct: Dialing,
    /// How many bytes from `Opened::first` were already written to `relay`.
    pub(crate) sent: usize,
}

pub(crate) enum Won {
    Direct(TcpStream),
    /// With how many of the first bytes it already has.
    Relay(MuxStream, usize),
}

impl Race {
    /// Fails only if the app's own connection does.
    pub(crate) async fn run<S: AppStream>(self, app: &mut Opened<S>) -> io::Result<Won> {
        let Self {
            mut relay,
            mut direct,
            mut sent,
        } = self;
        let room = relay.send_room();
        // The relay may refuse the site, which says nothing about the direct way.
        let mut refused = false;
        loop {
            let hello = hello_len(&app.first);
            tokio::select! {
                biased;
                // Letting go of the stream tells the relay to drop it.
                site = &mut direct => return Ok(match site {
                    Some(site) => Won::Direct(site),
                    None => Won::Relay(relay, sent),
                }),
                () = room.ready(), if sent < hello && !refused => {
                    refused = relay.send_data(&app.first[sent..hello]).await.is_err();
                    sent = hello;
                }
                read = app.read_more(), if app.takes_more() => read?,
            }
        }
    }
}

pub(crate) enum EarlyOutcome {
    /// The relay let a carrier in; returns how many bytes from `Opened::first` were already sent
    /// and any direct dial that is still running.
    Connected(MuxStream, usize, Option<Dialing>),
    /// The direct race won before the relay opened.
    Direct(TcpStream),
    /// The relay sent a stream event before `pool.connected()` woke up.
    Event(MuxStream, usize, Option<StreamEvent>),
    /// The relay never let this device in before the deadline or reset while disconnected.
    Fallback,
}

/// Sends repeatable handshake bytes while the relay's opening handshake is still in flight, so
/// they travel in the tunnel upgrade request instead of waiting an extra round trip.
pub(crate) async fn wait_early_relay<S: AppStream>(
    pool: &CarrierPool,
    app: &mut Opened<S>,
    mut stream: MuxStream,
    deadline: Instant,
    mut direct: Option<Dialing>,
    mut on_direct_gave_up: impl FnMut(),
) -> io::Result<EarlyOutcome> {
    let room = stream.send_room();
    let mut sent = 0;
    let mut refused = false;
    loop {
        let hello = hello_len(&app.first);
        tokio::select! {
            biased;
            site = async {
                match direct.as_mut() {
                    Some(d) => d.as_mut().await,
                    None => std::future::pending().await,
                }
            }, if direct.is_some() => {
                direct = None;
                if let Some(site) = site {
                    return Ok(EarlyOutcome::Direct(site));
                }
                on_direct_gave_up();
            }
            () = pool.connected() => {
                return Ok(EarlyOutcome::Connected(stream, sent, direct));
            }
            ev = stream.recv() => match ev {
                Some(StreamEvent::Rst) | None if !pool.is_connected().await => {
                    return Ok(EarlyOutcome::Fallback);
                }
                other => return Ok(EarlyOutcome::Event(stream, sent, other)),
            },
            () = tokio::time::sleep_until(deadline) => return Ok(EarlyOutcome::Fallback),
            () = room.ready(), if sent < hello && !refused => {
                if stream.send_data(&app.first[sent..hello]).await.is_ok() {
                    sent = hello;
                } else {
                    refused = true;
                }
            }
            read = app.read_more(), if app.takes_more() => read?,
        }
    }
}

/// What came of the first message to a site.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    /// There is one, after this long, and it waits to be read.
    Arrived(Duration),
    /// Nobody waited for one, because what the app sent can't be sent a second time, or it sent
    /// nothing.
    Unknown,
    /// The site or something on the way turned the message down or swallowed it.
    Refused,
}

/// Sends an app's first bytes to `site` and waits until it answers. Fails only if the app's own
/// connection does.
pub(crate) async fn ask_directly<S: AppStream>(
    app: &mut Opened<S>,
    site: &mut TcpStream,
    count: impl Fn(usize),
) -> io::Result<Answer> {
    let mut sent = 0;
    let mut asked_at = Instant::now();
    loop {
        if sent < app.first.len() {
            let message = &app.first[sent..];
            if site.write_all(message).await.is_err() {
                return Ok(match app.is_repeatable() {
                    true => Answer::Refused,
                    false => Answer::Unknown,
                });
            }
            count(message.len());
            sent = app.first.len();
            asked_at = Instant::now();
        }
        if !app.is_repeatable() || (sent == 0 && app.ended) {
            return Ok(Answer::Unknown);
        }
        let mut kind = [0];
        tokio::select! {
            biased;
            answer = site.peek(&mut kind) => return Ok(match answer {
                Ok(1..) if kind[0] != ALERT => Answer::Arrived(asked_at.elapsed()),
                _ if sent == 0 => Answer::Unknown,
                _ => Answer::Refused,
            }),
            read = app.read_more(), if app.takes_more() => read?,
            () = tokio::time::sleep_until(asked_at + ANSWER_WAIT), if sent > 0 => return Ok(Answer::Refused),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::DuplexStream;
    use tokio::net::TcpListener;

    /// The start of encryption, cut to a few bytes.
    const HELLO: &[u8] = b"\x16\x03\x01\x00\x05hello";

    #[test]
    fn only_the_start_of_encryption_may_be_sent_twice() {
        assert_eq!(hello_len(b""), 0);
        for cut in 1..=HELLO.len() {
            assert_eq!(hello_len(&HELLO[..cut]), cut);
        }
        let two = [HELLO, HELLO].concat();
        assert_eq!(hello_len(&two), 20);
        let with_early_data = [HELLO, b"\x14\x03\x03\x00\x01\x01\x17\x03\x03\x00\x03GET"].concat();
        assert_eq!(hello_len(&with_early_data), 10);
        assert_eq!(hello_len(b"SSH-2.0-client\r\n"), 0);
        assert_eq!(hello_len(b"\x16\x01"), 0);
        assert_eq!(hello_len(b"\x16\x03\x01\xff\xff"), 5);
    }

    /// An app that said `first`, and both ends of a connection to a site.
    async fn asked(first: &[u8]) -> (Opened<DuplexStream>, DuplexStream, TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let ours = TcpStream::connect(address).await.unwrap();
        let (site, _) = listener.accept().await.unwrap();
        let (app, theirs) = tokio::io::duplex(1024);
        (Opened::new(app, first.to_vec()), theirs, ours, site)
    }

    /// Whether a direct connection wins that takes `look_up` and `dial` milliseconds, if the relay takes
    /// `relay`, or never reaches the site.
    async fn goes_directly(look_up: u64, dial: u64, relay: Option<u64>) -> bool {
        let after = |ms| tokio::time::sleep(Duration::from_millis(ms));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let site = TcpStream::connect(listener.local_addr().unwrap()).await;
        let (tell, relay_took) = oneshot::channel();
        let start = Instant::now();
        let direct = dial_sooner(
            async {
                after(look_up).await;
                Ok(())
            },
            async {
                after(dial).await;
                Ok(site?)
            },
            relay_took,
        );
        let say = async {
            match relay {
                Some(ms) => {
                    after(ms).await;
                    let _ = tell.send(start.elapsed());
                }
                None => drop(tell),
            }
        };
        tokio::join!(direct, say).0.is_some()
    }

    #[tokio::test(start_paused = true)]
    async fn the_direct_way_has_to_be_clearly_quicker_than_the_relay() {
        assert!(goes_directly(0, 20, Some(45)).await);
        assert!(!goes_directly(0, 45, Some(45)).await);
        assert!(!goes_directly(0, 60, Some(45)).await);
        assert!(
            !goes_directly(0, 40, Some(45)).await,
            "the relay is hardly slower"
        );
        // The same with a full link, where both ways wait in one queue.
        assert!(goes_directly(0, 320, Some(420)).await);
        // Looking the address up is no part of it.
        assert!(goes_directly(40, 20, Some(45)).await);
        assert!(
            !goes_directly(500, 20, Some(45)).await,
            "a name server that is far too slow"
        );
        assert!(goes_directly(0, 900, None).await);
        assert!(!goes_directly(0, 5000, None).await);
    }

    #[tokio::test]
    async fn an_answer_is_left_for_the_app() {
        let (mut app, _theirs, mut ours, mut site) = asked(HELLO).await;
        let serve = async {
            let mut got = [0; 10];
            site.read_exact(&mut got).await.unwrap();
            assert_eq!(got, HELLO);
            site.write_all(HELLO).await.unwrap();
        };
        let (answer, ()) = tokio::join!(ask_directly(&mut app, &mut ours, |_| {}), serve);
        assert!(matches!(answer.unwrap(), Answer::Arrived(_)));
        let mut got = [0; 10];
        ours.read_exact(&mut got).await.unwrap();
        assert_eq!(got, HELLO);
    }

    #[tokio::test]
    async fn a_filter_that_turns_the_site_down_is_noticed() {
        let handshake_failure: &[u8] = b"\x15\x03\x03\x00\x02\x02\x28";
        for refusal in [b"", handshake_failure] {
            let (mut app, _theirs, mut ours, mut site) = asked(HELLO).await;
            let refuse = async move {
                site.read_exact(&mut [0; 10]).await.unwrap();
                site.write_all(refusal).await.unwrap();
            };
            let (answer, ()) = tokio::join!(ask_directly(&mut app, &mut ours, |_| {}), refuse);
            assert_eq!(answer.unwrap(), Answer::Refused);
        }
    }

    // The clock jumps ahead when everything waits, so this takes no time.
    #[tokio::test(start_paused = true)]
    async fn silence_counts_as_a_refusal_only_after_a_question() {
        let (mut app, _theirs, mut ours, _site) = asked(HELLO).await;
        let answer = ask_directly(&mut app, &mut ours, |_| {}).await;
        assert_eq!(answer.unwrap(), Answer::Refused);

        let (mut app, _theirs, mut ours, _site) = asked(b"").await;
        let waiting = ask_directly(&mut app, &mut ours, |_| {});
        let waited = tokio::time::timeout(Duration::from_secs(3600), waiting).await;
        assert!(waited.is_err(), "an unused connection may stay");
    }

    #[tokio::test]
    async fn what_cannot_be_repeated_waits_for_no_answer() {
        for first in [&b"SSH-2.0-client\r\n"[..], b"GET / HTTP/1.1\r\n\r\n"] {
            let (mut app, _theirs, mut ours, mut site) = asked(first).await;
            let answer = ask_directly(&mut app, &mut ours, |_| {}).await;
            assert_eq!(answer.unwrap(), Answer::Unknown);
            let mut got = vec![0; first.len()];
            site.read_exact(&mut got).await.unwrap();
            assert_eq!(got, first);
        }
        // An app that left without a word.
        let (mut app, theirs, mut ours, _site) = asked(b"").await;
        drop(theirs);
        let answer = ask_directly(&mut app, &mut ours, |_| {}).await;
        assert_eq!(answer.unwrap(), Answer::Unknown);
    }
}
