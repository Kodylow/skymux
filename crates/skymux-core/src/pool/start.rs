//! Starts a pool and its background work.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Result};
use rustls::pki_types::ServerName;
use rustls::ClientConfig;
use skymux_net::Radio;
use skymux_proto::session::Outbox;
use tokio::sync::{watch, Mutex, Notify, RwLock};
use tokio::time::Instant;

use crate::activity::{Activity, Demand};
use crate::config::{is_ws_url, validate_ws_transport_security, PoolConfig};
use crate::pages::PageCount;
use crate::stream::StreamTable;

use super::addrs::Relay;
use super::extra::EXTRA_CARRIERS;
use super::failure::LastFailure;
use super::state::{random_session, CarrierPool};
use super::width::Width;

/// Most bytes kept in memory for sending, over all streams.
const MAX_UNSENT_MEMORY: usize = 64 * 1024 * 1024;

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
        let session = random_session()?;
        let outbox = Outbox::new(MAX_UNSENT_MEMORY, config.priority_scheduling);
        let stalled = (0..config.num_carriers + EXTRA_CARRIERS)
            .map(|_| Notify::new())
            .collect();
        let home = match &config.relay_addr_file {
            Some(file) => Relay::saved_in(file, &config.relay_addr),
            None => Relay::new(&config.relay_addr),
        };
        home.ports.learn(config.relay_ports.iter().copied());
        // A relay with certificates has no way to offer it.
        let offered = (!is_ws_url(&config.relay_addr)).then_some(false);
        let pool = Arc::new(Self {
            relay: std::sync::Mutex::new(home.clone()),
            home,
            sisters: watch::Sender::new(Vec::new()),
            prepared: std::sync::Mutex::default(),
            config,
            tls_config,
            server_name,
            carriers: Arc::new(RwLock::new(HashMap::new())),
            rr: AtomicU64::new(0),
            total_streams_opened: AtomicU64::new(0),
            pages: PageCount::default(),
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
            streams: Arc::new(StreamTable::new(outbox)),
            session: std::sync::Mutex::new(session),
            next_lane: AtomicU32::new(1),
            session_known: AtomicBool::new(false),
            offers_sealed_express: watch::Sender::new(offered),
            calls: std::sync::Mutex::default(),
            calls_moved: AtomicBool::new(false),
            cut_off_since: Mutex::default(),
            draining: Mutex::default(),
            ports_learned: Notify::new(),
            carriers_changed: Notify::new(),
            redial: watch::Sender::new(0),
            dials: AtomicU32::new(0),
            network_epoch: watch::Sender::new(0),
            heartbeat_wake: Notify::new(),
            stalled,
            width: Width::new(),
            small_packets: AtomicBool::new(false),
            last_awake: std::sync::Mutex::new(SystemTime::now()),
            demand: Demand::new(),
            extra: watch::Sender::new(None),
            extra_used: AtomicU64::new(0),
            extra_epoch: watch::Sender::new(0),
            extra_limit: AtomicU64::new(0),
            early: Arc::default(),
            lessons: watch::Sender::default(),
            last_failure: LastFailure::default(),
            accepted: AtomicBool::new(false),
            was_accepted: AtomicBool::new(false),
            activity: Arc::new(Activity::new()),
            radio: Arc::new(Radio::default()),
            events: Mutex::new(VecDeque::with_capacity(256)),
            ab_probes: Mutex::new(VecDeque::with_capacity(32)),
        });

        for idx in 1..=pool.config.num_carriers {
            let p = pool.clone();
            tokio::spawn(async move {
                p.maintain_carrier(idx).await;
            });
        }

        for idx in 1..=EXTRA_CARRIERS {
            let (p, idx) = (pool.clone(), pool.config.num_carriers + idx);
            tokio::spawn(async move {
                p.maintain_extra_carrier(idx).await;
            });
        }

        let radio = pool.radio.clone();
        tokio::spawn(async move { radio.run().await });

        if pool.config.sister_of.is_none() {
            let p_route = pool.clone();
            tokio::spawn(async move {
                p_route.stay_with_nearest_relay().await;
            });
        }

        let p_ka = pool.clone();
        tokio::spawn(async move {
            p_ka.keepalive_and_watchdog_loop().await;
        });

        Ok(pool)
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
