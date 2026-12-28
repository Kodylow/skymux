//! What the control address answers from.

use crate::mode::{Mode, Proxies, Status};
use crate::trouble::{Lookout, Trouble};
use serde::Serialize;
use skymux_net::PerIpRateLimiter;
use std::sync::Arc;
use std::time::Duration;

pub(crate) struct ControlServerState {
    pub(crate) mode: Mode,
    pub(crate) proxies: Proxies,
    pub(crate) lookout: Arc<Lookout>,
    pub(crate) rate_limiter: PerIpRateLimiter,
    pub(crate) header_timeout: Duration,
}

#[derive(Serialize)]
pub(crate) struct StatusResponse {
    #[serde(flatten)]
    pub(crate) status: Status,
    /// Where the HTTP proxy listens, which also serves Express pages.
    pub(crate) http_port: u16,
    /// Why nothing loads, if anything is wrong.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) trouble: Option<Trouble>,
}
