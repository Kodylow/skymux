//! Whether a tunnel's first bytes may travel in the request that opens it.
//!
//! Something in front of the relay may not like the longer request, and can say so in any way: a
//! refusal, silence or hanging up. So unless the relay has confirmed such bytes on this network, one
//! try that leads nowhere is enough to stop sending them.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

#[derive(Default)]
pub(super) struct EarlyBytes(Mutex<Known>);

#[derive(Default)]
struct Known {
    outcome: Option<Outcome>,
    /// Goes up with every new start, because a try can outlast the one it belongs to.
    round: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Arrived,
    Lost,
}

impl EarlyBytes {
    fn lock(&self) -> MutexGuard<'_, Known> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn are_welcome(&self) -> bool {
        self.lock().outcome != Some(Outcome::Lost)
    }

    /// The device is on another network or uses another relay.
    pub(super) fn start_over(&self) {
        let mut known = self.lock();
        known.outcome = None;
        known.round += 1;
    }

    /// Call this before the request leaves.
    pub(super) fn try_out(self: &Arc<Self>) -> EarlyTry {
        EarlyTry {
            round: self.lock().round,
            bytes: self.clone(),
            arrived: false,
        }
    }
}

/// A request with first bytes on its way. They count as lost if this is dropped before `arrived` is
/// set, because a try can also end by being given up on.
pub(super) struct EarlyTry {
    bytes: Arc<EarlyBytes>,
    round: u64,
    pub(super) arrived: bool,
}

impl Drop for EarlyTry {
    fn drop(&mut self) {
        let mut known = self.bytes.lock();
        if known.round != self.round {
            return;
        }
        if self.arrived {
            known.outcome = Some(Outcome::Arrived);
        } else {
            known.outcome.get_or_insert(Outcome::Lost);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_lost_try_is_enough_unless_the_relay_has_confirmed_another() {
        let early = Arc::<EarlyBytes>::default();
        let (mut arrives, slow) = (early.try_out(), early.try_out());
        drop(early.try_out());
        assert!(!early.are_welcome());

        arrives.arrived = true;
        drop(arrives);
        drop(early.try_out());
        assert!(early.are_welcome());

        early.start_over();
        drop(slow);
        assert!(early.are_welcome(), "that try was on the old network");
        drop(early.try_out());
        assert!(!early.are_welcome());
    }
}
