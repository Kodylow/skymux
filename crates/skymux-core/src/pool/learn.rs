//! What a pool offers to whoever tries settings on it.

use std::time::{Duration, Instant};

use bytes::Bytes;
use skymux_proto::tuning::Changes;
use skymux_proto::{Frame, FrameType};
use tokio::sync::watch;

use crate::tally::Tally;

use super::state::CarrierPool;

impl CarrierPool {
    /// What the relay has learned, as it sent it, whenever it sends something new.
    pub fn lessons(&self) -> watch::Receiver<Bytes> {
        self.lessons.subscribe()
    }

    /// Uses these settings from now on, at both ends.
    pub fn tune(&self, changes: Changes) {
        self.streams.outbox.tune(changes);
    }

    /// Tells the relay what this device found out.
    pub fn send_note(&self, note: impl Into<Bytes>) {
        self.streams
            .outbox
            .send(Frame::new(FrameType::Note, 0, note));
    }

    /// Lowest round trip to the relay on the main network, once it has been measured.
    pub fn round_trip(&self) -> Option<Duration> {
        self.streams.main_rtt()
    }

    /// Goes up when the device changes network.
    pub fn network_changes(&self) -> watch::Receiver<u64> {
        self.network_epoch.subscribe()
    }

    /// Whether a second network helps now.
    pub fn uses_extra_network(&self) -> bool {
        self.extra.borrow().is_some()
    }

    /// Counts anew what is asked for from `since` on.
    pub fn start_tally(&self, since: Instant) {
        self.streams.counter.start(since);
    }

    pub fn stop_tally(&self) {
        self.streams.counter.stop();
    }

    /// The count so far, or `None` if there is none.
    pub fn tally(&self) -> Option<Tally> {
        self.streams.tally()
    }

    /// Waits for the next answer while counting. Cancel safe.
    pub async fn next_answer(&self) {
        self.streams.counter.answered.notified().await;
    }
}
