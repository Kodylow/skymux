//! The two ways SkyMux carries traffic, behind one set of questions the apps ask.

use crate::auth::ProxyAuth;
use crate::direct::{DirectAccelerator, DirectCounters};
use crate::probe::runners::run_ab_probe_with_policy_deadline_and_auth;
use crate::probe::{compare_with_direct, ProbeError};
use serde::Serialize;
use skymux_core::{AbProbeRun, CarrierPool, DeviceEvent, DiagnosticBundle, PoolMetrics};
use skymux_net::EgressPolicy;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Instant;

/// Where the local proxies listen, and the login they ask for.
#[derive(Debug, Clone)]
pub struct Proxies {
    pub socks: SocketAddr,
    pub http: SocketAddr,
    /// The edge proxy, which only relays offer.
    pub accel: Option<SocketAddr>,
    pub(crate) auth: Option<Arc<ProxyAuth>>,
}

impl Proxies {
    pub(crate) fn ips(&self) -> Vec<IpAddr> {
        [Some(self.socks), Some(self.http), self.accel]
            .into_iter()
            .flatten()
            .map(|a| a.ip())
            .collect()
    }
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

/// What every app and the dashboard read. The fields are the same in both modes; Direct Mode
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
        let (accel, auth) = (accel.as_deref(), proxies.auth.as_deref());
        match self {
            Self::Relay(pool) => {
                run_ab_probe_with_policy_deadline_and_auth(
                    pool, &socks, accel, url, rounds, policy, deadline, auth,
                )
                .await
            }
            Self::Direct(_) => {
                compare_with_direct(&socks, accel, url, rounds, policy, deadline, auth).await
            }
        }
    }

    pub async fn device_event(&self, event: DeviceEvent) {
        match self {
            Self::Relay(pool) => pool.handle_device_event(event).await,
            // Waking or losing the network invalidates nothing that Direct Mode remembers.
            Self::Direct(accel) if event == DeviceEvent::NetworkChanged => accel.network_changed(),
            Self::Direct(_) => {}
        }
    }
}
