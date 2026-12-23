use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use quinn::congestion::{BbrConfig, ControllerFactory, CubicConfig, NewRenoConfig};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{ClientConfig, ServerConfig, TransportConfig, VarInt};

use crate::satellite::SatelliteConfig;

pub const ALPN: &[u8] = b"skymux-quic/1";

/// Matches the relay's `max_streams_per_carrier` default, plus the ping stream.
const MAX_STREAMS: u32 = 257;
const HANDSHAKE_RTT: Duration = Duration::from_millis(600);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CongestionControl {
    Cubic,
    NewReno,
    Bbr,
    /// Cubic that ignores loss while no queue is building. See `satellite.rs`.
    Satellite,
}

impl CongestionControl {
    pub fn name(self) -> &'static str {
        match self {
            Self::Cubic => "cubic",
            Self::NewReno => "newreno",
            Self::Bbr => "bbr",
            Self::Satellite => "satellite",
        }
    }
}

impl FromStr for CongestionControl {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "cubic" => Ok(Self::Cubic),
            "newreno" => Ok(Self::NewReno),
            "bbr" => Ok(Self::Bbr),
            "satellite" => Ok(Self::Satellite),
            other => Err(anyhow!(
                "unknown congestion control {other:?}; expected satellite, bbr, cubic or newreno"
            )),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct QuicTuning {
    pub congestion_control: CongestionControl,
    /// Bytes the sender may put in flight before the first acknowledgement.
    pub initial_window: u64,
}

impl Default for QuicTuning {
    fn default() -> Self {
        Self {
            congestion_control: CongestionControl::Satellite,
            // Two connections then open with what eight TCP carriers send between them in their
            // first flight (8 carriers x 10 segments x 1460 bytes).
            initial_window: 4 * 10 * 1460,
        }
    }
}

impl QuicTuning {
    fn controller(&self) -> Arc<dyn ControllerFactory + Send + Sync> {
        match self.congestion_control {
            CongestionControl::Cubic => {
                let mut c = CubicConfig::default();
                c.initial_window(self.initial_window);
                Arc::new(c)
            }
            CongestionControl::NewReno => {
                let mut c = NewRenoConfig::default();
                c.initial_window(self.initial_window);
                Arc::new(c)
            }
            CongestionControl::Satellite => Arc::new(SatelliteConfig {
                initial_window: self.initial_window,
            }),
            CongestionControl::Bbr => {
                let mut c = BbrConfig::default();
                c.initial_window(self.initial_window);
                Arc::new(c)
            }
        }
    }

    fn transport(&self, stream_window: u32, connection_window: u32) -> TransportConfig {
        let mut t = TransportConfig::default();
        t.congestion_controller_factory(self.controller())
            .initial_rtt(HANDSHAKE_RTT)
            .stream_receive_window(VarInt::from_u32(stream_window))
            .receive_window(VarInt::from_u32(connection_window))
            .send_window(16 * 1024 * 1024)
            .max_concurrent_uni_streams(VarInt::from_u32(0))
            .datagram_receive_buffer_size(None);
        t
    }
}

/// QUIC server settings built from the relay's existing mTLS configuration.
pub fn server_config(tls: &rustls::ServerConfig, tuning: &QuicTuning) -> Result<ServerConfig> {
    let mut tls = tls.clone();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    tls.max_early_data_size = 0;
    let crypto = QuicServerConfig::try_from(tls).context("QUIC server TLS config")?;
    let mut cfg = ServerConfig::with_crypto(Arc::new(crypto));
    // Uploads are smaller than downloads, and one relay holds many connections, so the relay
    // buffers less per connection than the client does.
    let mut transport = tuning.transport(2 * 1024 * 1024, 4 * 1024 * 1024);
    transport.max_concurrent_bidi_streams(VarInt::from_u32(MAX_STREAMS));
    cfg.transport_config(Arc::new(transport));
    Ok(cfg)
}

/// QUIC client settings built from the client's existing mTLS configuration.
pub fn client_config(tls: &rustls::ClientConfig, tuning: &QuicTuning) -> Result<ClientConfig> {
    let mut tls = tls.clone();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    tls.enable_early_data = false;
    let crypto = QuicClientConfig::try_from(tls).context("QUIC client TLS config")?;
    let mut cfg = ClientConfig::new(Arc::new(crypto));
    // A stream may have 80 Mbps in flight at 600 ms. The connection window has to be several
    // times larger: the relay's unsent download data uses it up, and once it is gone small
    // responses wait for the next window update, which is seconds away on a slow link.
    let mut transport = tuning.transport(6 * 1024 * 1024, 32 * 1024 * 1024);
    transport.max_concurrent_bidi_streams(VarInt::from_u32(0));
    cfg.transport_config(Arc::new(transport));
    Ok(cfg)
}
