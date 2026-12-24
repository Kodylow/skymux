//! Which of the relay's ports to use on this network.
//!
//! Some networks let only port 443 out. Others pass port 443 through a proxy that breaks
//! connections when it is busy, and leave the rest alone. Nobody can tell from outside, so one slot
//! tries another port than the rest. Streams are shared over all carriers and survive a lost one,
//! so finding out costs nobody a page.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::time::Instant;
use tokio_tungstenite::tungstenite::http::Uri;

use crate::config::{is_plaintext_ws_url, is_ws_url};

/// The slot that tries another port. It is one of those that dial first, so a network that blocks
/// the usual port costs no wait either.
pub(super) const SCOUT: usize = 2;
/// How long the scout stays away from a port that failed. It doubles with every failure in a row.
const RETRY: Duration = Duration::from_secs(30);
const RETRY_CAP: Duration = Duration::from_secs(600);
/// No dial takes this long.
const DIALED: Duration = Duration::from_secs(40);
/// A port gets this much time without trouble for free, so that one bad second says little.
const BENEFIT: Duration = Duration::from_secs(120);
/// A connection that lasted this long was no failure.
const LASTED: Duration = Duration::from_secs(120);
/// Ports a relay may name.
const MAX_PORTS: usize = 4;
/// How many times less trouble another port must have to replace the usual one.
const CLEARLY: f64 = 3.0;
/// How often each slot must have had trouble with the usual port before that. One outage breaks
/// every connection, and not all at the same moment.
const ENOUGH: f64 = 2.0;
/// Trouble counts half after this long. Networks change, and a proxy is busy only at times.
const FADES: Duration = Duration::from_secs(1200);

/// How one port did on this network, counted for one slot, because more slots see more trouble.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Record {
    opened: u32,
    /// Dials that failed and carriers that broke soon, since the last one that lasted.
    bad_in_a_row: u32,
    /// Failed dials and broken carriers.
    trouble: f64,
    served: Duration,
    /// When it was last dialed, unless nothing came of that.
    tried_at: Option<Instant>,
}

impl Record {
    /// Trouble in a minute.
    fn rate(&self) -> f64 {
        (self.trouble + 0.5) / ((self.served + BENEFIT).as_secs_f64() / 60.0)
    }

    fn may_be_tried(&self, now: Instant) -> bool {
        let (Some(at), 1..) = (self.tried_at, self.bad_in_a_row) else {
            return true;
        };
        let wait = RETRY * 2u32.pow((self.bad_in_a_row - 1).min(8));
        now >= at + wait.min(RETRY_CAP)
    }
}

struct Port {
    number: u16,
    record: Record,
}

struct State {
    /// Every port of the relay, the one in its address first.
    known: Vec<Port>,
    /// The port that most slots use.
    usual: u16,
    /// The port each slot dialed last.
    slots: HashMap<usize, u16>,
    faded_at: Instant,
}

/// The ports of one relay.
pub(super) struct Ports(Mutex<State>);

