//! The path for calls that the relay offers, kept in step with the network the device is on.

use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::PoisonError;

use skymux_proto::calls::CallPath;
use skymux_proto::Network;

use super::state::CarrierPool;
use crate::calls::{CallFlow, CallLink};

impl CarrierPool {
    /// The relay offers to carry calls.
    pub(super) async fn use_call_path(&self, path: CallPath) {
        let Some(relay) = self.relay_addr().await else {
            return;
        };
        let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        // The offer may arrive on two carriers.
        if calls.known.insert(path.id) {
            let link = CallLink::open(&path, relay);
            calls.path = Some((path, link));
        }
    }

    /// The device left the network that calls took.
    pub(super) fn pause_calls(&self) {
        let calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, link)) = &calls.path {
            link.stop();
        }
        self.calls_moved.store(true, Ordering::Relaxed);
    }

    /// Forgets the path, because its relay is no longer in use.
    pub(super) fn drop_call_path(&self) {
        let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, link)) = calls.path.take() {
            link.stop();
        }
    }

    /// Offers calls the path on a new network, now that the relay has been reached from there.
    pub(super) async fn resume_calls(&self) {
        if !self.calls_moved.swap(false, Ordering::Relaxed) {
            return;
        }
        let Some(relay) = self.relay_addr().await else {
            return;
        };
        let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((path, link)) = &mut calls.path {
            link.move_to(relay, path.port);
        }
    }

    async fn relay_addr(&self) -> Option<SocketAddr> {
        let main = &self.known_addrs[Network::Main as usize];
        main.lock().await.addrs.first().copied()
    }

    /// A place for an app's UDP socket on the relay's path for calls. `None` if the relay has none
    /// or this network does not let it through.
    pub fn open_call_flow(&self) -> Option<CallFlow> {
        let calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        calls.path.as_ref()?.1.flow()
    }
}
