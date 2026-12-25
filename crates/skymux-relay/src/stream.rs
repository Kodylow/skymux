use crate::config::RelayConfig;
use crate::detour::{self, Detours, Exit};
use crate::dns::DnsCache;
use crate::edge::check_allowed_addrs;
use crate::origin::connect_first_by;
use crate::owner::Owner;
use crate::read_ahead::{self, ReadAhead};
use crate::room::Place;
use crate::savings::{Savings, SAVE_EVERY};
use crate::session::{RelayStream, Session};
use bytes::{Bytes, BytesMut};
use skymux_net::tune_tcp_stream;
use skymux_proto::express::SEALED_HOST;
use skymux_proto::flow::Received;
use skymux_proto::{Frame, FrameType, MAX_CHUNK_LEN};
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tracing::warn;

const MIN_READ_LEN: usize = 16 * 1024;

/// Encrypted records at least this long hold a request. Chrome's shortest have 55 bytes, because it
/// doesn't repeat what it sent before. It confirms what it received, or gives up on something, in
/// records of 30 and 31.
const REQUEST_LEN: usize = 48;

/// Whether what a device sends on a connection looks like a new request, going by lengths alone. Its
/// answer then goes ahead of what is left of the page before.
fn asks_for_more(mut sent: &[u8]) -> bool {
    const APPLICATION_DATA: [u8; 3] = [23, 3, 3];
    while let [kind, major, minor, high, low, rest @ ..] = sent {
        if [*kind, *major, *minor] != APPLICATION_DATA {
            break;
        }
        let len = usize::from(u16::from_be_bytes([*high, *low]));
        if len >= REQUEST_LEN {
            return true;
        }
        sent = rest.get(len..).unwrap_or_default();
    }
    // Not encrypted, or the middle of something longer.
    sent.len() >= REQUEST_LEN
}

