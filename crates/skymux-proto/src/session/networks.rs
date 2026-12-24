//! Which of the device's networks a piece should take, when it uses two at once.
//!
//! A slow network can hold up a fast one, because the bytes of a stream are used in order. So a
//! piece takes a network only if it arrives sooner that way than by waiting for the other one.
//! Estimates are sometimes wrong. That is why a network with nothing new to send also
//! sends what is still on its way over the other one and may arrive later. Together this makes two
//! networks about as fast as the better one alone, or faster.
//!
//! The extra network may cost money. It carries large transfers only while the main network has as
//! much as it can take. In turn it sends again what the main network is slow with, but only for
//! pages and for transfers that need both.

use std::time::Duration;

use tokio::time::Instant;

use super::lanes::Lanes;
use super::lanes::{Lane, Sent};
use super::link::{Link, MIN_PIECE};
use crate::frame::Network;

/// How much sooner something has to arrive to be worth paying for.
const WORTH_PAYING: Duration = Duration::from_millis(15);
/// How much sooner a second copy has to arrive to be worth sending.
const WORTH_REPEATING: Duration = Duration::from_millis(30);
/// A large transfer that used the extra network this recently needs more than the main one carries.
const NEEDS_BOTH: Duration = Duration::from_secs(1);

pub(super) struct NetworkState {
    pub(super) link: Link,
    /// Pieces of padding to send while no stream is open.
    pub(super) padding: usize,
    /// How often such padding may still be sent.
    pub(super) probes: usize,
    /// When it last carried a part of a large transfer.
    pub(super) large_at: Option<Instant>,
    /// Counted bytes that arrived over it and that the other end was not told about yet.
    pub(super) unreported: usize,
    /// When to report them, and the waiting carrier that does. Each report takes another carrier
    /// and says everything again, so a lost packet delays only one of them.
    pub(super) report_at: Option<Instant>,
    pub(super) reporter: Option<u32>,
}

pub(super) struct Networks([NetworkState; 2]);

impl Networks {
    pub(super) fn new(now: Instant) -> Self {
        Self([(); 2].map(|()| NetworkState {
            link: Link::new(now),
            padding: 0,
            probes: 0,
            large_at: None,
            unreported: 0,
            report_at: None,
            reporter: None,
        }))
    }

    pub(super) fn get(&self, network: Network) -> &NetworkState {
        &self.0[network as usize]
    }

    pub(super) fn get_mut(&mut self, network: Network) -> &mut NetworkState {
        &mut self.0[network as usize]
    }
}

pub(super) fn other(network: Network) -> Network {
    match network {
        Network::Main => Network::Extra,
        Network::Extra => Network::Main,
    }
}

/// Where the next piece of a stream should go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Choice {
    /// Here, and it is what is needed first.
    First,
    /// Here, though it takes longer than on the other network, so something that is needed late.
    Last,
    /// It arrives sooner if it waits for the other network.
    Leave,
    /// The same, and a carrier there can take it now.
    LeaveNow,
}

/// Both networks as they are at one moment, seen from a carrier of one of them.
pub(super) struct View<'a> {
    pub(super) networks: &'a Networks,
    pub(super) lanes: &'a Lanes,
    pub(super) here: Network,
    pub(super) now: Instant,
}

