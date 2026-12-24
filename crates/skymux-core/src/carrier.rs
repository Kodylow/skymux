use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::{anyhow, Result};
use skymux_net::SendQueue;
use skymux_proto::session::Outbox;
use skymux_proto::{Frame, Network};
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio::time::Instant;

use crate::metrics::CarrierSnapshot;
use crate::stream::StreamEvent;

pub(crate) struct LoadState {
    pub(crate) ewma_rtt_ms: f64,
    /// False until a pong arrives; before that `ewma_rtt_ms` is guessed from the dial.
    pub(crate) rtt_sampled: bool,
    /// Smoothed deviation of the RTT samples from `ewma_rtt_ms`.
    pub(crate) rtt_var_ms: f64,
    /// When the relay last showed signs of life: a frame, or a bulk upload being acknowledged.
    pub(crate) last_rx: Instant,
    /// Most bytes ever seen acknowledged by the other end of the TCP connection.
    pub(crate) acked_bytes: u64,
    /// When `acked_bytes` last grew.
    pub(crate) last_acked: Instant,
    pub(crate) pending_ping_sent: Option<Instant>,
    pub(crate) last_ping: Instant,
    pub(crate) congestion_control: String,
}

impl LoadState {
    pub(crate) fn record_rtt_sample(&mut self, sample_ms: f64) {
        if self.rtt_sampled {
            let off = (sample_ms - self.ewma_rtt_ms).abs();
            self.rtt_var_ms = 0.75 * self.rtt_var_ms + 0.25 * off;
            self.ewma_rtt_ms = 0.7 * self.ewma_rtt_ms + 0.3 * sample_ms;
        } else {
            self.rtt_var_ms = sample_ms / 2.0;
            self.ewma_rtt_ms = sample_ms;
            self.rtt_sampled = true;
        }
    }
}

pub struct Carrier {
    pub id: usize,
    pub(crate) alive: AtomicBool,
    pub(crate) healthy: AtomicBool,
    /// The relay has let this device in, as far as the transport can tell. Pages may use the carrier
    /// before.
    pub(crate) let_in: Arc<AtomicBool>,
    /// Its name within the session.
    pub(crate) lane: u32,
    pub(crate) network: Network,
    pub(crate) outbox: Arc<Outbox>,
    /// Edge requests waiting for their response. Unlike streams, they end with the carrier.
    pub(crate) edge_requests: Mutex<HashMap<u32, mpsc::Sender<StreamEvent>>>,
    pub(crate) load: Mutex<LoadState>,
    /// Bytes of frames handed to the socket.
    pub(crate) written_bytes: AtomicU64,
    /// Taken when the carrier dies, because it keeps the socket open.
    pub(crate) send_queue: std::sync::Mutex<Option<SendQueue>>,
    pub(crate) cancel_tx: Mutex<Option<oneshot::Sender<()>>>,
}

impl Carrier {
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    pub fn is_healthy(&self) -> bool {
        self.alive.load(Ordering::Relaxed) && self.healthy.load(Ordering::Relaxed)
    }

    pub(crate) fn is_let_in(&self) -> bool {
        self.let_in.load(Ordering::Relaxed)
    }

    /// Sends a frame that belongs to this carrier rather than to the session.
    pub(crate) fn send_frame(&self, frame: Frame) -> Result<()> {
        if self.is_alive() && self.outbox.send_on(self.lane, frame) {
            Ok(())
        } else {
            Err(anyhow!("carrier {} is closed", self.id))
        }
    }

    fn lock_send_queue(&self) -> std::sync::MutexGuard<'_, Option<SendQueue>> {
        self.send_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Frame bytes the other end of the TCP connection has acknowledged, slightly
    /// underestimated because TLS overhead is not counted as written.
    pub(crate) fn acked_bytes(&self) -> Option<u64> {
        let queued = self.lock_send_queue().as_ref()?.unacked_bytes()?;
        let written = self.written_bytes.load(Ordering::Relaxed);
        Some(written.saturating_sub(queued))
    }

    /// See [`SendQueue::got_large_packet`].
    pub(crate) fn got_large_packet(&self) -> Option<bool> {
        self.lock_send_queue().as_ref()?.got_large_packet()
    }

    pub async fn mark_dead(&self) {
        self.alive.store(false, Ordering::Relaxed);
        self.healthy.store(false, Ordering::Relaxed);
        self.outbox.close_lane(self.lane);
        drop(self.lock_send_queue().take());
        if let Some(tx) = self.cancel_tx.lock().await.take() {
            let _ = tx.send(());
        }
        for (_, waiting) in self.edge_requests.lock().await.drain() {
            let _ = waiting.try_send(StreamEvent::Rst);
        }
    }

    pub(crate) async fn snapshot(&self) -> CarrierSnapshot {
        let st = self.load.lock().await;
        CarrierSnapshot {
            id: self.id,
            alive: self.is_alive(),
            healthy: self.is_healthy() && self.is_let_in(),
            ewma_rtt_ms: (st.ewma_rtt_ms * 10.0).round() / 10.0,
            in_flight_bytes: self.outbox.in_flight(self.lane),
            congestion_control: st.congestion_control.clone(),
        }
    }
}
