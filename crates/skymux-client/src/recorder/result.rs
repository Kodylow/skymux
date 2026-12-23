//! What a recording holds.

use super::packets::{PacketRun, UdpCheck};
use super::ports::PortResult;
use super::speed::Transfer;
use serde::{Deserialize, Serialize};

/// One recording. It holds no addresses and no network name.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WifiRecord {
    pub schema: String,
    /// Seconds since 1970.
    pub recorded_at: u64,
    pub skymux_version: String,
    pub platform: String,
    /// What the caller knows about the flight, such as the airline or a note.
    pub context: serde_json::Value,
    pub seconds: f64,
    pub summary: Summary,
    /// Round trips of small encrypted requests on an open connection. Equipment on the plane can
    /// answer a handshake itself, but not these.
    pub reply_ms: Vec<f64>,
    pub ports: Vec<PortResult>,
    /// QUIC on UDP port 443, by host.
    pub quic: Vec<UdpCheck>,
    /// Time between two packets to one target.
    pub packet_interval_ms: f64,
    /// Small packets sent while nothing else was going on.
    pub quiet: Vec<PacketRun>,
    pub transfers: Vec<Transfer>,
    /// Connections opened at the start and left idle until the end.
    pub held: Vec<HeldConnection>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeldConnection {
    pub port: u16,
    pub idle_seconds: f64,
    pub survived: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Summary {
    /// Median round trip to a server on the ground.
    pub delay_ms: Option<f64>,
    /// Something on the way accepts connections itself, long before the server could have.
    pub handshakes_answered_early: bool,
    /// Packets lost on a quiet link, there and back together.
    pub loss_percent: Option<f64>,
    /// Where the true figure lies, with 95% confidence.
    pub loss_range_percent: Option<(f64, f64)>,
    /// The longest run of packets lost one after another, which spare repair data has to cover.
    pub most_lost_in_a_row: Option<usize>,
    /// Packets lost while downloading over eight connections.
    pub loss_busy_percent: Option<f64>,
    pub download_mbps: Option<f64>,
    pub download_one_connection_mbps: Option<f64>,
    pub upload_mbps: Option<f64>,
    pub udp_works: bool,
    pub quic_works: bool,
    pub ports_open: Vec<u16>,
    pub ports_blocked: Vec<u16>,
    pub idle_connections_dropped: bool,
}
