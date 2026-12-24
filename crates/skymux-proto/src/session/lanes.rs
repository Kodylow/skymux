//! The open carriers of a session.

use tokio::time::Instant;

use super::lane::Lane;
use super::link::Link;
use crate::frame::Network;

/// In one block of memory, by id. There are few, and whatever goes out looks at all of them.
#[derive(Default)]
pub(super) struct Lanes(Vec<Lane>);

impl Lanes {
    fn position(&self, id: u32) -> Result<usize, usize> {
        self.0.binary_search_by_key(&id, |l| l.id)
    }

    /// Adds a carrier, in place of one with the same id.
    pub(super) fn insert(&mut self, lane: Lane) {
        match self.position(lane.id) {
            Ok(at) => self.0[at] = lane,
            Err(at) => self.0.insert(at, lane),
        }
    }

    pub(super) fn get(&self, id: u32) -> Option<&Lane> {
        self.position(id).ok().map(|at| &self.0[at])
    }

    pub(super) fn get_mut(&mut self, id: u32) -> Option<&mut Lane> {
        self.position(id).ok().map(|at| &mut self.0[at])
    }

    pub(super) fn remove(&mut self, id: u32) -> Option<Lane> {
        self.position(id).ok().map(|at| self.0.remove(at))
    }

    /// How many run over a network.
    pub(super) fn count(&self, network: Network) -> usize {
        self.iter().filter(|l| l.network == network).count()
    }

    /// Bytes on the way over a network, except where they no longer occupy its `link`: on stuck
    /// carriers, and behind a lost packet.
    pub(super) fn occupied(&self, network: Network, link: &Link, now: Instant) -> usize {
        let lanes = self.iter().filter(|l| l.network == network && !l.stalled);
        let (on_way, held_up) = lanes.fold((0, 0), |(on_way, held_up), l| {
            let stuck = link.is_stuck(l, now);
            let held = if stuck { l.in_flight } else { link.held_up(l) };
            (on_way + l.in_flight, held_up + held)
        });
        // Some of it may be on the link after all. Without this bound, a long queue makes room for
        // more, which makes it longer still.
        on_way - held_up.min(link.bulk_limit())
    }

    pub(super) fn iter(&self) -> std::slice::Iter<'_, Lane> {
        self.0.iter()
    }

    pub(super) fn iter_mut(&mut self) -> std::slice::IterMut<'_, Lane> {
        self.0.iter_mut()
    }
}
