use crate::config::RelayConfig;
use crate::detour::{self, Detours, Exit};
use crate::dns::DnsCache;
use crate::edge::select_allowed_addr;
use crate::session::RelayStream;
use bytes::{Bytes, BytesMut};
use skymux_net::tune_tcp_stream;
use skymux_proto::express::SEALED_HOST;
use skymux_proto::flow::Received;
use skymux_proto::{Frame, FrameType, MAX_CHUNK_LEN};
use std::io;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::tcp::ReadHalf;
use tokio::net::{TcpStream, ToSocketAddrs};
use tracing::warn;

const MIN_READ_LEN: usize = 16 * 1024;

/// Read the next chunk from the origin; empty means EOF. No buffer is held while waiting, so an
/// idle stream costs no read memory.
async fn read_chunk(target: &ReadHalf<'_>, read_len: &mut usize) -> io::Result<Bytes> {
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
    stream: Arc<RelayStream>,
    host: String,
    port: u16,
    config: Arc<RelayConfig>,
    dns_cache: Arc<DnsCache>,
    detours: Detours,
) {
    let own = connect_target(&host, port, &config, &dns_cache);
    let located = async {
        // The same lookup as the one in `own`, which is under way.
        let _ = dns_cache.resolve(&host, port).await;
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
            return detour::carry(&stream, *tunnel, answer).await;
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
        loop {
            // Reading only with room in the window leaves the excess with the origin, not in our
            // memory.
            stream.send.ready().await;
            match read_chunk(&t_rd, &mut read_len).await {
                Ok(chunk) if chunk.is_empty() => {
                    stream.send.finish();
                    // Until then a carrier may still lose the last bytes.
                    stream.send.finished().await;
                    break;
                }
                Ok(chunk) => {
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
) -> Option<TcpStream> {
    // The operator chose this address, so the policy for what devices may reach does not apply.
    if host == SEALED_HOST {
        return dial(config.sealed_express.as_deref()?).await;
    }
    let addrs = tokio::time::timeout(Duration::from_secs(6), dns_cache.resolve(host, port))
        .await
        .ok()?
        .ok()?;
    // Enforce egress policy on every resolved address before dialing
    let Ok(addr) = select_allowed_addr(&addrs, &config.egress_policy) else {
        if !config.zero_knowledge {
            warn!(%host, port, "destination blocked by egress policy");
        }
        return None;
    };
    dial(addr).await
}

async fn dial(addr: impl ToSocketAddrs) -> Option<TcpStream> {
    let target = tokio::time::timeout(Duration::from_secs(8), TcpStream::connect(addr))
        .await
        .ok()?
        .ok()?;
    let _ = tune_tcp_stream(&target, None);
    Some(target)
}
