//! Measures the hop between this device and its router or the plane's access point, apart from the
//! internet behind it, and says what slows it down.
//!
//! Needs no special rights. Pings to the router never leave the local network.

mod causes;
mod radio_info;
mod sample;
mod stats;

pub use causes::{causes, Observed, WifiCause, WifiCauseKind};
pub use radio_info::RadioInfo;
pub use sample::{cost_of_rest, find_router, ping_router, HopPlan, RestCost};
pub use stats::{HopStats, Pause};

use serde::{Deserialize, Serialize};
use std::net::IpAddr;

/// One ping to the router.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Answer {
    /// Since the first ping.
    pub sent_ms: f64,
    /// `None` if no answer came.
    pub rtt_ms: Option<f64>,
}

/// Every ping of one run, in the order sent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WifiHop {
    pub router: IpAddr,
    pub answers: Vec<Answer>,
}
