//! Chooses how a connection from an app leaves the device: through the relay or directly.

use crate::app_stream::AppStream;
use crate::direct::DirectAccelerator;
use crate::pac::SIGN_IN_HOSTS;
use crate::proxy::Route;
use anyhow::Result;
use skymux_core::CarrierPool;
use std::collections::HashSet;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long an app waits for the relay before its connection goes directly instead.
const RELAY_WAIT: Duration = Duration::from_secs(2);
/// The same, once a wait has been in vain, so that a dead relay delays only the first connections.
const RELAY_RETRY_WAIT: Duration = Duration::from_millis(50);
/// The only port a relay allows by default. It refuses others, and an app would see that as the
/// site being down, so they go directly.
const RELAY_PORT: u16 = 443;
const MAX_LEARNED: usize = 256;

/// Carries app connections for a VPN, where every app is affected when the relay is down.
/// A proxy can fail and leave the other apps alone, but this must fall back.
pub struct AppTraffic {
    relay: Option<Arc<CarrierPool>>,
    direct: Arc<DirectAccelerator>,
    relay_takes_any_port: bool,
    relay_down: AtomicBool,
    /// Hosts found to be on board after the relay could not reach them.
    learned: Mutex<HashSet<String>>,
}

impl AppTraffic {
    pub fn new(relay: Option<Arc<CarrierPool>>, direct: Arc<DirectAccelerator>) -> Self {
        Self {
            relay,
            direct,
            relay_takes_any_port: false,
            relay_down: AtomicBool::new(false),
            learned: Mutex::default(),
        }
    }

    /// For a relay that allows every port. Only for tests, because relays don't say what they allow.
    pub fn relay_any_port(mut self) -> Self {
        self.relay_takes_any_port = true;
        self
    }

    /// Connect an app to `host:port` and copy both ways until they finish.
    pub async fn carry<S: AppStream>(&self, app: S, host: &str, port: u16) -> Result<()> {
        let relayed = (port == RELAY_PORT || self.relay_takes_any_port) && !self.goes_direct(host);
        if let Some(pool) = self.relay.as_ref().filter(|_| relayed) {
            let wait = if self.relay_down.load(Ordering::Relaxed) {
                RELAY_RETRY_WAIT
            } else {
                RELAY_WAIT
            };
            let opened = tokio::time::timeout(wait, pool.dial(host, port)).await;
            self.relay_down
                .store(!matches!(opened, Ok(Ok(_))), Ordering::Relaxed);
            if let Ok(Ok(stream)) = opened {
                let route = pool.clone();
                return route.tunnel(app, Vec::new(), stream, host, port).await;
            }
        }
        match self.direct.dial(host, port).await {
            Ok(site) => {
                let route = self.direct.clone();
                route.tunnel(app, Vec::new(), site, host, port).await
            }
            Err(e) => {
                let (reader, writer) = app.into_halves();
                S::reset(reader, writer);
                Err(e)
            }
        }
    }

    /// Addresses for `host:port` on the current network, for traffic the relay does not carry.
    /// Names that lead to this device or an unexpected private service are refused.
    pub async fn resolve_direct(&self, host: &str, port: u16) -> Result<Vec<IpAddr>> {
        self.direct.resolve_allowed(host, port).await
    }

    pub fn uses_relay(&self) -> bool {
        self.relay.is_some()
    }

    /// Call when a connection closed before the server sent anything. If the host turns out to
    /// be on board the plane, the app's next try goes there directly.
    pub async fn check_if_on_board(&self, host: &str) {
        if !self.uses_relay() || self.goes_direct(host) || !self.direct.is_on_board(host).await {
            return;
        }
        let mut learned = self.learned.lock().unwrap_or_else(|e| e.into_inner());
        if learned.len() >= MAX_LEARNED {
            learned.clear();
        }
        learned.insert(host.to_string());
    }

    /// Forget what was learned from the previous network. Call it when the device changes network.
    pub fn network_changed(&self) {
        self.learned
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.direct.network_changed();
    }

    fn goes_direct(&self, host: &str) -> bool {
        let signs_in = SIGN_IN_HOSTS.iter().any(|known| {
            host.strip_suffix(known)
                .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
        });
        signs_in
            || self
                .learned
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(host)
    }
}
