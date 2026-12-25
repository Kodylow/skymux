//! Reaches a website that is far from here through a sister relay close to it.
//!
//! Setting up a connection takes several round trips, and a new one sends little in each. With a
//! sister next to the website those trips are short, and the long way is covered once, on a
//! connection that is already up to speed.
//!
//! Nothing says beforehand where a website is, so for one that does not answer at once both ways are
//! tried, and the first real answer wins. Only a TLS greeting is ever sent twice. It asks the website
//! for nothing.

use crate::session::{RelayStream, Session};
use crate::sisters::{Sisters, Way};
use bytes::Bytes;
use futures_util::stream::FuturesUnordered;
use futures_util::StreamExt;
use skymux_core::{MuxStream, StreamEvent};
use skymux_proto::flow::Received;
use skymux_proto::{Frame, DEFAULT_STREAM_WINDOW};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::OwnedSemaphorePermit;

/// A website that takes longer than this to connect to is far away.
const FAR: Duration = Duration::from_millis(30);
/// A sister takes only websites that it connects to within this time.
pub(crate) const NEARBY: Duration = Duration::from_millis(40);

/// Which ways a stream may take.
pub(crate) enum Detours {
    None,
    /// It came from a sister, so it leaves here or not at all.
    OnlyNearby,
    Through(DetourVia),
}

pub(crate) struct DetourVia {
    pub(crate) sisters: Arc<Sisters>,
    pub(crate) session: Arc<Session>,
}

/// An open connection to a website.
pub(crate) enum Exit {
    Direct {
        target: TcpStream,
        /// Already taken from the device, but not yet sent.
        unsent: Option<Received>,
    },
    Sister {
        tunnel: Box<Tunnel>,
        /// The website's first bytes.
        answer: Bytes,
    },
}

impl Exit {
    pub(crate) fn direct(target: TcpStream) -> Self {
        Self::Direct {
            target,
            unsent: None,
        }
    }
}

/// What came of asking a sister.
enum Asked {
    Answered(usize, Box<Tunnel>, Bytes),
    /// It says that it never sent anything to the website, or was never asked.
    Declined,
    /// The connection ended, and what was sent may have arrived.
    Broke,
}

/// A stream to a sister, and the room it takes up in its device's session. A device that stops
/// reading would otherwise make this relay hold a full window for each of its streams.
pub(crate) struct Tunnel {
    stream: MuxStream,
    room: OwnedSemaphorePermit,
}

impl Tunnel {
    async fn recv(&mut self) -> Option<StreamEvent> {
        let has = self.room.num_permits() as u32;
        let more = self.stream.wanted_window().saturating_sub(has);
        if more > 0 {
            let all = self.room.semaphore().clone();
            if let Ok(room) = all.try_acquire_many_owned(more) {
                self.room.merge(room);
                self.stream.limit_window(has + more);
            }
        }
        self.stream.recv().await
    }
}

async fn ask(via: &DetourVia, which: usize, host: &str, port: u16, first: &Bytes) -> Asked {
    let room = via.session.detour_room.clone();
    let Ok(room) = room.try_acquire_many_owned(DEFAULT_STREAM_WINDOW) else {
        return Asked::Declined;
    };
    let Some((mut stream, reached)) = via.sisters.open(which, host, port, first).await else {
        return Asked::Declined;
    };
    match stream.recv().await {
        Some(StreamEvent::Data(answer)) => {
            Asked::Answered(which, Box::new(Tunnel { stream, room }), answer)
        }
        _ if matches!(reached.await, Ok(false)) => Asked::Declined,
        _ => Asked::Broke,
    }
}