/// Read the next chunk from the origin; empty means EOF. No buffer is held while waiting, so an
/// idle stream costs no read memory.
async fn read_chunk(target: &TcpStream, read_len: &mut usize) -> io::Result<Bytes> {
    loop {
        target.readable().await?;
        let mut buf = BytesMut::with_capacity(*read_len);
        match target.try_read_buf(&mut buf) {
            Ok(n) if n >= *read_len => {
                *read_len = (*read_len * 2).min(MAX_CHUNK_LEN);
                return Ok(buf.freeze());
            }
            // A queued frame must not pin a mostly empty buffer.
            Ok(n) if n < *read_len / 2 => {
                *read_len = (*read_len / 2).max(MIN_READ_LEN);
                return Ok(Bytes::copy_from_slice(&buf));
            }
            Ok(_) => return Ok(buf.freeze()),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
    }
}

/// Connects a new stream to its destination and moves bytes until either end is done with it.
pub(crate) async fn run_target_stream(
    (session, stream): (Arc<Session>, Arc<RelayStream>),
    (host, port): (String, u16),
    config: Arc<RelayConfig>,
    dns_cache: Arc<DnsCache>,
    owner: Owner,
    room_for_savings: Place,
    detours: Detours,
) {
    let own = connect_target(&host, port, &config, &dns_cache, &owner);
    let located = async {
        // The same lookup as the one in `own`, which is under way.
        let _ = dns_cache.resolve_for(Some(&owner), &host, port).await;
    };
    let exit = match &detours {
        Detours::None => own.await.map(Exit::direct),
        // The lookup may take long anywhere. Only the trip to the website says how far it is.
        Detours::OnlyNearby => {
            located.await;
            let near = tokio::time::timeout(detour::NEARBY, own).await;
            near.ok().flatten().map(Exit::direct)
        }
        Detours::Through(_) if host == SEALED_HOST => own.await.map(Exit::direct),
        Detours::Through(sisters) => {
            detour::choose(&stream, sisters, &host, port, own, located).await
        }
    };
    let (mut target, unsent) = match exit {
        Some(Exit::Direct { target, unsent }) => (target, unsent),
        Some(Exit::Sister { tunnel, answer }) => {
            stream.control(Frame::new(FrameType::OpenOk, stream.id, Bytes::new()));
            return detour::carry((&session, &stream), *tunnel, answer).await;
        }
        None => {
            // Whoever sent it here may try another way only if that is safe.
            stream.control(match detours {
                Detours::OnlyNearby => Frame::refusal(stream.id),
                _ => Frame::rst(stream.id),
            });
            return;
        }
    };
    if host == SEALED_HOST {
        stream.send.mark_as_page();
    }
    stream.control(Frame::new(FrameType::OpenOk, stream.id, Bytes::new()));
    let (t_rd, mut t_wr) = target.split();
    let mut ahead = ReadAhead::new(t_rd.as_ref());

    // A sister relay's session carries many people. One who keeps asking would hold up the others.
    let is_shared = matches!(detours, Detours::OnlyNearby);

    // Pump carrier -> target. Finishing (FIN or a dead origin) only closes this direction.
    let upload = async {
        let mut unsent = unsent;
        loop {
            let event = match unsent.take() {
                Some(event) => Some(event),
                None => stream.recv.next().await,
            };
            let Some(event) = event else { break };
            match event {
                Received::Data(bytes) => {
                    if !is_shared && asks_for_more(&bytes) {
                        stream.send.renew();
                    }
                    session.pace(bytes.len()).await;
                    if t_wr.write_all(&bytes).await.is_err() {
                        break;
                    }
                    stream.open_window();
                }
                Received::Fin => {
                    let _ = t_wr.shutdown().await;
                    break;
                }
                Received::Rst => break,
            }
        }
    };

    // Pump target -> carrier.
    let download = async {
        let mut read_len = MIN_READ_LEN;
        let mut savings = Savings::new(room_for_savings);
        loop {
            // Reading only with room in the window leaves the excess with the origin, not in our
            // memory.
            let ready = tokio::time::timeout(SAVE_EVERY, stream.send.ready()).await;
            if ready.is_err() {
                if session.is_away() && savings.make_room() {
                    read_len = MAX_CHUNK_LEN;
                    tokio::select! {
                        biased;
                        () = stream.send.ready() => {}
                        read = read_chunk(t_rd.as_ref(), &mut read_len) => savings.put(read),
                    }
                }
                continue;
            }
            let chunk = match savings.take() {
                Some(saved) => saved,
                None => {
                    read_len = read_len.min(stream.send.room().max(MIN_READ_LEN));
                    read_chunk(t_rd.as_ref(), &mut read_len).await
                }
            };
            match chunk {
                Ok(chunk) if chunk.is_empty() => {
                    stream.send.finish();
                    // Until then a carrier may still lose the last bytes.
                    stream.send.finished().await;
                    break;
                }
                Ok(chunk) => {
                    ahead.read(t_rd.as_ref(), chunk.len());
                    // Before it moves on, or many short connections would never be slow.
                    session.pace(chunk.len()).await;
                    if stream.send.write(chunk).is_err() {
                        break;
                    }
                }
                Err(_) => {
                    // A reset travels ahead of data, but what the origin sent before it counts.
                    stream.send.drained().await;
                    stream.control(Frame::rst(stream.id));
                    break;
                }
            }
        }
    };

    // Both directions share this task; the stream ends when the origin's side does.
    tokio::select! {
        () = download => {}
        () = async { upload.await; std::future::pending().await } => {}
    }
}

async fn connect_target(
    host: &str,
    port: u16,
    config: &RelayConfig,
    dns_cache: &DnsCache,
    owner: &Owner,
) -> Option<TcpStream> {
    // The operator chose this address, so the policy for what devices may reach does not apply.
    if host == SEALED_HOST {
        let service = tokio::net::lookup_host(config.sealed_express.as_deref()?).await;
        return dial(&service.ok()?.collect::<Vec<_>>()).await;
    }
    let addrs = tokio::time::timeout(
        Duration::from_secs(6),
        dns_cache.resolve_for(Some(owner), host, port),
    )
    .await
    .ok()?
    .ok()?;
    // Enforce egress policy on every resolved address before dialing
    if check_allowed_addrs(&addrs, &config.egress_policy).is_err() {
        if !config.zero_knowledge {
            warn!(%host, port, "destination blocked by egress policy");
        }
        return None;
    }
    dial(&addrs).await
}

/// Connects to whichever of `addrs` answers first, with a head start for the earlier ones.
async fn dial(addrs: &[SocketAddr]) -> Option<TcpStream> {
    let connecting = connect_first_by(addrs, read_ahead::connect);
    let (target, _) = tokio::time::timeout(Duration::from_secs(8), connecting)
        .await
        .ok()?
        .ok()?;
    let _ = tune_tcp_stream(&target);
    Some(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{Opened, Sessions};
    use skymux_net::EgressPolicy;
    use skymux_proto::Purpose;

    /// Bytes that reach a slowed person within three seconds, over many short connections.
    #[tokio::test(flavor = "multi_thread")]
    async fn short_connections_are_slow_too() {
        const STREAMS: u32 = 200;
        const PAGE: usize = 16 * 1024;
        let site = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = site.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = site.accept().await {
                tokio::spawn(async move {
                    let _ = tcp.write_all(&[7; PAGE]).await;
                });
            }
        });
        let config = Arc::new(RelayConfig {
            egress_policy: EgressPolicy {
                allow_loopback: true,
                allow_private: false,
                allowed_ports: None,
            },
            ..RelayConfig::default()
        });
        let sessions = Arc::new(Sessions::default());
        let owner = Owner::Pass("greedy".to_string());
        let join = skymux_proto::Join {
            session: [7; 16],
            lane: 1,
            known: false,
            network: skymux_proto::Network::Main,
        };
        let member = sessions.join(join, Some(&owner), &config).unwrap();
        let session = member.session.clone();
        session.pace(20_000_000_000).await;
        let dns = Arc::new(DnsCache::new(60, 16));
        let begin = std::time::Instant::now();
        let open = |sid: u32| {
            let Opened::New(stream) = session.open(sid, 1 << 20, Purpose::Ordinary, &config) else {
                panic!("refused");
            };
            let work = run_target_stream(
                (session.clone(), stream),
                ("127.0.0.1".to_string(), port),
                config.clone(),
                dns.clone(),
                owner.clone(),
                sessions.kept.enter(session.person()),
                Detours::None,
            );
            session.run(sid, work);
        };
        (1..=STREAMS).for_each(open);
        let mut last = STREAMS;
        let (mut arrived, mut seen) = (0, 0u64);
        let mut frames = Vec::new();
        while begin.elapsed() < Duration::from_secs(3) {
            frames.clear();
            let next = session.outbox.next(1, &mut frames);
            if tokio::time::timeout(Duration::from_millis(100), next)
                .await
                .is_err()
            {
                continue;
            }
            for frame in &frames {
                if frame.frame_type == FrameType::Data {
                    arrived += frame.payload.len();
                    if session.get(frame.stream_id).is_some() {
                        session.end(frame.stream_id);
                        last += 1;
                        open(last);
                    }
                }
            }
            seen += frames.len() as u64;
            session.outbox.acknowledge(&Frame::ack(1, seen));
        }
        assert!(arrived < 1_000_000, "{arrived}");
    }

    #[tokio::test]
    async fn a_dead_address_does_not_hide_the_next_one() {
        let site = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let works = site.local_addr().unwrap();
        // Port 0 always fails.
        let target = dial(&["127.0.0.1:0".parse().unwrap(), works]).await;
        assert_eq!(target.unwrap().peer_addr().unwrap(), works);
    }

    fn record(len: usize) -> Vec<u8> {
        let mut record = vec![23, 3, 3, (len >> 8) as u8, len as u8];
        record.resize(5 + len, 0);
        record
    }

    #[test]
    fn requests_are_told_from_the_small_talk_of_a_browser() {
        assert!(!asks_for_more(&[]));
        assert!(!asks_for_more(&record(30).repeat(10)));
        assert!(asks_for_more(&[record(31), record(55)].concat()));
        assert!(asks_for_more(
            b"GET /story HTTP/1.1\r\nHost: news.example\r\nAccept: text/html\r\n\r\n"
        ));
    }
}
