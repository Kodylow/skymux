//! The two ways SkyMux carries traffic, behind one set of questions the apps ask.

use crate::direct::{DirectAccelerator, DirectCounters};
use serde::Serialize;
use skymux_core::{CarrierPool, DeviceEvent, DiagnosticBundle, PoolMetrics};
use std::net::SocketAddr;
use std::sync::Arc;

/// Where the local proxies listen.
#[derive(Debug, Clone)]
pub struct Proxies {
    pub socks: SocketAddr,
    pub http: SocketAddr,
    /// The HTTP proxy in the automatic setup file, for programs that can do without it. In Direct
    /// Mode it closes where they are better off that way.
    pub optional: SocketAddr,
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
    /// The port that the proxy file names. Normally [`Proxies::optional`].
    pub(crate) fn browsers_port(&self, proxies: &Proxies) -> u16 {
        match self {
            Self::Direct(accel) if accel.has_lost_port() => proxies.http.port(),
            _ => proxies.optional.port(),
        }
    }

    /// The SkyMux extension runs in a browser on this device.
    pub(crate) fn extension_is_there(&self) {
        if let Self::Direct(accel) = self {
            accel.extension_is_there();
        }
    }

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

    pub async fn device_event(&self, event: DeviceEvent) {
        // Waking or losing the network invalidates nothing that Direct Mode remembers.
        if let Self::Relay(pool) = self {
            pool.handle_device_event(event).await;
        }
    }
}