/// Finds the quickest way to `host`. `own` connects from here, and `located` ends once its address
/// is known.
pub(crate) async fn choose(
    stream: &RelayStream,
    via: &DetourVia,
    host: &str,
    port: u16,
    own: impl Future<Output = Option<TcpStream>>,
    located: impl Future<Output = ()>,
) -> Option<Exit> {
    let DetourVia { sisters, session } = via;
    tokio::pin!(own);
    let site = format!("{host}:{port}");
    let known = session.exits.get(&site);
    let asked: Vec<usize> = match known {
        Some(Way::Direct) => return own.await.map(Exit::direct),
        Some(Way::Sister(which)) => vec![which],
        None => {
            tokio::select! {
                target = &mut own => return target.map(Exit::direct),
                () = async {
                    located.await;
                    tokio::time::sleep(FAR).await;
                } => {}
            }
            (0..sisters.count()).collect()
        }
    };
    let first = tokio::select! {
        target = &mut own => return target.map(Exit::direct),
        first = stream.recv.next() => first?,
    };
    let Received::Data(first) = first else {
        let unsent = Some(first);
        return own.await.map(|target| Exit::Direct { target, unsent });
    };
    let may_repeat = is_only_greeting(&first);
    if known.is_none() && !may_repeat {
        let unsent = Some(Received::Data(first));
        return own.await.map(|target| Exit::Direct { target, unsent });
    }
    stream.open_window();

    let mut asking: FuturesUnordered<_> = asked
        .into_iter()
        .map(|which| ask(via, which, host, port, &first))
        .collect();
    let answered_here = async {
        let mut target = own.as_mut().await?;
        if may_repeat {
            target.write_all(&first).await.ok()?;
            target.readable().await.ok()?;
        }
        Some(target)
    };
    tokio::pin!(answered_here);
    let mut here = None;
    let mut failed_here = false;
    loop {
        tokio::select! {
            target = &mut answered_here, if here.is_none() && !failed_here => {
                failed_here = target.is_none();
                here = target;
            }
            Some(asked) = asking.next() => match asked {
                Asked::Answered(which, tunnel, answer) => {
                    session.exits.remember(&site, Way::Sister(which));
                    return Some(Exit::Sister { tunnel, answer });
                }
                // Whatever was sent may have been acted on, so it must not go out again.
                Asked::Broke if !may_repeat => {
                    session.exits.forget(&site);
                    return None;
                }
                Asked::Broke | Asked::Declined => session.exits.forget(&site),
            },
        }
        // What must not be repeated waits until the sister has declined it.
        if may_repeat || asking.is_empty() {
            if let Some(target) = here.take() {
                if may_repeat {
                    session.exits.remember(&site, Way::Direct);
                }
                let unsent = (!may_repeat).then(|| Received::Data(first.clone()));
                return Some(Exit::Direct { target, unsent });
            }
            if failed_here && asking.is_empty() {
                return None;
            }
        }
    }
}

/// Moves bytes between a device and the sister that is connected to its website.
pub(crate) async fn carry(
    (session, stream): (&Session, &RelayStream),
    mut tunnel: Tunnel,
    answer: Bytes,
) {
    session.pace(answer.len()).await;
    if stream.send.write(answer).is_err() {
        return;
    }
    let room = tunnel.stream.send_room();
    let mut is_sending = true;
    loop {
        tokio::select! {
            event = async {
                // Without room for more, it stays with the sister.
                stream.send.ready().await;
                tunnel.recv().await
            } => match event {
                Some(StreamEvent::Data(data)) => {
                    session.pace(data.len()).await;
                    if stream.send.write(data).is_err() {
                        return;
                    }
                }
                Some(StreamEvent::Fin) => {
                    stream.send.finish();
                    stream.send.finished().await;
                    return;
                }
                _ => {
                    // A reset travels ahead of data, but what arrived before it counts.
                    stream.send.drained().await;
                    stream.control(Frame::rst(stream.id));
                    return;
                }
            },
            event = async {
                room.ready().await;
                stream.recv.next().await
            }, if is_sending => match event {
                Some(Received::Data(data)) => {
                    session.pace(data.len()).await;
                    if tunnel.stream.send_data(&data).await.is_err() {
                        is_sending = false;
                    }
                    stream.open_window();
                }
                Some(Received::Fin) => {
                    tunnel.stream.send_fin();
                    is_sending = false;
                }
                Some(Received::Rst) | None => is_sending = false,
            },
        }
    }
}

/// Whether `data` is one complete TLS greeting and nothing else. With early data it may carry a
/// request, or say that one follows, and a website could then act on it twice.
fn is_only_greeting(data: &[u8]) -> bool {
    greeting_extensions(data).is_some_and(|kinds| !kinds.contains(&EARLY_DATA))
}

const EARLY_DATA: u16 = 42;

