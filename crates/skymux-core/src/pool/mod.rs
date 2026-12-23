mod io;
mod maintenance;
pub(crate) mod power;

pub use power::DeviceEvent;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Result};
use bytes::Bytes;
use rustls::pki_types::ServerName;
use rustls::ClientConfig;
use skymux_proto::flow::{RecvWindow, SendCredit, RECV_QUEUE_FRAMES};
use skymux_proto::{Frame, FrameType, DEFAULT_STREAM_WINDOW};
use tokio::sync::{mpsc, oneshot, Mutex, RwLock};

use self::power::Activity;
use crate::carrier::{Carrier, StreamEntry};
use crate::config::{validate_ws_transport_security, PoolConfig};
use crate::metrics::{AbProbeRun, DiagnosticBundle, DiagnosticEvent, PoolMetrics};
use crate::redaction::{scrub_endpoint_identifiers, scrub_probe_mode_stats};
use crate::spki;
use crate::stream::{MuxStream, StreamEvent};

pub struct CarrierPool {
    pub(super) config: PoolConfig,
    pub(super) tls_config: Option<Arc<ClientConfig>>,
    pub(super) server_name: ServerName<'static>,
    pub(super) carriers: Arc<RwLock<HashMap<usize, Arc<Carrier>>>>,
    pub(super) rr: AtomicU64,
    total_streams_opened: AtomicU64,
    pub(super) blackhole_evictions: Arc<AtomicU64>,
    hedged_failovers: Arc<AtomicU64>,
    edge_requests: AtomicU64,
    edge_cache_hits: AtomicU64,
    zstd_raw_bytes: AtomicU64,
    zstd_wire_bytes: AtomicU64,
    pub(super) bytes_tx: Arc<AtomicU64>,
    pub(super) bytes_rx: Arc<AtomicU64>,
    started_at: Instant,
    started_at_unix_ms: u64,
    pub(super) activity: Arc<Activity>,
    events: Mutex<VecDeque<DiagnosticEvent>>,
    ab_probes: Mutex<VecDeque<AbProbeRun>>,
}

async fn register_stream(carrier: &Arc<Carrier>, open_ok: oneshot::Sender<bool>) -> MuxStream {
    let sid = carrier.next_sid.fetch_add(1, Ordering::Relaxed);
    let (rx_tx, rx) = mpsc::channel(RECV_QUEUE_FRAMES);
    let recv_window = Arc::new(RecvWindow::new(DEFAULT_STREAM_WINDOW));
    let mut streams = carrier.streams.lock().await;
    let send_credit = Arc::new(SendCredit::new(DEFAULT_STREAM_WINDOW));
    streams.insert(
        sid,
        StreamEntry {
            rx_tx,
            open_ok: Some(open_ok),
            got_first_byte: false,
            send_credit: send_credit.clone(),
            recv_window: recv_window.clone(),
        },
    );
    drop(streams);
    MuxStream::new(carrier.clone(), sid, rx, send_credit, recv_window)
}

impl CarrierPool {
    pub fn start(config: PoolConfig, tls_config: Arc<ClientConfig>) -> Result<Arc<Self>> {
        Self::start_inner(config, Some(tls_config))
    }

