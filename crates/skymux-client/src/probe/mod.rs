//! The speed test and the page check behind the dashboard and the apps.

mod error;
mod fetch;
pub mod runners;
pub mod url;

#[cfg(test)]
mod tests;

pub use error::ProbeError;
pub(crate) use fetch::{header, parse_status, PUBLIC_TLS};
pub use runners::{
    compare_with_direct, probe_http_via_edge_pinned, probe_http_via_socks_with_policy,
    run_ab_probe, run_ab_probe_with_policy, run_ab_probe_with_policy_and_deadline,
};
pub use url::{
    build_pinned_edge_url, parse_probe_url, resolve_and_validate_probe_target,
    resolve_and_validate_probe_target_with_deadline, validate_egress_addrs, ParsedProbeUrl,
};
