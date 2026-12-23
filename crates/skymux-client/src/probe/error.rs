//! Why a probe failed, and how long it may take.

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
