use std::collections::HashMap;

use anyhow::{bail, Result};
use quinn::Connection;
use skymux_proto::{read_frame, write_frame, Frame, FrameType, PROTO_MAGIC};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tracing::debug;

use crate::priority::{PrioritySend, SendQueue};

/// Kept small: bytes parked here are ahead of any priority decision QUIC can make.
const BRIDGE_BUFFER: usize = 64 * 1024;
const STREAM_QUEUE_FRAMES: usize = 32;

/// Present a QUIC connection as the single framed byte stream the client's carrier loop expects,
/// splitting it into one QUIC stream per mux stream on the wire.
///
/// Dropping the returned stream closes the connection; losing the connection ends the stream.
pub fn client_bridge(conn: Connection) -> DuplexStream {
    let (local, remote) = tokio::io::duplex(BRIDGE_BUFFER);
    let (from_carrier, to_carrier) = tokio::io::split(remote);
    let (merged_tx, merged_rx) = mpsc::channel(STREAM_QUEUE_FRAMES);
    tokio::spawn(merge_inbound(merged_rx, to_carrier));
    tokio::spawn(async move {
        let res = tokio::select! {
            r = split_outbound(&conn, from_carrier, merged_tx) => r,
            e = conn.closed() => Err(e.into()),
        };
        if let Err(e) = res {
            debug!(error = %e, "QUIC carrier bridge ended");
        }
        conn.close(0u32.into(), b"");
    });
    local
}

async fn merge_inbound(mut frames: mpsc::Receiver<Frame>, mut out: WriteHalf<DuplexStream>) {
    while let Some(frame) = frames.recv().await {
        if write_frame(&mut out, &frame).await.is_err() {
            return;
        }
    }
    let _ = out.shutdown().await;
}

async fn split_outbound(
    conn: &Connection,
    from_carrier: ReadHalf<DuplexStream>,
    merged: mpsc::Sender<Frame>,
) -> Result<()> {
    let mut from_carrier = BufReader::with_capacity(BRIDGE_BUFFER, from_carrier);
    let mut magic = [0u8; PROTO_MAGIC.len()];
    from_carrier.read_exact(&mut magic).await?;
    if &magic != PROTO_MAGIC {
        bail!("invalid protocol magic");
    }

    let send_queue = SendQueue::default();
    let mut queues: HashMap<u32, mpsc::Sender<Frame>> = HashMap::new();
    // Dropping the set when this function ends cancels every stream task.
    let mut tasks = JoinSet::new();
    loop {
        let frame = read_frame(&mut from_carrier).await?;
        while tasks.try_join_next().is_some() {}
        let sid = frame.stream_id;
        let kind = frame.frame_type;
        let starts_stream = matches!(kind, FrameType::Open | FrameType::EdgeReq | FrameType::Ping);
        if starts_stream && !queues.contains_key(&sid) {
            queues.retain(|_, q| !q.is_closed());
            let (tx, rx) = mpsc::channel(STREAM_QUEUE_FRAMES);
            queues.insert(sid, tx);
            tasks.spawn(run_stream(
                conn.clone(),
                send_queue.clone(),
                sid,
                rx,
                merged.clone(),
            ));
        }
        // Frames for a stream the relay already finished are dropped, as the relay would do.
        if let Some(queue) = queues.get(&sid) {
            let closed = queue.send(frame).await.is_err();
            if closed || matches!(kind, FrameType::Fin | FrameType::Rst | FrameType::EdgeReq) {
                queues.remove(&sid);
            }
        }
    }
}

async fn run_stream(
    conn: Connection,
    send_queue: SendQueue,
    sid: u32,
    mut outbound: mpsc::Receiver<Frame>,
    merged: mpsc::Sender<Frame>,
) {
    let Ok((send, recv)) = conn.open_bi().await else {
        return;
    };
    let mut send = PrioritySend::new(send, send_queue);
    let mut recv = BufReader::new(recv);

    // Returns once the local side abandons the stream.
    let send_frames = async {
        send.write_all(PROTO_MAGIC).await?;
        while let Some(frame) = outbound.recv().await {
            if frame.frame_type == FrameType::Rst {
                return Ok::<(), anyhow::Error>(());
            }
            write_frame(&mut send, &frame).await?;
        }
        // Half-closed: the relay stops serving a stream whose QUIC side ends, so keep it open
        // until the response is complete.
        std::future::pending().await
    };
    // Returns once the relay has sent the last frame of the stream.
    let receive_frames = async {
        loop {
            let frame = match read_frame(&mut recv).await {
                Ok(frame) => frame,
                Err(_) if sid == 0 => return,
                Err(_) => Frame::new(FrameType::Rst, sid, Vec::new()),
            };
            let last = matches!(
                frame.frame_type,
                FrameType::Fin | FrameType::Rst | FrameType::EdgeResp | FrameType::EdgeRespZstd
            );
            if merged.send(frame).await.is_err() || last {
                return;
            }
        }
    };

    let abandoned = tokio::select! {
        _ = send_frames => true,
        () = receive_frames => false,
    };
    if abandoned {
        // Resetting both directions stops retransmission of data nobody will read.
        send.reset();
        let _ = recv.get_mut().stop(0u32.into());
    }
}
