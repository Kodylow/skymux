pub mod runners;
pub mod url;

#[cfg(test)]
mod tests;

pub use runners::{
    probe_http_via_edge_pinned, probe_http_via_socks_with_policy, run_ab_probe,
    run_ab_probe_with_policy, run_ab_probe_with_policy_and_deadline,
};
pub use url::{
    parse_probe_url, resolve_and_validate_probe_target,
    resolve_and_validate_probe_target_with_deadline, validate_egress_addrs, ParsedProbeUrl,
};

use std::net::{IpAddr, SocketAddr};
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

pub fn build_pinned_edge_url(target_addr: SocketAddr, path: &str) -> String {
    let host_fmt = match target_addr.ip() {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => format!("[{v6}]"),
    };
    if target_addr.port() == 80 {
        format!("http://{host_fmt}{path}")
    } else {
        format!("http://{host_fmt}:{}{path}", target_addr.port())
    }
}
