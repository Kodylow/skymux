mod fetch;
pub mod runners;
pub mod url;

#[cfg(test)]
mod tests;

pub(crate) use fetch::{header, parse_status, PUBLIC_TLS};
pub use runners::{
    compare_with_direct, probe_http_via_edge_pinned, probe_http_via_socks_with_policy,
    run_ab_probe, run_ab_probe_with_policy, run_ab_probe_with_policy_and_deadline,
};
pub use url::{
    parse_probe_url, resolve_and_validate_probe_target,
    resolve_and_validate_probe_target_with_deadline, validate_egress_addrs, ParsedProbeUrl,
};

use std::net::SocketAddr;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeError {
    BadRequest(String),
    Blocked(String),
    Busy(String),
    Timeout(String),
    Internal(String),
}

impl std::fmt::Display for ProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProbeError::BadRequest(msg)
            | ProbeError::Blocked(msg)
            | ProbeError::Busy(msg)
            | ProbeError::Timeout(msg)
            | ProbeError::Internal(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ProbeError {}

pub(crate) fn remaining_timeout(
    deadline: Instant,
    cap: Duration,
) -> std::result::Result<Duration, ProbeError> {
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return Err(ProbeError::Timeout(
            "diagnostic probe exceeded total deadline".to_string(),
        ));
    }
    Ok(rem.min(cap))
}

/// The probe URL with its host replaced by an address that has already been checked.
pub fn build_pinned_edge_url(target_addr: SocketAddr, url: &ParsedProbeUrl) -> String {
    ParsedProbeUrl {
        host: target_addr.ip().to_string(),
        port: target_addr.port(),
        ..url.clone()
    }
    .canonical_url()
}
