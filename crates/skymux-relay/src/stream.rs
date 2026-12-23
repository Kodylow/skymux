use crate::ahead;
use crate::config::RelayConfig;
use crate::dns::DnsCache;
use crate::edge::{select_allowed_addr, OriginFetcher};
use crate::owner::Owner;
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
use tracing::{debug, warn};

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
) {
    let Some(target) = connect_target(&host, port, &config, &dns_cache).await else {
        stream.control(Frame::rst(stream.id));
        return;
    };
    if host == SEALED_HOST {
        stream.send.mark_as_page();
    }
    stream.control(Frame::new(FrameType::OpenOk, stream.id, Bytes::new()));
    carry(&stream, target).await;
}

/// Answers a device that asks ahead, and carries the connection it wants, if any.
pub(crate) async fn run_ahead_stream(
    stream: Arc<RelayStream>,
    session: u64,
    owner: Owner,
    origin: OriginFetcher,
) {
    stream.control(Frame::new(FrameType::OpenOk, stream.id, Bytes::new()));
    match ahead::answer(&stream, session, owner, &origin).await {
        Ok(None) => {
            stream.send.finish();
            stream.send.finished().await;
        }
        Ok(Some(wanted)) => {
            let connected = connect_ahead(&stream, wanted, &origin).await;
            match connected {
                Some(target) => carry(&stream, target).await,
                None => stream.control(Frame::rst(stream.id)),
            }
        }
        Err(e) => {
            debug!(error = %e, "asking ahead failed");
            stream.control(Frame::rst(stream.id));
        }
    }
}

async fn connect_ahead(
    stream: &RelayStream,
    wanted: ahead::Connection,
    origin: &OriginFetcher,
) -> Option<TcpStream> {
    let name = ahead::announcement(&wanted.host)?;
    let (config, dns) = (&origin.config, &origin.dns_cache);
    let mut target = connect_target(&wanted.host, 443, config, dns).await?;
    target.write_all(&wanted.hello).await.ok()?;
    stream.send.write(name).ok()?;
    Some(target)
}

/// Moves bytes until either end is done with the stream.
async fn carry(stream: &RelayStream, mut target: TcpStream) {
    let (t_rd, mut t_wr) = target.split();

    // Pump carrier -> target. Finishing (FIN or a dead origin) only closes this direction.
    let upload = async {
        while let Some(event) = stream.recv.next().await {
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