    /// Start a carrier pool targeting a WebSocket (`ws://` or `wss://`) relay such as a Replit Reserved VM.
    pub fn start_ws(config: PoolConfig) -> Result<Arc<Self>> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let is_wss = config.relay_addr.to_ascii_lowercase().starts_with("wss://");
        let tls_cfg = match config.relay_spki_pin_sha256.as_deref() {
            Some(pin) => {
                if !is_wss {
                    return Err(anyhow!("relay_spki_pin_sha256 requires a wss:// relay URL"));
                }
                Some(spki::build_wss_pinned_tls_config(pin)?)
            }
            None if is_wss => {
                let mut roots = rustls::RootCertStore::empty();
                roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
                let provider = Arc::new(rustls::crypto::ring::default_provider());
                let cfg = ClientConfig::builder_with_provider(provider)
                    .with_safe_default_protocol_versions()
                    .map_err(|e| anyhow!("rustls protocol versions error: {e}"))?
                    .with_root_certificates(roots)
                    .with_no_client_auth();
                Some(Arc::new(cfg))
            }
            None => None,
        };
        Self::start_inner(config, tls_cfg)
    }

    fn start_inner(config: PoolConfig, tls_config: Option<Arc<ClientConfig>>) -> Result<Arc<Self>> {
        validate_ws_transport_security(&config)?;
        let server_name = skymux_proto::parse_server_name(&config.server_name)
            .unwrap_or_else(|_| ServerName::try_from("localhost").unwrap());
        let started_at_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let pool = Arc::new(Self {
            config,
            tls_config,
            server_name,
            carriers: Arc::new(RwLock::new(HashMap::new())),
            rr: AtomicU64::new(0),
            total_streams_opened: AtomicU64::new(0),
            blackhole_evictions: Arc::new(AtomicU64::new(0)),
            hedged_failovers: Arc::new(AtomicU64::new(0)),
            edge_requests: AtomicU64::new(0),
            edge_cache_hits: AtomicU64::new(0),
            zstd_raw_bytes: AtomicU64::new(0),
            zstd_wire_bytes: AtomicU64::new(0),
            bytes_tx: Arc::new(AtomicU64::new(0)),
            bytes_rx: Arc::new(AtomicU64::new(0)),
            started_at: Instant::now(),
            started_at_unix_ms,
            activity: Arc::new(Activity::new()),
            events: Mutex::new(VecDeque::with_capacity(256)),
            ab_probes: Mutex::new(VecDeque::with_capacity(32)),
        });

        for idx in 1..=pool.config.num_carriers {
            let p = pool.clone();
            tokio::spawn(async move {
                p.maintain_carrier(idx).await;
            });
        }

        let p_ka = pool.clone();
        tokio::spawn(async move {
            p_ka.keepalive_and_watchdog_loop().await;
        });

        Ok(pool)
    }

    pub fn config(&self) -> &PoolConfig {
        &self.config
    }

    pub async fn record_event(
        &self,
        kind: impl Into<String>,
        carrier_id: Option<usize>,
        detail: impl Into<String>,
    ) {
        let ts_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let mut evs = self.events.lock().await;
        if evs.len() >= 256 {
            evs.pop_front();
        }
        evs.push_back(DiagnosticEvent {
            ts_unix_ms,
            kind: kind.into(),
            carrier_id,
            detail: scrub_endpoint_identifiers(&detail.into()),
        });
    }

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
        PoolMetrics {
            relay_addr: self.config.relay_addr.clone(),
            target_carriers: self.config.num_carriers,
            live_carriers: live,
            healthy_carriers: healthy,
            total_streams_opened: self.total_streams_opened.load(Ordering::Relaxed),
            blackhole_evictions: self.blackhole_evictions.load(Ordering::Relaxed),
            hedged_failovers: self.hedged_failovers.load(Ordering::Relaxed),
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
            carriers: snaps,
        }
    }

    pub async fn open_stream(&self, host: &str, port: u16) -> Result<MuxStream> {
        let deadline = Instant::now() + Duration::from_secs(8);
        let carrier = loop {
            if let Some(c) = self.pick_carrier(None).await {
                break c;
            }
            if Instant::now() >= deadline {
                return Err(anyhow!("no healthy carriers available"));
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        };

        let (ok_tx, ok_rx) = oneshot::channel();
        let stream = register_stream(&carrier, ok_tx).await;
        let sid = stream.stream_id();
        carrier.inflight_opens.fetch_add(1, Ordering::Relaxed);
        self.total_streams_opened.fetch_add(1, Ordering::Relaxed);

        if let Err(e) = carrier.send_frame(Frame::open(sid, host, port), true).await {
            carrier.streams.lock().await.remove(&sid);
            carrier.inflight_opens.fetch_sub(1, Ordering::Relaxed);
            return Err(e);
        }

        if !self.config.optimistic_open {
            match tokio::time::timeout(Duration::from_secs(10), ok_rx).await {
                Ok(Ok(true)) => {}
                _ => {
                    carrier.streams.lock().await.remove(&sid);
                    return Err(anyhow!(
                        "relay rejected or timed out OPEN for {host}:{port}"
                    ));
                }
            }
        }

        Ok(stream)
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

    /// Send a 1-RTT Ground-Side Edge HTTP/HTTPS request on a carrier and return (carrier_id, rx).
    pub async fn send_edge_request(
        &self,
        payload: Bytes,
        exclude_carrier: Option<usize>,
    ) -> Result<(usize, mpsc::Receiver<StreamEvent>)> {
        let carrier = self
            .pick_carrier(exclude_carrier)
            .await
            .ok_or_else(|| anyhow!("no healthy carrier available for edge request"))?;
        let sid = carrier.next_sid.fetch_add(1, Ordering::Relaxed);
        let (rx_tx, rx) = mpsc::channel(4);
        {
            let mut streams = carrier.streams.lock().await;
            streams.insert(
                sid,
                StreamEntry {
                    rx_tx,
                    open_ok: None,
                    got_first_byte: false,
                    send_credit: Arc::new(SendCredit::new(0)),
                    recv_window: Arc::new(RecvWindow::new(0)),
                },
            );
        }
        carrier.inflight_opens.fetch_add(1, Ordering::Relaxed);
        if exclude_carrier.is_none() {
            self.edge_requests.fetch_add(1, Ordering::Relaxed);
        }
        if let Err(e) = carrier
            .send_frame(Frame::new(FrameType::EdgeReq, sid, payload), true)
            .await
        {
            carrier.streams.lock().await.remove(&sid);
            carrier.inflight_opens.fetch_sub(1, Ordering::Relaxed);
            return Err(e);
        }
        Ok((carrier.id, rx))
    }

    pub async fn open_stream_excluding(
        &self,
        host: &str,
        port: u16,
        exclude_carrier: usize,
    ) -> Result<MuxStream> {
        let carrier = self
            .pick_carrier(Some(exclude_carrier))
            .await
            .ok_or_else(|| anyhow!("no alternate healthy carrier available"))?;

        let (ok_tx, _ok_rx) = oneshot::channel();
        let stream = register_stream(&carrier, ok_tx).await;
        let sid = stream.stream_id();
        carrier.inflight_opens.fetch_add(1, Ordering::Relaxed);
        self.total_streams_opened.fetch_add(1, Ordering::Relaxed);
        if let Err(e) = carrier.send_frame(Frame::open(sid, host, port), true).await {
            carrier.streams.lock().await.remove(&sid);
            carrier.inflight_opens.fetch_sub(1, Ordering::Relaxed);
            return Err(e);
        }
        Ok(stream)
    }

    pub async fn avg_rtt_ms(&self) -> f64 {
        let list: Vec<Arc<Carrier>> = self.carriers.read().await.values().cloned().collect();
        let mut sum = 0.0;
        let mut n = 0;
        for c in list {
            if c.is_healthy() {
                let (_, rtt) = c.current_load().await;
                sum += rtt;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_ws_rejects_plaintext_ws_with_bearer_token_by_default() {
        let mut cfg = PoolConfig::default();
        cfg.relay_addr = "ws://relay.example.com/mux".to_string();
        cfg.auth_token = Some("super-secret-token".to_string());
        cfg.allow_insecure_ws = false;
        assert!(CarrierPool::start_ws(cfg).is_err());
    }
}
