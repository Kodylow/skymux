use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use skymux_proto::Frame;
use tokio::time::Instant;
use tokio_rustls::TlsConnector;
use tracing::{debug, warn};

use crate::carrier::Carrier;

use super::CarrierPool;

impl CarrierPool {
    pub(super) async fn pick_carrier(&self, exclude_id: Option<usize>) -> Option<Arc<Carrier>> {
        let all: Vec<Arc<Carrier>> = self
            .carriers
            .read()
            .await
            .values()
            .filter(|c| c.is_healthy() && Some(c.id) != exclude_id)
            .cloned()
            .collect();
        if all.is_empty() {
            return None;
        }
        let rr = self.rr.fetch_add(1, Ordering::Relaxed) as usize;
        let mut scored = Vec::with_capacity(all.len());
        for c in all {
            let (ld, rtt) = c.current_load().await;
            let inflight = c.inflight_opens.load(Ordering::Relaxed);
            let q_lo = c.lo_tx.max_capacity().saturating_sub(c.lo_tx.capacity());
            let q_hi = c.hi_tx.max_capacity().saturating_sub(c.hi_tx.capacity());
            // Separate idle carriers (bucket 0) from active bulk carriers (bucket 2)
            let busy_bucket: u8 = if ld < 4096.0 && q_lo == 0 {
                0
            } else if ld < 65536.0 {
                1
            } else {
                2
            };
            let key = (
                busy_bucket,
                q_hi,
                inflight,
                (ld / 4096.0) as u64,
                q_lo,
                (rtt / 50.0) as u64,
                (c.id + rr) % 97,
            );
            scored.push((key, c));
        }
        scored.sort_by_key(|(k, _)| *k);
        scored.into_iter().next().map(|(_, c)| c)
    }

    pub(super) async fn keepalive_and_watchdog_loop(&self) {
        let mut seq: u64 = 0;
        loop {
            if self.config.blackhole_watchdog {
                self.activity.wait_active().await;
                if !self.awaiting_pong().await {
                    self.activity.wait_idle().await;
                }
            } else {
                tokio::time::sleep(Duration::from_secs(12)).await;
            }
            seq += 1;
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            let list: Vec<Arc<Carrier>> = self.carriers.read().await.values().cloned().collect();
            for c in list {
                if !c.is_alive() {
                    continue;
                }
                if self.config.blackhole_watchdog {
                    let should_evict = {
                        let mut st = c.load.lock().await;
                        if let Some(sent_at) = st.pending_ping_sent {
                            let stall_limit =
                                Duration::from_millis((st.ewma_rtt_ms * 2.3).max(1600.0) as u64);
                            let now = Instant::now();
                            now.duration_since(sent_at) > stall_limit
                                && now.duration_since(st.last_rx) > stall_limit
                        } else {
                            st.pending_ping_sent = Some(Instant::now());
                            false
                        }
                    };
                    if should_evict {
                        warn!(
                            carrier = c.id,
                            "blackhole watchdog evicting stalled carrier"
                        );
                        self.blackhole_evictions.fetch_add(1, Ordering::Relaxed);
                        self.record_event(
                            "blackhole_evict",
                            Some(c.id),
                            "watchdog evicted stalled carrier",
                        )
                        .await;
                        c.mark_dead().await;
                        self.carriers.write().await.remove(&c.id);
                        continue;
                    }
                }
                let _ = c.send_frame(Frame::ping(seq, now_ms), true).await;
            }
        }
    }

    async fn awaiting_pong(&self) -> bool {
        for c in self.carriers.read().await.values() {
            if c.is_alive() && c.load.lock().await.pending_ping_sent.is_some() {
                return true;
            }
        }
        false
    }

    pub(super) async fn maintain_carrier(&self, idx: usize) {
        let connector = self
            .tls_config
            .as_ref()
            .map(|c| TlsConnector::from(c.clone()));
        let mut backoff = Duration::from_millis(300);

        loop {
            self.activity.wait_online().await;
            let res = self.run_single_carrier(idx, connector.as_ref()).await;
            if let Err(ref e) = res {
                debug!(carrier = idx, error = %e, "carrier disconnected");
                self.record_event("carrier_disconnect", Some(idx), format!("{e}"))
                    .await;
            }
            self.carriers.write().await.remove(&idx);
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 3 / 2).min(Duration::from_secs(5));
        }
    }
}
