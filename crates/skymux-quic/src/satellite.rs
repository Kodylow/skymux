//! Cubic for satellite links: back off when a queue is building, not for every lost packet.
//!
//! Loss-based congestion control treats a packet dropped by a noisy radio like a full queue. At
//! a 600 ms round trip and 1% loss that holds one connection near 0.5 Mbps on any link. A full
//! queue also delays packets, so loss without extra delay is ignored unless there is a lot of
//! it, which is what a link with almost no buffer looks like.

use std::any::Any;
use std::sync::Arc;
use std::time::{Duration, Instant};

use quinn::congestion::{Controller, ControllerFactory, ControllerMetrics, CubicConfig};
use quinn_proto::RttEstimator;

/// Round trips this much above the minimum mean packets are queueing.
const QUEUEING_RTT: f64 = 1.15;
/// Leave slow start before the queue overflows. Overshoot costs a round trip to repair.
const SLOW_START_EXIT_RTT: f64 = 1.25;
/// Loss above this fraction counts as congestion even without queueing delay.
const MAX_RANDOM_LOSS: f64 = 0.10;
/// Bytes to see before judging the loss rate. Two early losses are not a trend.
const MIN_LOSS_SAMPLE: u64 = 128 * 1024;

#[derive(Debug, Clone)]
pub(crate) struct SatelliteConfig {
    pub(crate) initial_window: u64,
}

impl ControllerFactory for SatelliteConfig {
    fn build(self: Arc<Self>, now: Instant, current_mtu: u16) -> Box<dyn Controller> {
        let mut cubic = CubicConfig::default();
        cubic.initial_window(self.initial_window);
        Box::new(Satellite {
            cubic: Arc::new(cubic).build(now, current_mtu),
            smoothed_rtt: Duration::ZERO,
            min_rtt: Duration::ZERO,
            slow_start: true,
            epoch_start: now,
            acked: 0,
            lost: 0,
        })
    }
}

struct Satellite {
    cubic: Box<dyn Controller>,
    smoothed_rtt: Duration,
    min_rtt: Duration,
    slow_start: bool,
    epoch_start: Instant,
    /// Bytes acknowledged and lost over the last few round trips, halved every round trip.
    acked: u64,
    lost: u64,
}

impl Satellite {
    fn rtt_above(&self, factor: f64) -> bool {
        self.smoothed_rtt > self.min_rtt.mul_f64(factor)
    }

    fn roll_epoch(&mut self, now: Instant) {
        if now.saturating_duration_since(self.epoch_start) > self.smoothed_rtt {
            self.epoch_start = now;
            self.acked /= 2;
            self.lost /= 2;
        }
    }
}

impl Controller for Satellite {
    fn on_sent(&mut self, now: Instant, bytes: u64, last_packet_number: u64) {
        self.cubic.on_sent(now, bytes, last_packet_number);
    }

    fn on_ack(
        &mut self,
        now: Instant,
        sent: Instant,
        bytes: u64,
        app_limited: bool,
        rtt: &RttEstimator,
    ) {
        self.smoothed_rtt = rtt.get();
        self.min_rtt = rtt.min();
        self.roll_epoch(now);
        self.acked += bytes;
        self.cubic.on_ack(now, sent, bytes, app_limited, rtt);
        if self.slow_start && self.rtt_above(SLOW_START_EXIT_RTT) {
            self.slow_start = false;
            self.cubic.on_congestion_event(now, sent, false, 0);
        }
    }

    fn on_end_acks(
        &mut self,
        now: Instant,
        in_flight: u64,
        app_limited: bool,
        largest_packet_num_acked: Option<u64>,
    ) {
        self.cubic
            .on_end_acks(now, in_flight, app_limited, largest_packet_num_acked);
    }

    fn on_congestion_event(
        &mut self,
        now: Instant,
        sent: Instant,
        is_persistent_congestion: bool,
        lost_bytes: u64,
    ) {
        self.roll_epoch(now);
        self.lost += lost_bytes;
        let ecn_mark = lost_bytes == 0;
        let seen = self.lost + self.acked;
        let heavy_loss =
            seen >= MIN_LOSS_SAMPLE && self.lost as f64 > MAX_RANDOM_LOSS * seen as f64;
        if is_persistent_congestion || ecn_mark || heavy_loss || self.rtt_above(QUEUEING_RTT) {
            self.slow_start = false;
            self.cubic
                .on_congestion_event(now, sent, is_persistent_congestion, lost_bytes);
        }
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.cubic.on_mtu_update(new_mtu);
    }

    fn window(&self) -> u64 {
        self.cubic.window()
    }

    fn metrics(&self) -> ControllerMetrics {
        self.cubic.metrics()
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(Self {
            cubic: self.cubic.clone_box(),
            ..*self
        })
    }

    fn initial_window(&self) -> u64 {
        self.cubic.initial_window()
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PACKET: u64 = 1_200;

    /// A sender that has had 200 packets acknowledged at the given round trip time.
    fn sender(smoothed_ms: u64) -> Satellite {
        let mut cubic = CubicConfig::default();
        cubic.initial_window(100 * PACKET);
        let now = Instant::now();
        Satellite {
            cubic: Arc::new(cubic).build(now, PACKET as u16),
            smoothed_rtt: Duration::from_millis(smoothed_ms),
            min_rtt: Duration::from_millis(600),
            slow_start: true,
            epoch_start: now,
            acked: 200 * PACKET,
            lost: 0,
        }
    }

    fn lose(sender: &mut Satellite, packets: u64, persistent: bool) -> bool {
        let before = sender.window();
        let now = Instant::now();
        sender.on_congestion_event(now, now, persistent, packets * PACKET);
        sender.window() < before
    }

    #[test]
    fn only_loss_that_looks_like_congestion_shrinks_the_window() {
        assert!(!lose(&mut sender(620), 4, false), "random loss, no queue");
        assert!(lose(&mut sender(900), 4, false), "loss with a queue");
        assert!(lose(&mut sender(620), 40, false), "heavy loss, no queue");
        assert!(lose(&mut sender(620), 0, false), "ECN mark");
        assert!(lose(&mut sender(620), 4, true), "persistent congestion");
    }

    #[test]
    fn early_losses_are_not_judged_heavy() {
        let mut fresh = sender(620);
        fresh.acked = 10 * PACKET;
        assert!(!lose(&mut fresh, 3, false));
    }
}
