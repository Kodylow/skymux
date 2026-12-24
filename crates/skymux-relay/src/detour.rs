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
use skymux_proto::Frame;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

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
        tunnel: MuxStream,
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
    Answered(usize, MuxStream, Bytes),
    /// It never sent anything to the website.
    Declined,
    /// It connected, and then the connection ended.
    Broke,
}

async fn ask(sisters: &Sisters, which: usize, host: &str, port: u16, first: &Bytes) -> Asked {
    let Some((mut tunnel, reached)) = sisters.open(which, host, port, first).await else {
        return Asked::Declined;
    };
    match tunnel.recv().await {
        Some(StreamEvent::Data(answer)) => Asked::Answered(which, tunnel, answer),
        _ if matches!(reached.await, Ok(true)) => Asked::Broke,
        _ => Asked::Declined,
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
    let known = session.exits.get(host);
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
        .map(|which| ask(sisters, which, host, port, &first))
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
                    session.exits.remember(host, Way::Sister(which));
                    return Some(Exit::Sister { tunnel, answer });
                }
                // Whatever was sent may have been acted on, so it must not go out again.
                Asked::Broke if !may_repeat => {
                    session.exits.forget(host);
                    return None;
                }
                Asked::Broke | Asked::Declined => session.exits.forget(host),
            },
        }
        // What must not be repeated waits until the sister has declined it.
        if may_repeat || asking.is_empty() {
            if let Some(target) = here.take() {
                if may_repeat {
                    session.exits.remember(host, Way::Direct);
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
pub(crate) async fn carry(stream: &RelayStream, mut tunnel: MuxStream, answer: Bytes) {
    if stream.send.write(answer).is_err() {
        return;
    }
    let room = tunnel.send_room();
    let mut is_sending = true;
    loop {
        tokio::select! {
            event = async {
                // Without room for more, it stays with the sister.
                stream.send.ready().await;
                tunnel.recv().await
            } => match event {
                Some(StreamEvent::Data(data)) => {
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
                    if tunnel.send_data(&data).await.is_err() {
                        is_sending = false;
                    }
                    stream.open_window();
                }
                Some(Received::Fin) => {
                    tunnel.send_fin();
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
