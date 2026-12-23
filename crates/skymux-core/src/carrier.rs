use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use skymux_proto::flow::{RecvWindow, SendCredit};
use skymux_proto::Frame;
use tokio::sync::{mpsc, oneshot, Mutex};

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
    pub(crate) last_rx: Instant,
    pub(crate) pending_ping_sent: Option<Instant>,
    pub(crate) congestion_control: String,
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
    pub(crate) bytes_tx: Arc<AtomicU64>,
    pub(crate) bytes_rx: Arc<AtomicU64>,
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

    pub(crate) async fn record_load(&self, n: usize) {
        let mut st = self.load.lock().await;
        let now = Instant::now();
        let dt = now.duration_since(st.ts).as_secs_f64();
        if dt > 0.0 {
            st.bytes *= 0.35_f64.powf(dt);
            st.ts = now;
        }
        st.bytes += n as f64;
    }

    pub(crate) async fn current_load(&self) -> (f64, f64) {
        let st = self.load.lock().await;
        let dt = Instant::now().duration_since(st.ts).as_secs_f64();
        (st.bytes * 0.35_f64.powf(dt), st.ewma_rtt_ms)
    }

    pub async fn send_frame(&self, frame: Frame, high_priority: bool) -> Result<()> {
        if !self.is_alive() {
            return Err(anyhow!("carrier {} is closed", self.id));
        }
        let n = frame.payload.len() + skymux_proto::HEADER_LEN;
        self.record_load(n).await;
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

    pub async fn mark_dead(&self) {
        self.alive.store(false, Ordering::Relaxed);
        self.healthy.store(false, Ordering::Relaxed);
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
