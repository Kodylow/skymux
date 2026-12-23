use anyhow::Result;
use skymux_core::{MuxStream, StreamEvent};
use skymux_proto::MAX_CHUNK_LEN;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;

/// Close the app's connection with a reset. An ordinary close would make a download that
/// was cut off look complete.
fn reset_local(rd: OwnedReadHalf, wr: OwnedWriteHalf) {
    if let Ok(local) = rd.reunite(wr) {
        let _ = local.set_zero_linger();
    }
}

/// Moves bytes between an app's connection and a stream until both are done.
pub(crate) async fn bridge_stream(
    local: TcpStream,
    mut mux: MuxStream,
    initial_payload: Option<Vec<u8>>,
) -> Result<()> {
    let (mut l_rd, mut l_wr) = local.into_split();
    if let Some(init) = initial_payload {
        mux.send_data(&init).await?;
    }
    let mut rbuf = vec![0u8; MAX_CHUNK_LEN];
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
                        reset_local(l_rd, l_wr);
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