impl Ports {
    /// `own` is the port in the relay's address.
    pub(super) fn new(own: u16) -> Self {
        Self(Mutex::new(State {
            known: vec![Port {
                number: own,
                record: Record::default(),
            }],
            usual: own,
            slots: HashMap::new(),
            faded_at: Instant::now(),
        }))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The relay can be reached on these ports too. Returns whether that is news.
    pub(super) fn learn(&self, ports: impl IntoIterator<Item = u16>) -> bool {
        let mut st = self.lock();
        let before = st.known.len();
        for number in ports {
            if number != 0 && st.known.len() < MAX_PORTS && st.record(number).is_none() {
                st.known.push(Port {
                    number,
                    record: Record::default(),
                });
            }
        }
        st.known.len() > before
    }

    /// Forgets how the ports did, because the device is on another network.
    pub(super) fn forget_records(&self) {
        let mut st = self.lock();
        for port in &mut st.known {
            port.record = Record::default();
        }
        st.slots.clear();
        st.usual = st.known[0].number;
    }

    /// Every port of the relay, the one in its address first.
    pub(super) fn all(&self) -> Vec<u16> {
        self.lock().known.iter().map(|p| p.number).collect()
    }

    /// The port in the relay's address.
    pub(super) fn own(&self) -> u16 {
        self.lock().known[0].number
    }

    /// The port that most slots use.
    pub(super) fn usual(&self) -> u16 {
        self.lock().usual
    }

    /// The port that carrier slot `idx` should dial now.
    pub(super) fn pick(&self, idx: usize) -> u16 {
        let now = Instant::now();
        let mut st = self.lock();
        let usual = st.usual;
        let has_opened = |number| st.record(number).is_some_and(|r| r.opened > 0);
        let number = if idx == SCOUT {
            let others = st.known.iter().filter(|p| p.number != usual);
            others
                .filter(|p| p.record.may_be_tried(now))
                .min_by(|a, b| a.record.rate().total_cmp(&b.record.rate()))
                .map_or(usual, |p| p.number)
        } else if has_opened(usual) || !st.is_being_tried(usual, now) {
            usual
        } else {
            // Go where a connection has worked, before the dial to the usual port gives up. When
            // that dial is over, the usual port gets its next chance.
            let open = st.known.iter().find(|p| has_opened(p.number));
            open.map_or(usual, |p| p.number)
        };
        st.slots.insert(idx, number);
        if let Some(record) = st.record_mut(number) {
            record.tried_at = Some(now);
        }
        number
    }

    /// The relay answered on this port.
    pub(super) fn opened(&self, number: u16) {
        if let Some(record) = self.lock().record_mut(number) {
            record.opened += 1;
        }
    }

    /// A dial failed while others worked.
    pub(super) fn failed(&self, number: u16) {
        self.lock().add(number, Duration::ZERO, true);
    }

    /// A dial ended in a way that says nothing about the port.
    pub(super) fn learned_nothing(&self, number: u16) {
        if let Some(record) = self.lock().record_mut(number) {
            record.tried_at = None;
        }
    }

    /// A carrier ended after `served`. It `broke` unless the device or this pool ended it.
    pub(super) fn ended(&self, number: u16, served: Duration, broke: bool) {
        self.lock().add(number, served, broke);
    }
}

impl State {
    fn record(&self, number: u16) -> Option<&Record> {
        let port = self.known.iter().find(|p| p.number == number)?;
        Some(&port.record)
    }

    fn record_mut(&mut self, number: u16) -> Option<&mut Record> {
        let port = self.known.iter_mut().find(|p| p.number == number)?;
        Some(&mut port.record)
    }

    /// Whether a dial to a port that has not opened yet may still be under way.
    fn is_being_tried(&self, number: u16, now: Instant) -> bool {
        let tried_at = self.record(number).and_then(|r| r.tried_at);
        tried_at.is_some_and(|at| now < at + DIALED)
    }

    fn add(&mut self, number: u16, served: Duration, broke: bool) {
        while self.faded_at.elapsed() >= FADES {
            self.faded_at += FADES;
            for port in &mut self.known {
                port.record.trouble /= 2.0;
                port.record.served /= 2;
            }
        }
        let slots = self.slots.values().filter(|p| **p == number).count().max(1);
        let Some(record) = self.record_mut(number) else {
            return;
        };
        record.served += served / slots as u32;
        if broke {
            record.trouble += 1.0 / slots as f64;
        }
        if broke && served < LASTED {
            record.bad_in_a_row += 1;
        } else {
            record.bad_in_a_row = 0;
        }
        self.settle();
    }

