mod connect;
mod failure;
mod io;
mod maintenance;
mod power;

pub use power::DeviceEvent;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Result};
use bytes::Bytes;
use rustls::pki_types::ServerName;
use rustls::ClientConfig;
use skymux_proto::flow::{RecvWindow, SendCredit, RECV_QUEUE_FRAMES};
use skymux_proto::{Frame, FrameType, DEFAULT_STREAM_WINDOW};
use tokio::sync::{mpsc, oneshot, watch, Mutex, Notify, RwLock};
use tokio::time::Instant;

use crate::activity::Activity;
use crate::carrier::{Carrier, StreamEntry};
use crate::config::{validate_ws_transport_security, PoolConfig};
use crate::metrics::{AbProbeRun, DiagnosticBundle, DiagnosticEvent, PoolMetrics};
use crate::redaction::{scrub_endpoint_identifiers, scrub_probe_mode_stats};
use crate::stream::{MuxStream, StreamEvent};

use connect::KnownAddrs;
use failure::LastFailure;

/// How long a new request waits for a carrier when none is healthy.
const OPEN_DEADLINE: Duration = Duration::from_secs(8);
/// How long a request already sent keeps looking for a second chance.
const RESCUE_DEADLINE: Duration = Duration::from_secs(30);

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
    pub(super) started_at: Instant,
    started_at_unix_ms: u64,
    /// Carriers that stalled and were replaced, kept while their streams may still recover.
    pub(super) draining: Mutex<Vec<Arc<Carrier>>>,
    /// Signalled when carriers become usable, stall or are given up on.
    pub(super) carriers_changed: Notify,
    /// Bumped to cut reconnect waits short.
    pub(super) redial: watch::Sender<u64>,
    /// Bumped when the device changes network, to abandon dials bound to the old one.
    pub(super) network_epoch: watch::Sender<u64>,
    /// Wakes the watchdog ahead of its next heartbeat.
    pub(super) heartbeat_wake: Notify,
    /// Signalled per carrier slot when its carrier goes quiet for too long.
    pub(super) stalled: Vec<Notify>,
    pub(super) known_addrs: Mutex<KnownAddrs>,
    pub(super) last_failure: LastFailure,
    /// The relay has answered a ping since the pool started or the network changed.
    pub(super) accepted: AtomicBool,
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
                Some(skymux_net::build_wss_pinned_tls_config(pin)?)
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
        let server_name = skymux_net::parse_server_name(&config.server_name)
            .unwrap_or_else(|_| ServerName::try_from("localhost").unwrap());
        let started_at_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let stalled = (0..config.num_carriers).map(|_| Notify::new()).collect();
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
            draining: Mutex::default(),
            carriers_changed: Notify::new(),
            redial: watch::Sender::new(0),
            network_epoch: watch::Sender::new(0),
            heartbeat_wake: Notify::new(),
            stalled,
            known_addrs: Mutex::default(),
            last_failure: LastFailure::default(),
            accepted: AtomicBool::new(false),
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
            last_failure: self.last_failure.get(),
            carriers: snaps,
        }
    }

    pub async fn open_stream(&self, host: &str, port: u16) -> Result<MuxStream> {
        let deadline = Instant::now() + OPEN_DEADLINE;
        loop {
            let carrier = self.wait_for_carrier(deadline, None).await?;
            // An error means the OPEN never left this device, so another carrier can
            // take it. Each failure retires a carrier, so this cannot spin.
            let Ok((mut stream, ok_rx)) = self.open_on(carrier, host, port).await else {
                continue;
            };
            if !self.config.optimistic_open {
                match tokio::time::timeout(Duration::from_secs(10), ok_rx).await {
                    Ok(Ok(true)) => {}
                    _ => {
                        stream.send_rst().await;
                        return Err(anyhow!(
                            "relay rejected or timed out OPEN for {host}:{port}"
                        ));
                    }
                }
            }
            return Ok(stream);
        }
    }

    /// Open a stream to rescue requests waiting on `stuck` carriers. Waits until all of
    /// those have stalled or died, and takes a carrier heard from since this call. A handoff
    /// silences every carrier at once, but their verdicts come at slightly different times,
    /// so one that is merely not late yet may be just as dead.
    pub async fn open_rescue(
        &self,
        stuck: &[Arc<Carrier>],
        host: &str,
        port: u16,
    ) -> Result<MuxStream> {
        let since = Instant::now();
        let deadline = since + RESCUE_DEADLINE;
        loop {
            let carrier = self
                .wait_for_carrier(deadline, Some((stuck, since)))
                .await?;
            if let Ok((stream, _)) = self.open_on(carrier, host, port).await {
                return Ok(stream);
            }
        }
    }

    /// The best healthy carrier, waiting for one to connect if there is none. A `rescue`
    /// names stuck carriers: it first waits for all of them to stall, and only takes a
    /// carrier heard from since the given time.
    async fn wait_for_carrier(
        &self,
        deadline: Instant,
        rescue: Option<(&[Arc<Carrier>], Instant)>,
    ) -> Result<Arc<Carrier>> {
        let (stuck, heard_since) = rescue.unzip();
        loop {
            // Register before looking, so a carrier that connects in between still wakes us.
            let ready = self.carriers_changed.notified();
            tokio::pin!(ready);
            ready.as_mut().enable();
            if self.all_stalled(stuck.unwrap_or_default()).await {
                if let Some(c) = self.pick_carrier(None, heard_since).await {
                    return Ok(c);
                }
            }
            if self.last_failure.is_rejected() {
                return Err(anyhow!("the relay rejected this pass"));
            }
            self.redial_now();
            tokio::time::timeout_at(deadline, ready)
                .await
                .map_err(|_| anyhow!("no healthy carriers available"))?;
        }
    }

    async fn open_on(
        &self,
        carrier: Arc<Carrier>,
        host: &str,
        port: u16,
    ) -> Result<(MuxStream, oneshot::Receiver<bool>)> {
        let (ok_tx, ok_rx) = oneshot::channel();
        let stream = register_stream(&carrier, ok_tx).await;
        self.send_request(&carrier, Frame::open(stream.stream_id(), host, port))
            .await?;
        self.total_streams_opened.fetch_add(1, Ordering::Relaxed);
        Ok((stream, ok_rx))
    }

    /// Ask the relay for an Express page on up to `lanes` carriers at once, each of which brings a
    /// share of it. The carriers in `avoid` are used only when there are not enough others. See
    /// [`skymux_proto::express`].
    pub async fn open_express(
        &self,
        request: Bytes,
        lanes: usize,
        avoid: &[usize],
    ) -> Result<Vec<MuxStream>> {
        let first = self
            .wait_for_carrier(Instant::now() + OPEN_DEADLINE, None)
            .await?;
        let mut carriers: Vec<_> = self.carriers.read().await.values().cloned().collect();
        carriers.retain(|c| c.id != first.id);
        carriers.insert(0, first);
        carriers.sort_by_key(|c| avoid.contains(&c.id));
        let mut streams = Vec::with_capacity(lanes);
        for carrier in carriers {
            if streams.len() == lanes {
                break;
            }
            if !carrier.is_healthy() || self.is_stalled(&carrier).await {
                continue;
            }
            let (ok_tx, _) = oneshot::channel();
            let stream = register_stream(&carrier, ok_tx).await;
            let frame = Frame::new(FrameType::ExpressReq, stream.stream_id(), request.clone());
            if self.send_request(&carrier, frame).await.is_ok() {
                self.total_streams_opened.fetch_add(1, Ordering::Relaxed);
                streams.push(stream);
            }
        }
        if streams.is_empty() {
            return Err(anyhow!("no healthy carriers available"));
        }
        Ok(streams)
    }

    /// Send the frame that starts a stream already registered on `carrier`.
    async fn send_request(&self, carrier: &Arc<Carrier>, frame: Frame) -> Result<()> {
        let sid = frame.stream_id;
        carrier.inflight_opens.fetch_add(1, Ordering::Relaxed);
        if let Err(e) = carrier.send_frame(frame, true).await {
            carrier.remove_stream(sid).await;
            // The writer is gone, so nothing else can be sent on this carrier either.
            self.retire(carrier).await;
            return Err(e);
        }
        Ok(())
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
        let carrier = match exclude_carrier {
            // A backup leg is only worth sending now.
            Some(_) => self
                .pick_carrier(exclude_carrier, None)
                .await
                .ok_or_else(|| anyhow!("no healthy carrier available for edge request"))?,
            None => {
                self.wait_for_carrier(Instant::now() + OPEN_DEADLINE, None)
                    .await?
            }
        };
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
        let request = Frame::new(FrameType::EdgeReq, sid, payload);
        self.send_request(&carrier, request).await?;
        if exclude_carrier.is_none() {
            self.edge_requests.fetch_add(1, Ordering::Relaxed);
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
            .pick_carrier(Some(exclude_carrier), None)
            .await
            .ok_or_else(|| anyhow!("no alternate healthy carrier available"))?;
        let (stream, _) = self.open_on(carrier, host, port).await?;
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
