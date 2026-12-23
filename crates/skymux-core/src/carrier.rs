use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use skymux_net::SendQueue;
use skymux_proto::flow::{RecvWindow, SendCredit};
use skymux_proto::{Frame, FrameType};
use tokio::sync::{mpsc, oneshot, Mutex, MutexGuard};
use tokio::time::Instant;

use crate::activity::Activity;
use crate::metrics::CarrierSnapshot;
use crate::stream::StreamEvent;

pub(crate) struct StreamEntry {
    pub(crate) rx_tx: mpsc::Sender<StreamEvent>,
    pub(crate) open_ok: Option<oneshot::Sender<bool>>,
    pub(crate) got_first_byte: bool,
    pub(crate) send_credit: Arc<SendCredit>,
    pub(crate) recv_window: Arc<RecvWindow>,
}

impl Drop for StreamEntry {
    fn drop(&mut self) {
        // The stream is over, so a sender still waiting for credit must wake and find that out.
        self.send_credit.close();
    }
}

pub(crate) struct LoadState {
    pub(crate) bytes: f64,
    pub(crate) ts: Instant,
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
    pub(crate) next_sid: AtomicU32,
    pub(crate) inflight_opens: AtomicU32,
    pub(crate) hi_tx: mpsc::Sender<Frame>,
    pub(crate) lo_tx: mpsc::Sender<Frame>,
    pub(crate) priority_scheduling: bool,
    pub(crate) streams: Mutex<HashMap<u32, StreamEntry>>,
    pub(crate) min_rtt_ms: AtomicU32,
    pub(crate) load: Mutex<LoadState>,
    /// Traffic counted since the last [`Carrier::settle_load`].
    pub(crate) unsettled_bytes: AtomicU64,
    pub(crate) bytes_tx: Arc<AtomicU64>,
    pub(crate) bytes_rx: Arc<AtomicU64>,
    pub(crate) activity: Arc<Activity>,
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

    /// The lowest round trip seen, which leaves out time spent in queues.
    pub(crate) fn min_rtt(&self) -> Duration {
        Duration::from_millis(u64::from(self.min_rtt_ms.load(Ordering::Relaxed)))
    }

    /// Counts `n` bytes of traffic without touching the clock or the load lock.
    fn count_traffic(&self, n: usize) {
        self.unsettled_bytes.fetch_add(n as u64, Ordering::Relaxed);
    }

    /// Moves counted traffic into the decaying load. The reader and writer call this once per
    /// batch of frames, because doing it per frame dominates the cost of small frames.
    pub(crate) async fn settle_load(&self) -> MutexGuard<'_, LoadState> {
        let mut st = self.load.lock().await;
        let now = Instant::now();
        let dt = now.duration_since(st.ts).as_secs_f64();
        st.bytes *= 0.35_f64.powf(dt);
        st.bytes += self.unsettled_bytes.swap(0, Ordering::Relaxed) as f64;
        st.ts = now;
        st
    }

    pub(crate) fn count_received(&self, n: usize) {
        self.bytes_rx.fetch_add(n as u64, Ordering::Relaxed);
        self.count_traffic(n);
    }

    /// Forgets a stream, and stops counting it as an unanswered open if no data ever came back.
    pub(crate) async fn remove_stream(&self, stream_id: u32) {
        let removed = self.streams.lock().await.remove(&stream_id);
        if removed.is_some_and(|entry| !entry.got_first_byte) {
            let _ = self
                .inflight_opens
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_sub(1));
        }
    }

    pub(crate) async fn current_load(&self) -> (f64, f64) {
        let st = self.settle_load().await;
        (st.bytes, st.ewma_rtt_ms)
    }

    pub async fn send_frame(&self, frame: Frame, high_priority: bool) -> Result<()> {
        if !self.is_alive() {
            return Err(anyhow!("carrier {} is closed", self.id));
        }
        if frame.frame_type != FrameType::Ping {
            self.activity.record_traffic();
        }
        let n = frame.payload.len() + skymux_proto::HEADER_LEN;
        self.count_traffic(n);
        self.bytes_tx.fetch_add(n as u64, Ordering::Relaxed);
        let tx = if self.priority_scheduling && high_priority {
            &self.hi_tx
        } else {
            &self.lo_tx
        };
        tx.send(frame)
            .await
            .map_err(|_| anyhow!("carrier {} write queue closed", self.id))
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

    pub async fn mark_dead(&self) {
        self.alive.store(false, Ordering::Relaxed);
        self.healthy.store(false, Ordering::Relaxed);
        drop(self.lock_send_queue().take());
        if let Some(tx) = self.cancel_tx.lock().await.take() {
            let _ = tx.send(());
        }
        let mut streams = self.streams.lock().await;
        for (_, mut entry) in streams.drain() {
            if let Some(ok_tx) = entry.open_ok.take() {
                let _ = ok_tx.send(false);
            }
            let _ = entry.rx_tx.try_send(StreamEvent::Rst);
        }
    }

    pub async fn snapshot(&self) -> CarrierSnapshot {
        let (ld, rtt) = self.current_load().await;
        let active_streams = self.streams.lock().await.len();
        let cc = self.load.lock().await.congestion_control.clone();
        CarrierSnapshot {
            id: self.id,
            alive: self.is_alive(),
            healthy: self.is_healthy(),
            active_streams,
            inflight_opens: self.inflight_opens.load(Ordering::Relaxed),
            ewma_rtt_ms: (rtt * 10.0).round() / 10.0,
            decayed_load_bytes: ld.round(),
            queued_hi: self
                .hi_tx
                .max_capacity()
                .saturating_sub(self.hi_tx.capacity()),
            queued_lo: self
                .lo_tx
                .max_capacity()
                .saturating_sub(self.lo_tx.capacity()),
            congestion_control: cc,
        }
    }
}