/// The kinds of the extensions in a TLS `ClientHello` that fills `data` exactly.
fn greeting_extensions(data: &[u8]) -> Option<Vec<u16>> {
    fn take<'a>(rest: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
        let (taken, left) = rest.split_at_checked(n)?;
        *rest = left;
        Some(taken)
    }
    /// A field that starts with its length, written in `size` bytes.
    fn sized<'a>(rest: &mut &'a [u8], size: usize) -> Option<&'a [u8]> {
        let len = take(rest, size)?
            .iter()
            .fold(0, |len, byte| len << 8 | usize::from(*byte));
        take(rest, len)
    }
    const HANDSHAKE_RECORD: u8 = 22;
    const CLIENT_HELLO: u8 = 1;
    const VERSION_AND_RANDOM: usize = 34;

    let mut rest = data;
    // A long greeting may be split over several records.
    let mut message = Vec::new();
    while !rest.is_empty() {
        if take(&mut rest, 3)?[0] != HANDSHAKE_RECORD {
            return None;
        }
        message.extend_from_slice(sized(&mut rest, 2)?);
    }
    let mut message = message.as_slice();
    if take(&mut message, 1)? != [CLIENT_HELLO] {
        return None;
    }
    let mut hello = sized(&mut message, 3)?;
    if !message.is_empty() {
        return None;
    }
    take(&mut hello, VERSION_AND_RANDOM)?;
    let (_session, _ciphers, _compression) = (
        sized(&mut hello, 1)?,
        sized(&mut hello, 2)?,
        sized(&mut hello, 1)?,
    );
    let mut extensions = sized(&mut hello, 2)?;
    let mut kinds = Vec::new();
    while !extensions.is_empty() {
        let kind = take(&mut extensions, 2)?;
        kinds.push(u16::from_be_bytes([kind[0], kind[1]]));
        sized(&mut extensions, 2)?;
    }
    Some(kinds)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{RelayConfig, SisterKey};
    use crate::session::Opened;
    use crate::{run_ws_relay, NoApp};
    use skymux_net::EgressPolicy;
    use skymux_proto::Purpose;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    const TOKEN: &str = "9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e7b0d5a3f";
    const KEY: &str = "7d1a9c3e5b8f2046a1c4e7092b6d8f35";

    /// A TLS 1.3 greeting with the extensions `kinds`, all empty.
    fn greeting(kinds: &[u16]) -> Vec<u8> {
        let extensions: Vec<u8> = kinds
            .iter()
            .flat_map(|kind| [(kind >> 8) as u8, *kind as u8, 0, 0])
            .collect();
        let mut hello = vec![3, 3];
        hello.extend([7; 32]);
        hello.extend([0, 0, 2, 0x13, 0x01, 1, 0]);
        hello.extend([0, extensions.len() as u8]);
        hello.extend(extensions);
        let mut record = vec![
            22,
            3,
            1,
            0,
            hello.len() as u8 + 4,
            1,
            0,
            0,
            hello.len() as u8,
        ];
        record.extend(hello);
        record
    }

    #[test]
    fn only_a_whole_greeting_without_early_data_may_be_repeated() {
        let plain = greeting(&[0, 43, 51]);
        assert!(is_only_greeting(&plain));
        assert!(!is_only_greeting(&greeting(&[0, 42, 51])));
        assert!(!is_only_greeting(&plain[..plain.len() - 1]));
        let with_more = [plain.as_slice(), &[23, 3, 3, 0, 1, 0]].concat();
        assert!(!is_only_greeting(&with_more));
        assert!(!is_only_greeting(b"GET / HTTP/1.1\r\n\r\n"));
        assert!(!is_only_greeting(b""));
    }

    /// Answers every connection with `name` and passes on what arrived first on it.
    async fn website(
        name: &'static str,
    ) -> (std::net::SocketAddr, mpsc::UnboundedReceiver<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = listener.accept().await {
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut got = vec![0; 4096];
                    let n = tcp.read(&mut got).await.unwrap_or(0);
                    got.truncate(n);
                    let _ = tx.send(got);
                    let _ = tcp.write_all(name.as_bytes()).await;
                    let _ = tcp.read(&mut [0]).await;
                });
            }
        });
        (addr, rx)
    }

    /// A stream of a device that has sent `first`, and a sister relay that reaches `port` only.
    async fn setup(port: u16, first: Vec<u8>) -> (Arc<RelayStream>, DetourVia) {
        let relay = {
            let free = TcpListener::bind("127.0.0.1:0").await.unwrap();
            free.local_addr().unwrap()
        };
        let key = SisterKey::new(KEY.into(), TOKEN).unwrap();
        let config = RelayConfig {
            listen_addr: relay.to_string(),
            egress_policy: EgressPolicy {
                allow_loopback: true,
                allow_private: false,
                allowed_ports: Some(vec![port]),
            },
            sister_key: Some(key.clone()),
            ..RelayConfig::default()
        };
        tokio::spawn(run_ws_relay(config.clone(), TOKEN.into(), Arc::new(NoApp)));
        let config = RelayConfig {
            sisters: vec![format!("ws://{relay}/mux")],
            ..config
        };
        let sisters = Sisters::start(&config, &key).unwrap();
        let connected = async {
            while !sisters.is_connected(0).await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), connected)
            .await
            .expect("the sister relay never accepted a connection");
        let config = RelayConfig::default();
        let session = crate::session::Membership::private(&Default::default(), None, &config)
            .session
            .clone();
        let Opened::New(stream) = session.open(1, 1 << 20, Purpose::Ordinary, &config) else {
            panic!("a new session refused a stream");
        };
        stream.recv.data(0, first.into()).unwrap();
        (stream, DetourVia { sisters, session })
    }

    async fn connect_after(delay: Duration, to: std::net::SocketAddr) -> Option<TcpStream> {
        tokio::time::sleep(delay).await;
        TcpStream::connect(to).await.ok()
    }

    #[tokio::test]
    async fn a_far_website_is_reached_through_the_sister_near_it() {
        let (site, mut arrived) = website("hello").await;
        let first = greeting(&[0]);
        let (stream, via) = setup(site.port(), first.clone()).await;
        let own = connect_after(Duration::from_secs(60), site);
        let (host, name) = (site.ip().to_string(), site.to_string());
        let exit = choose(&stream, &via, &host, site.port(), own, async {}).await;
        match exit {
            Some(Exit::Sister { answer, .. }) => assert_eq!(&answer[..], b"hello"),
            _ => panic!("did not go through the sister"),
        }
        assert_eq!(arrived.recv().await.unwrap(), first);
        assert_eq!(via.session.exits.get(&name), Some(Way::Sister(0)));
    }

    #[tokio::test]
    async fn what_must_not_repeat_is_sent_from_here_and_only_once() {
        let (site, mut arrived) = website("hello").await;
        let (stream, via) = setup(site.port(), greeting(&[0, 42])).await;
        let own = connect_after(Duration::from_millis(200), site);
        let host = site.ip().to_string();
        let exit = choose(&stream, &via, &host, site.port(), own, async {}).await;
        let Some(Exit::Direct { mut target, unsent }) = exit else {
            panic!("early data went through the sister");
        };
        let Some(Received::Data(first)) = unsent else {
            panic!("the first bytes were lost");
        };
        target.write_all(&first).await.unwrap();
        assert_eq!(arrived.recv().await.unwrap(), greeting(&[0, 42]));
        assert!(arrived.try_recv().is_err(), "the website heard it twice");
    }

    #[tokio::test]
    async fn without_room_for_what_a_sister_sends_a_website_is_reached_from_here() {
        let (site, _arrived) = website("hello").await;
        let (stream, via) = setup(site.port(), greeting(&[0])).await;
        let all = via.session.detour_room.available_permits() as u32;
        let _taken = via.session.detour_room.try_acquire_many(all).unwrap();
        let own = connect_after(Duration::from_millis(100), site);
        let host = site.ip().to_string();
        let exit = choose(&stream, &via, &host, site.port(), own, async {}).await;
        assert!(matches!(exit, Some(Exit::Direct { .. })));
    }

    #[tokio::test]
    async fn a_website_that_the_sister_declines_is_reached_from_here() {
        let (site, mut arrived) = website("hello").await;
        // The sister may only connect to another port. Early data may go to it all the same once
        // it is the known way.
        for first in [greeting(&[0]), greeting(&[0, 42])] {
            let (stream, via) = setup(1, first.clone()).await;
            let (host, name) = (site.ip().to_string(), site.to_string());
            via.session.exits.remember(&name, Way::Sister(0));
            let own = connect_after(Duration::from_millis(100), site);
            let exit = choose(&stream, &via, &host, site.port(), own, async {}).await;
            let Some(Exit::Direct { mut target, unsent }) = exit else {
                panic!("the website was not reached");
            };
            if let Some(Received::Data(first)) = unsent {
                target.write_all(&first).await.unwrap();
            }
            assert_eq!(arrived.recv().await.unwrap(), first);
            assert_eq!(
                via.session.exits.get(&name).filter(|w| *w != Way::Direct),
                None
            );
        }
    }
}