    /// Changes the usual port if another one is clearly better.
    fn settle(&mut self) {
        let Some(usual) = self.record(self.usual) else {
            return;
        };
        let never_opened = usual.opened == 0 && usual.bad_in_a_row > 0;
        if !never_opened && usual.trouble < ENOUGH {
            return;
        }
        let limit = usual.rate() / CLEARLY;
        let better = self.known.iter().filter(|p| {
            p.record.opened > 0
                && p.number != self.usual
                && (never_opened || p.record.rate() < limit)
        });
        let best = better.min_by(|a, b| a.record.rate().total_cmp(&b.record.rate()));
        if let Some(best) = best {
            self.usual = best.number;
        }
    }
}

/// The port in a relay's address.
pub(super) fn port_of(relay: &str) -> u16 {
    if is_ws_url(relay) {
        let own = relay.parse::<Uri>().ok().and_then(|uri| uri.port_u16());
        return own.unwrap_or(if is_plaintext_ws_url(relay) { 80 } else { 443 });
    }
    let port = relay.rsplit_once(':').and_then(|(_, p)| p.parse().ok());
    port.unwrap_or(443)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    /// Eight slots, seven of them on port 443 and the scout on 8444, all connected.
    fn connected() -> Ports {
        let ports = Ports::new(443);
        ports.learn([443, 8444]);
        for idx in 1..=8 {
            ports.opened(ports.pick(idx));
        }
        ports
    }

    #[tokio::test(start_paused = true)]
    async fn one_slot_tries_the_other_port() {
        let ports = connected();
        assert_eq!([1, 2, 3].map(|idx| ports.pick(idx)), [443, 8444, 443]);
        assert_eq!(Ports::new(443).pick(SCOUT), 443);
    }

    #[tokio::test(start_paused = true)]
    async fn everyone_goes_elsewhere_when_the_usual_port_is_blocked() {
        let ports = Ports::new(443);
        ports.learn([8444]);
        assert_eq!([1, 2].map(|idx| ports.pick(idx)), [443, 8444]);
        ports.opened(8444);
        // The dial to 443 is still waiting for an answer that never comes.
        assert_eq!(ports.pick(3), 8444);
        ports.failed(443);
        assert_eq!(ports.usual(), 8444);
        assert_eq!(ports.pick(1), 8444);
    }

    #[tokio::test(start_paused = true)]
    async fn the_usual_port_gets_another_chance_after_a_dial_without_an_answer() {
        let ports = Ports::new(443);
        ports.learn([8444]);
        assert_eq!([1, 2].map(|idx| ports.pick(idx)), [443, 8444]);
        ports.opened(8444);
        assert_eq!(ports.pick(3), 8444);
        ports.learned_nothing(443);
        assert_eq!(ports.pick(3), 443);
        // Someone may have given up on that dial without saying so.
        assert_eq!(ports.pick(4), 8444);
        tokio::time::advance(DIALED).await;
        assert_eq!(ports.pick(4), 443);
    }

    #[tokio::test(start_paused = true)]
    async fn a_blocked_port_is_left_alone_for_longer_each_time() {
        let ports = Ports::new(443);
        ports.learn([8444]);
        ports.opened(ports.pick(1));
        for wait in [RETRY, 2 * RETRY, 4 * RETRY] {
            assert_eq!(ports.pick(SCOUT), 8444);
            ports.failed(8444);
            tokio::time::advance(wait - SECOND).await;
            assert_eq!(ports.pick(SCOUT), 443);
            tokio::time::advance(SECOND).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_port_that_breaks_connections_loses_its_place() {
        let ports = connected();
        ports.ended(8444, 60 * SECOND, false);
        for _ in 0..15 {
            ports.ended(443, 20 * SECOND, true);
        }
        assert_eq!(ports.usual(), 8444);
    }

    #[tokio::test(start_paused = true)]
    async fn an_outage_of_everything_changes_nothing() {
        let ports = connected();
        for _ in 0..5 {
            for _ in 0..7 {
                ports.ended(443, 20 * SECOND, true);
            }
            assert_eq!(ports.usual(), 443);
            ports.ended(8444, 20 * SECOND, true);
        }
        assert_eq!(ports.usual(), 443);
    }

    #[tokio::test(start_paused = true)]
    async fn another_network_starts_from_nothing() {
        let ports = connected();
        for _ in 0..15 {
            ports.ended(443, 20 * SECOND, true);
        }
        ports.ended(8444, 60 * SECOND, false);
        assert_eq!(ports.usual(), 8444);
        ports.forget_records();
        assert_eq!([1, SCOUT].map(|idx| ports.pick(idx)), [443, 8444]);
    }
}
