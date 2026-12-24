use crate::config::RelayConfig;
use crate::dns::DnsCache;
use crate::edge::check_addrs;
use crate::origin::connect_first;
use crate::session::RelayStream;
use anyhow::Result;
use bytes::{Bytes, BytesMut};
use skymux_net::tune_tcp_stream;
use skymux_proto::express::SEALED_HOST;
use skymux_proto::flow::Received;
use skymux_proto::{Frame, FrameType, MAX_CHUNK_LEN};
use std::future::Future;
use std::io;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::tcp::ReadHalf;
use tokio::net::TcpStream;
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
) {
    let Some(mut target) = connect_target(&host, port, &config, &dns_cache).await else {
        stream.control(Frame::rst(stream.id));
        return;
    };
    if host == SEALED_HOST {
        stream.send.mark_as_page();
    }
    stream.control(Frame::new(FrameType::OpenOk, stream.id, Bytes::new()));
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
        let addr = config.sealed_express.as_deref()?;
        return dial(async { Ok(TcpStream::connect(addr).await?) }).await;
    }
    let addrs = tokio::time::timeout(Duration::from_secs(6), dns_cache.resolve(host, port))
        .await
        .ok()?
        .ok()?;
    if check_addrs(&addrs, &config.egress_policy).is_err() {
        if !config.zero_knowledge {
            warn!(%host, port, "destination blocked by egress policy");
        }
        return None;
    }
    dial(async { Ok(connect_first(&addrs).await?.0) }).await
}

async fn dial(connecting: impl Future<Output = Result<TcpStream>>) -> Option<TcpStream> {
    let target = tokio::time::timeout(Duration::from_secs(8), connecting)
        .await
        .ok()?
        .ok()?;
    let _ = tune_tcp_stream(&target, None);
    Some(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;
    use skymux_net::EgressPolicy;
    use std::net::IpAddr;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn a_website_opens_although_its_first_address_is_dead() {
        let site = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let answer = ["127.0.0.2", "127.0.0.1"].map(|ip| ip.parse::<IpAddr>().unwrap());
        let resolver = move |_| async move { Ok(answer.to_vec()) }.boxed();
        let dns = DnsCache::with_resolver(Duration::ZERO, 8, Box::new(resolver));
        let config = RelayConfig {
            egress_policy: EgressPolicy {
                allow_loopback: true,
                allowed_ports: None,
                ..EgressPolicy::default()
            },
            ..RelayConfig::default()
        };
        let port = site.local_addr().unwrap().port();
        let connected = connect_target("site.example", port, &config, &dns).await;
        assert!(connected.is_some());
    }
}
