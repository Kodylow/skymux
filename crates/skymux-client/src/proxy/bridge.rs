//! Relay Mode's route: each connection is a stream on a carrier.

use super::http::{HttpClient, PlainRequest};
use super::Route;
use anyhow::Result;
use skymux_core::{CarrierPool, MuxStream, StreamEvent};
use skymux_proto::MAX_CHUNK_LEN;
use std::sync::Arc;
use std::task::Poll;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;

const TLS_RECORD_HEADER: usize = 5;
/// Largest TLS record: header plus 2^14 bytes.
const MAX_TLS_RECORD: usize = TLS_RECORD_HEADER + 16 * 1024;

fn looks_like_tls_client_hello(buf: &[u8]) -> bool {
    // TLS record header: ContentType=0x16 (Handshake), LegacyVersion=0x03 0x01..0x04, HandshakeType=0x01 (ClientHello)
    buf.len() >= 6 && buf[0] == 0x16 && buf[1] == 0x03 && buf[5] == 0x01
}

/// Read until `buf` holds the whole TLS record it starts with, and return whether the
/// record is all it holds. A ClientHello with post-quantum keys can arrive in pieces,
/// and a server that got only the first piece would never answer.
async fn read_whole_record<R: AsyncRead + Unpin>(
    rd: &mut R,
    buf: &mut Vec<u8>,
) -> std::io::Result<bool> {
    let record = TLS_RECORD_HEADER + usize::from(u16::from_be_bytes([buf[3], buf[4]]));
    if record > MAX_TLS_RECORD {
        return Ok(false);
    }
    while buf.len() < record {
        if rd.read_buf(buf).await? == 0 {
            return Ok(false);
        }
    }
    Ok(buf.len() == record)
}

/// Times a ClientHello is sent again after every carrier it was on stalled or died.
const HELLO_RESCUES: usize = 2;

/// Send a TLS ClientHello on two carriers and keep whichever answers first.
///
/// A ClientHello is at most a couple of kilobytes and carries no application data, so
/// sending it more than once is safe until the first reply reaches the browser. `hello`
/// must be that record alone: TLS early data after it could hold a request. The
/// second copy trims jitter and hides the loss of one carrier. If a handoff takes both,
/// the hello is sent again as soon as another carrier answers, so the browser sees a
/// slow connection and not a failed one.
///
/// Returns the winning stream and its first `Data` or `Fin`, or `None` if the
/// destination could not be reached.
async fn race_hello(
    pool: &Arc<CarrierPool>,
    mut primary: MuxStream,
    host: &str,
    port: u16,
    hello: &[u8],
) -> Option<(MuxStream, StreamEvent)> {
    let mut stuck = vec![primary.carrier().clone()];
    let mut legs = Vec::new();
    let backup = pool
        .open_stream_excluding(host, port, primary.carrier_id())
        .await;
    if primary.send_data(hello).await.is_ok() {
        legs.push(primary);
    }
    if let Ok(mut backup) = backup {
        stuck.push(backup.carrier().clone());
        if backup.send_data(hello).await.is_ok() {
            legs.push(backup);
        }
    }

    let mut rescues = 0;
    // A reset on a live carrier came from the relay: the destination refused or is
    // blocked, and asking again would only delay the browser's error page.
    let mut refused = false;
    loop {
        if legs.is_empty() && (refused || rescues == HELLO_RESCUES) {
            return None;
        }
        tokio::select! {
            (i, ev) = next_event(&mut legs) => {
                let mut leg = legs.swap_remove(i);
                match ev {
                    Some(ev @ (StreamEvent::Data(_) | StreamEvent::Fin)) => {
                        if i > 0 {
                            pool.record_hedged_failover();
                        }
                        for mut loser in legs {
                            loser.send_rst().await;
                        }
                        return Some((leg, ev));
                    }
                    _ => {
                        refused |= leg.carrier_alive();
                        leg.send_rst().await;
                    }
                }
            }
            rescue = pool.open_rescue(&stuck, host, port),
                if !refused && rescues < HELLO_RESCUES =>
            {
                rescues += 1;
                if let Ok(mut leg) = rescue {
                    stuck.push(leg.carrier().clone());
                    if leg.send_data(hello).await.is_ok() {
                        legs.push(leg);
                    }
                }
            }
        }
    }
}

/// The first event to arrive on any of `legs`, with the index of the leg.
async fn next_event(legs: &mut [MuxStream]) -> (usize, Option<StreamEvent>) {
    std::future::poll_fn(|cx| {
        for (i, leg) in legs.iter_mut().enumerate() {
            if let Poll::Ready(ev) = leg.poll_recv(cx) {
                return Poll::Ready((i, ev));
            }
        }
        Poll::Pending
    })
    .await
}

/// Close the app's connection with a reset. An ordinary close would make a download that
/// was cut off look complete.
fn reset_local(rd: OwnedReadHalf, wr: OwnedWriteHalf) {
    if let Ok(local) = rd.reunite(wr) {
        let _ = local.set_zero_linger();
    }
}

