//! Experimental: run the first carriers over QUIC and keep the TCP carriers as the fallback.

use std::sync::Arc;

use anyhow::Result;
use rustls::ClientConfig;
use skymux_quic::{client_bridge, QuicSettings};

pub(super) use skymux_quic::QuicGate;

use super::CarrierPool;
use crate::config::PoolConfig;

impl CarrierPool {
    /// Start a pool that prefers QUIC to an mTLS relay and falls back to TCP carriers when the
    /// network blocks UDP.
    pub fn start_with_quic(
        config: PoolConfig,
        tls_config: Arc<ClientConfig>,
        settings: QuicSettings,
    ) -> Result<Arc<Self>> {
        let gate = QuicGate::new(settings, &tls_config, config.server_name.clone())?;
        Self::start_inner(config, Some(tls_config), Some(gate))
    }

    /// Run carrier `idx` over QUIC. `None` means this carrier should use TCP.
    pub(super) async fn run_quic_carrier(&self, idx: usize) -> Option<Result<()>> {
        let gate = self.quic.as_ref()?;
        let lease = gate.connect(idx).await?;
        let conn = lease.connection().clone();
        let rtt_ms = conn.rtt().as_secs_f64() * 1000.0;
        let io = client_bridge(conn);
        Some(self.run_carrier_io(idx, io, rtt_ms, gate.label()).await)
    }
}
