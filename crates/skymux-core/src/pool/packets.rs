//! Finds out whether the network loses large packets.
//!
//! Some networks drop packets above a size without saying so. A connection then opens, because its
//! first packets are small, but never delivers a page. So one carrier always uses small packets, and
//! when only that one works, the others follow.

use std::sync::atomic::Ordering;

use skymux_net::PacketSize;
use skymux_proto::Network;

use crate::carrier::Carrier;

use super::state::CarrierPool;

/// The slot whose packets are always small.
const SMALL_PACKET_SLOT: usize = 2;

impl CarrierPool {
    pub(super) fn packet_size(&self, idx: usize) -> PacketSize {
        let is_small = idx == SMALL_PACKET_SLOT || self.small_packets.load(Ordering::Relaxed);
        if is_small && self.network_of(idx) == Network::Main {
            PacketSize::Small
        } else {
            PacketSize::Full
        }
    }

    /// Whether `c`, which stalled, may owe that to the size of its packets.
    pub(super) async fn may_lose_large_packets(&self, c: &Carrier) -> bool {
        if self.packet_size(c.id) == PacketSize::Small || c.got_large_packet() != Some(false) {
            return false;
        }
        let small = self.carriers.read().await.get(&SMALL_PACKET_SLOT).cloned();
        let Some(small) = small else {
            return false;
        };
        let Some(asked_at) = c.load.lock().await.pending_ping_sent else {
            return false;
        };
        // Pings go out on all carriers together, so the other one has had its answer by now.
        let small = small.load.lock().await;
        let on_the_way = small.last_rx.saturating_duration_since(asked_at);
        small.rtt_sampled && 2.0 * on_the_way.as_secs_f64() * 1000.0 > small.ewma_rtt_ms
    }

    /// Switch every carrier to small packets, unless a large one has ever arrived on this network.
    pub(super) async fn use_small_packets(&self) {
        let carriers: Vec<_> = self.all_carriers().await;
        let full = || {
            let on_main = carriers.iter().filter(|c| c.network == Network::Main);
            on_main.filter(|c| c.id != SMALL_PACKET_SLOT)
        };
        if full().any(|c| c.got_large_packet() == Some(true))
            || self.small_packets.swap(true, Ordering::Relaxed)
        {
            return;
        }
        self.record_event("small_packets", None, "this network loses large packets")
            .await;
        for c in full() {
            self.retire(c).await;
        }
    }
}
