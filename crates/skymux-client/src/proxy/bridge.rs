//! Relay Mode's route: each connection is a stream over the carriers.

use super::request::{HttpClient, PlainRequest};
use super::route::Route;
use crate::app_stream::AppStream;
use anyhow::Result;
use skymux_core::{CarrierPool, MuxStream, StreamEvent};
use skymux_proto::MAX_CHUNK_LEN;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// What an app's connection reads into while it sends little, as most do most of the time.
const MIN_READ_LEN: usize = 4 * 1024;

impl Route for CarrierPool {
    type Conn = MuxStream;

    fn express_pool(self: &Arc<Self>) -> Option<&Arc<CarrierPool>> {
        Some(self)
    }

    async fn dial(self: &Arc<Self>, host: &str, port: u16) -> Result<MuxStream> {
        self.open_stream(host, port).await
    }

    async fn tunnel<S: AppStream>(
        self: Arc<Self>,
        local: S,
        early: Vec<u8>,
        conn: MuxStream,
        _host: &str,
        _port: u16,
    ) -> Result<()> {
        let first = (!early.is_empty()).then_some(early);
        bridge_stream(local, conn, first).await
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
        bridge_stream(local, conn, Some(first)).await
    }
}

/// Moves bytes between an app's connection and a stream until both are done.
async fn bridge_stream<S: AppStream>(
    local: S,
    mut mux: MuxStream,
    initial_payload: Option<Vec<u8>>,
) -> Result<()> {
    let (mut l_rd, mut l_wr) = local.into_halves();
    if let Some(init) = initial_payload {
        mux.send_data(&init).await?;
    }
    let mut rbuf = vec![0u8; MIN_READ_LEN];
    let mut local_eof = false;
    let send_room = mux.send_room();
    loop {
        tokio::select! {
            ev = mux.recv() => {
                match ev {
                    Some(StreamEvent::Data(d)) => {
                        if l_wr.write_all(&d).await.is_err() {
                            mux.send_rst();
                            break;
                        }
                    }
                    Some(StreamEvent::Fin) => {
                        let _ = l_wr.shutdown().await;
                        break;
                    }
                    Some(StreamEvent::EdgeResp(_)) | Some(StreamEvent::EdgeRespZstd(_)) => {}
                    Some(StreamEvent::Rst) | None => {
                        S::reset(l_rd, l_wr);
                        break;
                    }
                }
            }
            n = async {
                send_room.ready().await;
                l_rd.read(&mut rbuf).await
            }, if !local_eof => {
                match n {
                    Ok(0) => {
                        local_eof = true;
                        mux.send_fin();
                    }
                    Ok(sz) => {
                        // The other direction tells how the stream ended.
                        local_eof = mux.send_data(&rbuf[..sz]).await.is_err();
                        if sz == rbuf.len() && sz < MAX_CHUNK_LEN {
                            rbuf = vec![0; (sz * 4).min(MAX_CHUNK_LEN)];
                        } else if sz < MIN_READ_LEN && rbuf.len() > MIN_READ_LEN {
                            rbuf = vec![0; MIN_READ_LEN];
                        }
                    }
                    Err(_) => {
                        mux.send_rst();
                        break;
                    }
                }
            }
        }
    }
    Ok(())
}