impl View<'_> {
    fn there(&self) -> Network {
        other(self.here)
    }

    fn lanes_of(&self, network: Network) -> impl Iterator<Item = &Lane> {
        self.lanes.iter().filter(move |l| l.network == network)
    }

    /// Whether a network has carriers that work.
    fn is_usable(&self, network: Network) -> bool {
        self.lanes_of(network).any(|l| !l.is_late(self.now))
    }

    /// How long until `waiting` bytes would have arrived over a network, behind what it carries.
    fn arrival(&self, network: Network, waiting: usize) -> Duration {
        let link = &self.networks.get(network).link;
        let (rtt, speed) = (link.min_rtt(), link.speed());
        let time = |bytes: usize| Duration::from_secs_f64(bytes as f64 / speed);
        // What fits on the link moves along by itself.
        let queued = time(self.lanes.occupied(network, link, self.now)).saturating_sub(rtt);
        // Lost packets and pauses take time too. They are why weak Wi-Fi is slow, however close.
        let (sum, n) = self
            .lanes_of(network)
            .filter_map(Lane::usual_rtt)
            .fold((Duration::ZERO, 0), |(sum, n), rtt| (sum + rtt, n + 1));
        let usual = (sum / n.max(1)).saturating_sub(rtt / 2);
        usual.max(rtt / 2 + queued) + time(waiting)
    }

    fn delay(&self, network: Network) -> Duration {
        self.networks.get(network).link.min_rtt() / 2
    }

    /// Whether a carrier of the network could send a piece at once.
    fn has_room(&self, network: Network, large: bool) -> bool {
        let link = &self.networks.get(network).link;
        let limit = if large {
            link.bulk_limit()
        } else {
            link.page_limit()
        };
        self.lanes.occupied(network, link, self.now) < limit
            && !link.holds_back(self.now)
            && self
                .lanes_of(network)
                .any(|l| !l.writing && !l.is_late(self.now))
    }

    /// Whether to send the next piece here. `waiting` counts the bytes that go out before the last
    /// of its kind, and `large` says that it is part of a large transfer.
    pub(super) fn choose(&self, large: bool, waiting: impl FnOnce() -> usize) -> Choice {
        let there = self.there();
        if !self.is_usable(there) || large && self.here == Network::Main {
            return Choice::First;
        }
        let there_now = self.has_room(there, large);
        if large && there_now {
            return Choice::LeaveNow;
        }
        let mine = self.arrival(self.here, MIN_PIECE);
        let sooner = |theirs: Duration| match self.here {
            Network::Main => mine <= theirs + WORTH_PAYING,
            Network::Extra => mine + WORTH_PAYING < theirs,
        };
        if sooner(self.arrival(there, MIN_PIECE)) {
            Choice::First
        } else if there_now {
            Choice::LeaveNow
        } else if sooner(self.arrival(there, waiting().max(MIN_PIECE))) {
            Choice::Last
        } else {
            Choice::Leave
        }
    }

    /// Whether something small and urgent should leave this network to the other one, which has a
    /// carrier ready for it.
    pub(super) fn is_faster_elsewhere(&self) -> bool {
        let there = self.there();
        self.has_room(there, false) && self.arrival(there, 0) < self.arrival(self.here, 0)
    }

    /// Whether the second copy of a stream's first bytes should take the other network, where
    /// other packets get lost and other queues are full.
    pub(super) fn copy_elsewhere(&self) -> bool {
        let there = self.there();
        self.is_usable(there) && self.delay(there) < self.delay(self.here) * 2 + WORTH_REPEATING
    }

    /// Whether the extra network carried parts of a large transfer lately.
    pub(super) fn needs_both(&self) -> bool {
        let at = self.networks.get(Network::Extra).large_at;
        at.is_some_and(|at| self.now - at < NEEDS_BOTH)
    }

    /// No carrier of this network that something is on has answered in time, and there is another
    /// network to use.
    pub(super) fn has_gone_quiet(&self) -> bool {
        let mut busy = self.lanes_of(self.here).filter(|l| !l.sent.is_empty());
        self.is_usable(self.there()) && busy.all(|l| l.is_late(self.now))
    }

    /// What is on its way over the other network, unless it surely arrives sooner than if it were
    /// sent again here.
    pub(super) fn overtakes(&self) -> impl Iterator<Item = &Sent> {
        let there = self.there();
        let mine = self.now + self.arrival(self.here, MIN_PIECE) + WORTH_REPEATING;
        let back = self.delay(there);
        self.lanes_of(there).flat_map(move |l| {
            let takes = l.patience().saturating_sub(back);
            let late = l.is_late(self.now);
            let later = move |sent: &&Sent| late || sent.at + takes > mine;
            l.sent.iter().filter(later)
        })
    }
}
