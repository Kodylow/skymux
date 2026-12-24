//! The device's second network: when it is used, and what it has carried.

use std::sync::atomic::Ordering;

use skymux_proto::Network;

use crate::config::ExtraNetwork;
use crate::metrics::ExtraNetworkUse;

use super::state::CarrierPool;

/// Carriers on the second network. Each costs a few kilobytes to open and to keep.
pub(super) const EXTRA_CARRIERS: usize = 4;
/// What opening a carrier costs: TCP, TLS with its certificates, and the upgrade to a WebSocket.
const DIAL_BYTES: u64 = 8 * 1024;
/// Largest part of the allowance kept back for what is already on its way when it runs out.
const RESERVE: u64 = 1024 * 1024;

impl CarrierPool {
    /// Uses a second network beside the main one, or stops doing so. Whatever was on it goes out
    /// again over the main one. It connects only while the device is busy, because an open
    /// connection costs a phone battery and data.
    pub async fn set_extra_network(&self, extra: Option<ExtraNetwork>) {
        if let Some(extra) = &extra {
            let usable = extra.allowance - (extra.allowance / 10).min(RESERVE);
            let limit = self
                .extra_used
                .load(Ordering::Relaxed)
                .saturating_add(usable);
            self.extra_limit.store(limit, Ordering::Relaxed);
        }
        let state = if extra.is_some() { "on" } else { "off" };
        self.home.addrs(Network::Extra).forget();
        self.relay().addrs(Network::Extra).forget();
        self.streams.forget_rtt(Network::Extra);
        self.extra
            .send_replace(extra.filter(|extra| extra.allowance > 0));
        self.record_event("extra_network", None, state).await;
    }

    /// Counts what a carrier of `network` sent or received, and turns the extra network off once it
    /// has used its allowance.
    pub(super) fn count_use(&self, network: Network, bytes: usize) {
        self.demand.record(bytes);
        if network == Network::Main {
            return;
        }
        // TLS, packet headers and acknowledgements add about 9%, and at least one packet.
        self.add_use(bytes as u64 + bytes as u64 / 11 + 60);
    }

    pub(super) fn count_dial(&self, network: Network) {
        if network == Network::Extra {
            self.add_use(DIAL_BYTES);
        }
    }

    fn add_use(&self, bytes: u64) {
        let used = self.extra_used.fetch_add(bytes, Ordering::Relaxed) + bytes;
        if used >= self.extra_limit.load(Ordering::Relaxed) {
            self.extra.send_if_modified(|extra| extra.take().is_some());
        }
    }

    pub(super) async fn extra_use(&self) -> ExtraNetworkUse {
        let carriers = self.carriers.read().await;
        let extra = carriers
            .values()
            .filter(|c| c.network == Network::Extra && c.is_healthy());
        ExtraNetworkUse {
            on: self.extra.borrow().is_some(),
            carriers: extra.count(),
            used_bytes: self.extra_used.load(Ordering::Relaxed),
        }
    }
}
