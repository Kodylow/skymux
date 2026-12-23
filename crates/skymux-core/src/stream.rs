use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

use anyhow::Result;
use bytes::Bytes;
use skymux_proto::flow::{RecvWindow, SendCredit, WindowTuner};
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
    send_credit: Arc<SendCredit>,
    recv_window: Arc<RecvWindow>,
    tuner: WindowTuner,
    bytes_sent: usize,
    used_lo: bool,
    fin_sent: bool,
    fin_received: bool,
    reset: bool,
}

impl MuxStream {
    pub(crate) fn new(
        carrier: Arc<Carrier>,
        stream_id: u32,
        rx: mpsc::Receiver<StreamEvent>,
        send_credit: Arc<SendCredit>,
        recv_window: Arc<RecvWindow>,
    ) -> Self {
        Self {
            carrier,
            stream_id,
            rx,
            send_credit,
            recv_window,
            tuner: WindowTuner::default(),
            bytes_sent: 0,
            used_lo: false,
            fin_sent: false,
            fin_received: false,
            reset: false,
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

    /// Like [`recv`](Self::recv), but grants the relay no credit, so it suits only the first
    /// events of a stream.
    pub fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Option<StreamEvent>> {
        self.rx.poll_recv(cx).map(|event| self.note_received(event))
    }

    /// Receives the next event. Calling this again tells the relay that the previous data was
    /// handled, so a caller that stops calling pauses only this stream. Cancel safe.
    pub async fn recv(&mut self) -> Option<StreamEvent> {
        let early = match self.recv_window.grant_due(self.tuner.target()) {
            // Data keeps arriving while the control queue is full, so do not wait for a slot alone.
            Some(credit) => tokio::select! {
                biased;
                permit = self.carrier.hi_tx.reserve() => {
                    if let Ok(permit) = permit {
                        self.recv_window.record_grant(credit);
                        permit.send(Frame::window_update(self.stream_id, credit));
                    }
                    None
                }
                event = self.rx.recv() => Some(event),
            },
            None => None,
        };
        let event = match early {
            Some(event) => event,
            None => self.rx.recv().await,
        };
        self.note_received(event)
    }

    fn note_received(&mut self, event: Option<StreamEvent>) -> Option<StreamEvent> {
        match &event {
            Some(StreamEvent::Data(data)) => {
                self.recv_window.consume(data.len());
                self.tuner
                    .consume(data.len(), self.carrier.min_rtt(), Instant::now());
            }
            Some(StreamEvent::Fin) => self.fin_received = true,
            Some(StreamEvent::Rst) => self.reset = true,
            _ => {}
        }
        event
    }

    /// Credit for sending on this stream. Wait for it before reading data to send, so that a
    /// paused upload does not stop the caller from receiving.
    pub fn send_credit(&self) -> Arc<SendCredit> {
        self.send_credit.clone()
    }

    /// Send data, waiting for the relay to grant credit when it has fallen behind. The first 8 KiB
    /// of a stream are treated as high-priority (TLS ClientHello + HTTP request headers) when
    /// priority_scheduling is enabled.
    /// Once a stream transitions to lo_tx, all subsequent frames (including FIN)
    /// stay on lo_tx to preserve strict per-stream FIFO ordering.
    pub async fn send_data(&mut self, data: &[u8]) -> Result<()> {
        for chunk in data.chunks(MAX_CHUNK_LEN) {
            let high_prio = !self.used_lo && self.bytes_sent < 8192;
            if !high_prio {
                self.used_lo = true;
            }
            self.bytes_sent += chunk.len();
            self.send_credit.ready().await;
            self.send_credit.consume(chunk.len());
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
        if !self.fin_sent && !self.reset {
            self.fin_sent = true;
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
        if !self.reset {
            self.reset = true;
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
        if self.reset {
            return;
        }
        // The relay keeps a stream until both directions finish. Without this Rst it would wait
        // forever for credit that nobody is left to grant.
        let finished = self.fin_sent && self.fin_received;
        let carrier = self.carrier.clone();
        let sid = self.stream_id;
        tokio::spawn(async move {
            carrier.remove_stream(sid).await;
            if !finished {
                let _ = carrier
                    .send_frame(Frame::new(FrameType::Rst, sid, Bytes::new()), true)
                    .await;
            }
        });
    }
}
