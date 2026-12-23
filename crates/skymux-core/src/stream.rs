use std::sync::Arc;
use std::task::{Context, Poll};

use anyhow::Result;
use bytes::Bytes;
use skymux_proto::{Frame, FrameType, MAX_CHUNK_LEN};
use tokio::sync::mpsc;

use crate::carrier::Carrier;

#[derive(Debug)]
pub enum StreamEvent {
    Data(Bytes),
    EdgeResp(Bytes),
    EdgeRespZstd(Bytes),
    Fin,
    Rst,
}

pub struct MuxStream {
    carrier: Arc<Carrier>,
    stream_id: u32,
    rx: mpsc::Receiver<StreamEvent>,
    bytes_sent: usize,
    used_lo: bool,
    closed: bool,
}

impl MuxStream {
    pub(crate) fn new(
        carrier: Arc<Carrier>,
        stream_id: u32,
        rx: mpsc::Receiver<StreamEvent>,
    ) -> Self {
        Self {
            carrier,
            stream_id,
            rx,
            bytes_sent: 0,
            used_lo: false,
            closed: false,
        }
    }

    pub fn stream_id(&self) -> u32 {
        self.stream_id
    }

    pub fn carrier_id(&self) -> usize {
        self.carrier.id
    }

    /// False once the carrier under this stream has died, as opposed to the relay
    /// or the destination having closed the stream.
    pub fn carrier_alive(&self) -> bool {
        self.carrier.is_alive()
    }

    pub fn carrier(&self) -> &Arc<Carrier> {
        &self.carrier
    }

    pub fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Option<StreamEvent>> {
        self.rx.poll_recv(cx)
    }

    pub async fn recv(&mut self) -> Option<StreamEvent> {
        self.rx.recv().await
    }

    /// Send data; the first 8 KiB of a stream are treated as high-priority
    /// (TLS ClientHello + HTTP request headers) when priority_scheduling is enabled.
    /// Once a stream transitions to lo_tx, all subsequent frames (including FIN)
    /// stay on lo_tx to preserve strict per-stream FIFO ordering.
    pub async fn send_data(&mut self, data: &[u8]) -> Result<()> {
        for chunk in data.chunks(MAX_CHUNK_LEN) {
            let high_prio = !self.used_lo && self.bytes_sent < 8192;
            if !high_prio {
                self.used_lo = true;
            }
            self.bytes_sent += chunk.len();
            self.carrier
                .send_frame(
                    Frame::new(
                        FrameType::Data,
                        self.stream_id,
                        Bytes::copy_from_slice(chunk),
                    ),
                    high_prio,
                )
                .await?;
        }
        Ok(())
    }

    pub async fn send_fin(&mut self) {
        if !self.closed {
            self.closed = true;
            let _ = self
                .carrier
                .send_frame(
                    Frame::new(FrameType::Fin, self.stream_id, Bytes::new()),
                    !self.used_lo,
                )
                .await;
        }
    }

    pub async fn send_rst(&mut self) {
        if !self.closed {
            self.closed = true;
            self.carrier.remove_stream(self.stream_id).await;
            let _ = self
                .carrier
                .send_frame(
                    Frame::new(FrameType::Rst, self.stream_id, Bytes::new()),
                    true,
                )
                .await;
        }
    }
}

impl Drop for MuxStream {
    fn drop(&mut self) {
        let (carrier, sid, closed) = (self.carrier.clone(), self.stream_id, self.closed);
        tokio::spawn(async move {
            carrier.remove_stream(sid).await;
            if !closed {
                let _ = carrier
                    .send_frame(Frame::new(FrameType::Rst, sid, Bytes::new()), true)
                    .await;
            }
        });
    }
}
