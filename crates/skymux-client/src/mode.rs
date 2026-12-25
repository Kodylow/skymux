//! The two ways SkyMux carries traffic, behind one set of questions the apps ask.

use crate::direct::{DirectAccelerator, DirectCounters};
use crate::probe::run_ab_probe_with_policy_and_deadline;
use crate::probe::{compare_with_direct, ProbeError};
use serde::Serialize;
use skymux_core::{AbProbeRun, CarrierPool, DeviceEvent, DiagnosticBundle, PoolMetrics};
use skymux_net::EgressPolicy;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

/// Where the local proxies listen.
#[derive(Debug, Clone)]
pub struct Proxies {
    pub socks: SocketAddr,
    pub http: SocketAddr,
    /// The edge proxy, which only relays offer.
    pub accel: Option<SocketAddr>,
}

#[derive(Clone)]
pub enum Mode {
    /// Through a relay, over a pool of connections that stay open.
    Relay(Arc<CarrierPool>),
    /// Straight to each site, with no relay.
    Direct(Arc<DirectAccelerator>),
}

impl From<Arc<CarrierPool>> for Mode {
    fn from(pool: Arc<CarrierPool>) -> Self {
        Self::Relay(pool)
    }
}

impl From<Arc<DirectAccelerator>> for Mode {
    fn from(accel: Arc<DirectAccelerator>) -> Self {
        Self::Direct(accel)
    }
}

/// What every app reads. The fields are the same in both modes; Direct Mode
/// counts as one healthy connection and adds [`DirectCounters`].
#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub mode: &'static str,
    #[serde(flatten)]
    pub metrics: PoolMetrics,
    #[serde(flatten)]
    pub direct: Option<DirectCounters>,
}

/// The problem report. Holds no addresses of sites or relays.
#[derive(Debug, Clone, Serialize)]
pub struct Diagnostics {
    pub mode: &'static str,
    #[serde(flatten)]
    pub bundle: DiagnosticBundle,
    pub direct: Option<DirectCounters>,
}

impl Mode {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Relay(_) => "relay",
            Self::Direct(_) => "direct",
        }
    }

    pub async fn status(&self) -> Status {
        let (metrics, direct) = match self {
            Self::Relay(pool) => (pool.metrics().await, None),
            Self::Direct(accel) => (accel.metrics(), Some(accel.counters())),
        };
        Status {
            mode: self.name(),
            metrics,
            direct,
        }
    }

    pub async fn diagnostics(&self) -> Diagnostics {
        let (bundle, direct) = match self {
            Self::Relay(pool) => (pool.diagnostic_bundle().await, None),
            Self::Direct(accel) => (accel.diagnostic_bundle(), Some(accel.counters())),
        };
        Diagnostics {
            mode: self.name(),
            bundle,
            direct,
        }
    }

    /// Load `url` straight from the network and through `proxies`, turn by turn.
    pub(crate) async fn speed_test(
        &self,
        proxies: &Proxies,
        url: &str,
        rounds: usize,
        policy: &EgressPolicy,
        deadline: Instant,
    ) -> Result<AbProbeRun, ProbeError> {
        let socks = proxies.socks.to_string();
        let accel = proxies.accel.map(|a| a.to_string());
        let accel = accel.as_deref();
        match self {
            Self::Relay(pool) => {
                run_ab_probe_with_policy_and_deadline(
                    pool, &socks, accel, url, rounds, policy, deadline,
                )
                .await
            }
            Self::Direct(_) => {
                compare_with_direct(&socks, accel, url, rounds, policy, deadline).await
            }
        }
    }

    pub async fn device_event(&self, event: DeviceEvent) {
        // Waking or losing the network invalidates nothing that Direct Mode remembers.
        if let Self::Relay(pool) = self {
            pool.handle_device_event(event).await;
        }
    }
}