impl Route for CarrierPool {
    type Conn = MuxStream;

    fn express_pool(self: &Arc<Self>) -> Option<&Arc<CarrierPool>> {
        Some(self)
    }

    async fn dial(self: &Arc<Self>, host: &str, port: u16) -> Result<MuxStream> {
        self.open_stream(host, port).await
    }

    async fn tunnel(
        self: Arc<Self>,
        local: TcpStream,
        early: Vec<u8>,
        conn: MuxStream,
        host: &str,
        port: u16,
    ) -> Result<()> {
        let first = (!early.is_empty()).then_some(early);
        bridge_stream(local, conn, self, host, port, first).await
    }

    /// Everything after this request goes to the same server, but the app may send its next one
    /// for another host on this connection. Asking the server to close keeps requests apart.
    async fn plain_http(
        self: Arc<Self>,
        client: HttpClient,
        request: PlainRequest,
        conn: MuxStream,
    ) -> Result<()> {
        let mut first = request.head(true).into_bytes();
        let (local, early) = client.into_parts()?;
        first.extend_from_slice(&early);
        bridge_stream(local, conn, self, &request.host, request.port, Some(first)).await
    }
}

async fn bridge_stream(
    local: TcpStream,
    mut mux: MuxStream,
    pool: Arc<CarrierPool>,
    host: &str,
    port: u16,
    initial_payload: Option<Vec<u8>>,
) -> Result<()> {
    let (mut l_rd, mut l_wr) = local.into_split();

    if let Some(init) = initial_payload {
        mux.send_data(&init).await?;
    } else if pool.config().blackhole_watchdog {
        let mut first = Vec::with_capacity(4096);
        tokio::select! {
            // The server spoke first (SSH, SMTP): there is no request to protect.
            ev = mux.recv() => match ev {
                Some(StreamEvent::Data(d)) => l_wr.write_all(&d).await?,
                Some(StreamEvent::Fin) => {
                    let _ = l_wr.shutdown().await;
                    return Ok(());
                }
                _ => {
                    reset_local(l_rd, l_wr);
                    return Ok(());
                }
            },
            n = l_rd.read_buf(&mut first) => {
                match n {
                    Ok(0) => {
                        mux.send_fin().await;
                        return Ok(());
                    }
                    Ok(_) => {}
                    Err(_) => {
                        mux.send_rst().await;
                        return Ok(());
                    }
                }
                if looks_like_tls_client_hello(&first)
                    && read_whole_record(&mut l_rd, &mut first).await?
                {
                    let Some((winner, reply)) = race_hello(&pool, mux, host, port, &first).await
                    else {
                        reset_local(l_rd, l_wr);
                        return Ok(());
                    };
                    mux = winner;
                    match reply {
                        StreamEvent::Data(d) => l_wr.write_all(&d).await?,
                        _ => {
                            let _ = l_wr.shutdown().await;
                            return Ok(());
                        }
                    }
                } else if mux.send_data(&first).await.is_err() {
                    reset_local(l_rd, l_wr);
                    return Ok(());
                }
            }
        }
    }

    // Standard full-duplex pump after handshake / first byte
    let mut rbuf = vec![0u8; MAX_CHUNK_LEN];
    let mut local_eof = false;
    let send_credit = mux.send_credit();
    loop {
        tokio::select! {
            ev = mux.recv() => {
                match ev {
                    Some(StreamEvent::Data(d)) => {
                        if l_wr.write_all(&d).await.is_err() {
                            mux.send_rst().await;
                            break;
                        }
                    }
                    Some(StreamEvent::Fin) => {
                        let _ = l_wr.shutdown().await;
                        break;
                    }
                    Some(StreamEvent::EdgeResp(_)) | Some(StreamEvent::EdgeRespZstd(_)) => {}
                    Some(StreamEvent::Rst) | None => {
                        reset_local(l_rd, l_wr);
                        break;
                    }
                }
            }
            n = async {
                send_credit.ready().await;
                l_rd.read(&mut rbuf).await
            }, if !local_eof => {
                match n {
                    Ok(0) => {
                        local_eof = true;
                        mux.send_fin().await;
                    }
                    Ok(sz) => {
                        if mux.send_data(&rbuf[..sz]).await.is_err() {
                            reset_local(l_rd, l_wr);
                            break;
                        }
                    }
                    Err(_) => {
                        mux.send_rst().await;
                        break;
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn split_client_hello_is_reassembled() {
        let mut hello = vec![0x16, 3, 1, 0, 200, 1];
        hello.resize(205, 7);
        let mut rest = &hello[100..];
        let mut buf = hello[..100].to_vec();
        assert!(read_whole_record(&mut rest, &mut buf).await.unwrap());
        assert_eq!(buf, hello);
    }

    #[tokio::test]
    async fn early_data_after_the_hello_is_not_raced() {
        let mut buf = vec![0x16, 3, 1, 0, 1, 1];
        buf.extend_from_slice(&[0x17, 3, 3, 0, 1, 9]);
        assert!(!read_whole_record(&mut &[][..], &mut buf).await.unwrap());
    }
}
