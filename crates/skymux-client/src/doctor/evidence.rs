//! What one check measured. Everything the verdict rests on is in here, so a saved check can be
//! judged again without a network.

use crate::radio_info::RadioInfo;
use serde::{Deserialize, Serialize};

/// Where the packets of a [`Track`] turn round.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Point {
    /// The Wi-Fi router, so only the Wi-Fi lies in between.
    Router,
    /// A large service that is close to almost everyone.
    Internet,
}

/// Small packets sent to one place at a steady pace during the whole check.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Track {
    pub point: Point,
    /// When each packet left, in milliseconds since the check began.
    pub sent_ms: Vec<f64>,
    /// Its round trip, or `None` if no answer came.
    pub rtt_ms: Vec<Option<f64>>,
}

/// A stretch of the check, in milliseconds since it began.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Span {
    pub from: f64,
    pub to: f64,
}

impl Span {
    pub fn seconds(self) -> f64 {
        ((self.to - self.from) / 1000.0).max(0.0)
    }
}

/// A download or upload that fills the link.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Load {
    pub span: Span,
    /// Milliseconds since the check began, and the bytes moved by then.
    pub progress: Vec<(f64, u64)>,
    pub failed_connections: usize,
}

/// Bytes that crossed this device's network interface, from every app.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counters {
    pub received: u64,
    pub sent: u64,
}

/// How quickly a name server answered questions about well-known names.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NameServer {
    /// One entry per question; `None` if no usable answer came.
    pub answer_ms: Vec<Option<f64>>,
}

/// The same server reached over IPv4 and IPv6.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Ipv6 {
    /// The device has an IPv6 route, so apps try IPv6 first.
    pub offered: bool,
    pub connect_ms: Option<f64>,
}

/// One website the person asked about.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Site {
    pub host: String,
    /// Round trips of new connections, the network's share.
    pub connect_ms: Vec<Option<f64>>,
    /// From sending the request to the first byte of the answer.
    pub first_byte_ms: Option<f64>,
}

/// The Boost server this device uses. No entries mean that its name could not be looked up.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Relay {
    pub connect_ms: Vec<Option<f64>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Evidence {
    pub seconds: f64,
    /// `Some(false)` when the network answers with its own page.
    pub signed_in: Option<bool>,
    pub has_router: bool,
    /// Empty on devices that don't tell, and without Wi-Fi.
    #[serde(default)]
    pub radio: RadioInfo,
    pub tracks: Vec<Track>,
    /// Nothing but small packets from us.
    pub quiet: Span,
    /// Bytes on the interface during `quiet`, ours included.
    pub quiet_traffic: Option<Counters>,
    pub one_download: Load,
    pub download: Load,
    pub upload: Load,
    /// The name server this network told the device to use.
    pub own_names: Option<NameServer>,
    /// A public one, over the same network.
    pub public_names: NameServer,
    pub ipv6: Ipv6,
    /// Answers to full-size and to small packets, out of the same number sent.
    pub big_packets: (u32, u32),
    pub site: Option<Site>,
    pub relay: Option<Relay>,
}
