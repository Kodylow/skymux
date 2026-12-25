//! Numbers and events for the dashboard and for problem reports.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::carrier::Carrier;
use crate::metrics::{AbProbeRun, DiagnosticBundle, PoolMetrics};
use crate::redaction::{scrub_endpoint_identifiers, scrub_probe_mode_stats};

use super::state::CarrierPool;

impl CarrierPool {
    pub async fn record_ab_probe(&self, mut run: AbProbeRun) {
        run.baseline_direct = scrub_probe_mode_stats(run.baseline_direct);
        run.skymux_socks_e2e = scrub_probe_mode_stats(run.skymux_socks_e2e);
        run.skymux_edge_1rtt = run.skymux_edge_1rtt.map(scrub_probe_mode_stats);
        let mut probes = self.ab_probes.lock().await;
        if probes.len() >= 32 {
            probes.pop_front();
        }
        probes.push_back(run);
    }

    pub async fn diagnostic_bundle(&self) -> DiagnosticBundle {
        let mut metrics = self.metrics().await;
        metrics.relay_addr = scrub_endpoint_identifiers(&metrics.relay_addr);
        let events = self
            .events
            .lock()
            .await
            .iter()
            .cloned()
            .map(|mut ev| {
                ev.detail = scrub_endpoint_identifiers(&ev.detail);
                ev
            })
            .collect();
        let ab_probes = self
            .ab_probes
            .lock()
            .await
            .iter()
            .cloned()
            .map(|mut run| {
                run.baseline_direct = scrub_probe_mode_stats(run.baseline_direct);
                run.skymux_socks_e2e = scrub_probe_mode_stats(run.skymux_socks_e2e);
                run.skymux_edge_1rtt = run.skymux_edge_1rtt.map(scrub_probe_mode_stats);
                run
            })
            .collect();
        DiagnosticBundle {
            schema: "skymux-diagnostics-v1".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            started_at_unix_ms: self.started_at_unix_ms,
            uptime_secs: self.started_at.elapsed().as_secs(),
            metrics,
            ab_probes,
            events,
        }
    }

    pub async fn metrics(&self) -> PoolMetrics {
        let list: Vec<Arc<Carrier>> = self.carriers.read().await.values().cloned().collect();
        let mut snaps = Vec::with_capacity(list.len());
        let mut rtt_sum = 0.0;
        let mut live = 0usize;
        let mut healthy = 0usize;
        for c in list {
            let s = c.snapshot().await;
            if s.alive {
                live += 1;
                rtt_sum += s.ewma_rtt_ms;
            }
            if s.healthy {
                healthy += 1;
            }
            snaps.push(s);
        }
        snaps.sort_by_key(|s| s.id);
        let (active_streams, unanswered_streams) = self.streams.count();
        PoolMetrics {
            relay_addr: self.relay().name.to_string(),
            target_carriers: self.width.of(self.config.num_carriers),
            live_carriers: live,
            healthy_carriers: healthy,
            active_streams,
            unanswered_streams,
            total_streams_opened: self.total_streams_opened.load(Ordering::Relaxed),
            pages_opened: self.pages.get(),
            blackhole_evictions: self.blackhole_evictions.load(Ordering::Relaxed),
            hedged_failovers: self.hedged_failovers.load(Ordering::Relaxed)
                + self.streams.outbox.rescued(),
            edge_requests: self.edge_requests.load(Ordering::Relaxed),
            edge_cache_hits: self.edge_cache_hits.load(Ordering::Relaxed),
            zstd_raw_bytes: self.zstd_raw_bytes.load(Ordering::Relaxed),
            zstd_wire_bytes: self.zstd_wire_bytes.load(Ordering::Relaxed),
            bytes_tx: self.bytes_tx.load(Ordering::Relaxed),
            bytes_rx: self.bytes_rx.load(Ordering::Relaxed),
            avg_rtt_ms: if live > 0 {
                (rtt_sum / live as f64 * 10.0).round() / 10.0
            } else {
                0.0
            },
            optimistic_open: self.config.optimistic_open,
            priority_scheduling: self.config.priority_scheduling,
            blackhole_watchdog: self.config.blackhole_watchdog,
            last_failure: self.last_failure.get(),
            carriers: snaps,
            extra_network: self.extra_use().await,
            radio_nudges: self.radio.nudges(),
        }
    }

    pub fn record_hedged_failover(&self) {
        self.hedged_failovers.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_edge_compression(&self, raw_bytes: u64, wire_bytes: u64) {
        self.zstd_raw_bytes.fetch_add(raw_bytes, Ordering::Relaxed);
        self.zstd_wire_bytes
            .fetch_add(wire_bytes, Ordering::Relaxed);
    }

    pub fn record_edge_cache_hit(&self) {
        self.edge_cache_hits.fetch_add(1, Ordering::Relaxed);
    }

    pub async fn avg_rtt_ms(&self) -> f64 {
        let list: Vec<Arc<Carrier>> = self.carriers.read().await.values().cloned().collect();
        let mut sum = 0.0;
        let mut n = 0;
        for c in list {
            if c.is_healthy() {
                sum += c.load.lock().await.ewma_rtt_ms;
                n += 1;
            }
        }
        if n > 0 {
            sum / n as f64
        } else {
            600.0
        }
    }
}
