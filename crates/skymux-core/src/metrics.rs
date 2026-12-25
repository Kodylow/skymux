use serde::{Deserialize, Serialize};
use std::time::{Instant, SystemTime};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CarrierSnapshot {
    pub id: usize,
    pub alive: bool,
    pub healthy: bool,
    pub ewma_rtt_ms: f64,
    /// Sent on this carrier and not acknowledged by the relay.
    pub in_flight_bytes: usize,
    pub congestion_control: String,
}

/// Why the pool cannot reach its relay. Serialized in snake case; apps match on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectFailureReason {
    /// The relay answered and refused the pass, token or client certificate.
    PassRejected,
    /// No usable answer: no network, a captive portal, or the relay is down.
    RelayUnreachable,
    /// The relay answered but a secure connection could not be set up, for example
    /// because its certificate is not the expected one.
    TlsFailed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectFailure {
    pub reason: ConnectFailureReason,
    pub at_unix_ms: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PoolMetrics {
    pub relay_addr: String,
    pub target_carriers: usize,
    pub live_carriers: usize,
    pub healthy_carriers: usize,
    pub active_streams: usize,
    /// Streams the destination has not answered yet.
    pub unanswered_streams: usize,
    pub total_streams_opened: u64,
    /// About how many pages and app screens were opened. See [`crate::PageCount`].
    pub pages_opened: u64,
    pub blackhole_evictions: u64,
    pub hedged_failovers: u64,
    pub edge_requests: u64,
    pub edge_cache_hits: u64,
    pub zstd_raw_bytes: u64,
    pub zstd_wire_bytes: u64,
    pub bytes_tx: u64,
    pub bytes_rx: u64,
    pub avg_rtt_ms: f64,
    pub optimistic_open: bool,
    pub priority_scheduling: bool,
    pub blackhole_watchdog: bool,
    /// The latest connection failure, or `None` once the relay is answering.
    pub last_failure: Option<ConnectFailure>,
    pub carriers: Vec<CarrierSnapshot>,
    pub extra_network: ExtraNetworkUse,
    /// Packets sent only as far as the first router, to have the Wi-Fi radio on when an answer comes.
    pub radio_nudges: u64,
}

/// What the second network does and has cost since the engine started.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExtraNetworkUse {
    /// It may be used. It turns off by itself once its allowance is used up.
    pub on: bool,
    /// Connections to the relay over it that work.
    pub carriers: usize,
    /// Everything sent and received over it, with an estimate of what packets add. Rather a little
    /// too much than too little.
    pub used_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticEvent {
    pub ts_unix_ms: u64,
    pub kind: String,
    pub carrier_id: Option<usize>,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AbProbeModeStats {
    pub ok: usize,
    pub total: usize,
    pub samples_ms: Vec<f64>,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub bytes: usize,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AbProbeRun {
    pub ts_unix_ms: u64,
    pub target_url: String,
    pub rounds: usize,
    pub baseline_direct: AbProbeModeStats,
    pub skymux_socks_e2e: AbProbeModeStats,
    pub skymux_edge_1rtt: Option<AbProbeModeStats>,
    pub socks_vs_direct_speedup: Option<f64>,
    pub edge_vs_direct_speedup: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticBundle {
    pub schema: String,
    pub version: String,
    pub os: String,
    pub arch: String,
    pub started_at_unix_ms: u64,
    pub uptime_secs: u64,
    pub metrics: PoolMetrics,
    pub ab_probes: Vec<AbProbeRun>,
    pub events: Vec<DiagnosticEvent>,
}

impl DiagnosticBundle {
    /// A report on this device with no events or speed tests in it.
    pub fn new(started_at: Instant, metrics: PoolMetrics) -> Self {
        let uptime = started_at.elapsed();
        let since_1970 = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        Self {
            schema: "skymux-diagnostics-v1".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            started_at_unix_ms: since_1970.saturating_sub(uptime).as_millis() as u64,
            uptime_secs: uptime.as_secs(),
            metrics,
            ab_probes: Vec::new(),
            events: Vec::new(),
        }
    }
}
