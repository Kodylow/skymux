//! How much people without a pass or a device may read. A limit per address alone would stop a whole
//! plane, whose passengers share one, so there are several.

use skymux_net::rate_limit_key;
use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

/// Random, and says nothing about the person.
pub(super) type VisitorId = [u8; 16];
/// Stands for one visitor and one address, and tells neither without the relay's secret.
pub(super) type Visit = [u8; 16];

const WINDOW: u64 = 10 * 60;
const DAY: u64 = 24 * 60 * 60;
/// Pages in ten minutes. A browser can throw its id away, so this only shares out what an address
/// may have.
const PER_VISITOR: u32 = 40;
/// The same for one address, which may be a plane full of people.
const PER_ADDRESS: u32 = 150;
/// The same for one website, so that visitors can't flood it from here.
const PER_SITE: u32 = 150;
/// How much of a day's pages one address may have: a quarter.
const SHARE: u32 = 4;
/// Pages on their way at once.
const OPEN_PER_VISITOR: u32 = 3;
const OPEN_PER_ADDRESS: u32 = 6;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(super) enum TooMany {
    /// This person, or people at their address, have to wait a few minutes.
    ForNow,
    /// Everyone has to wait until tomorrow.
    Today,
}

/// Counts of the current day and ten minutes. Something is noted only for a page that may open, so
/// the limit for a day also bounds the memory.
#[derive(Default)]
struct Counts {
    day: u64,
    today: u32,
    addresses_today: HashMap<IpAddr, u32>,
    window: u64,
    visitors: HashMap<VisitorId, u32>,
    addresses: HashMap<IpAddr, u32>,
    sites: HashMap<String, u32>,
    visits: HashSet<Visit>,
    earlier_visits: HashSet<Visit>,
    open_visitors: HashMap<VisitorId, u32>,
    open_addresses: HashMap<IpAddr, u32>,
}

pub(super) struct Limits {
    per_day: u32,
    counts: Arc<Mutex<Counts>>,
}

/// A page on its way. Dropping it makes room for the visitor's next one.
pub(super) struct OpenPage {
    counts: Arc<Mutex<Counts>>,
    visitor: VisitorId,
    address: IpAddr,
}

fn lock(counts: &Mutex<Counts>) -> MutexGuard<'_, Counts> {
    counts.lock().unwrap_or_else(PoisonError::into_inner)
}

fn of<K: Eq + Hash>(counts: &HashMap<K, u32>, key: &K) -> u32 {
    counts.get(key).copied().unwrap_or(0)
}

fn leave<K: Eq + Hash>(open: &mut HashMap<K, u32>, key: &K) {
    if let Some(count) = open.get_mut(key) {
        *count -= 1;
        if *count == 0 {
            open.remove(key);
        }
    }
}

pub(super) fn now() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.unwrap_or_default().as_secs()
}

impl Limits {
    pub(super) fn new(per_day: u32) -> Self {
        Self {
            per_day,
            counts: Arc::default(),
        }
    }

    /// Whether this visitor opened this address in the last ten to twenty minutes.
    pub(super) fn has_opened(&self, now: u64, visit: &Visit) -> bool {
        let counts = lock(&self.counts);
        let age = (now / WINDOW).saturating_sub(counts.window);
        (age <= 1 && counts.visits.contains(visit))
            || (age == 0 && counts.earlier_visits.contains(visit))
    }

    /// Count one more page of `site`, or say why it is one too many.
    pub(super) fn open(
        &self,
        now: u64,
        address: IpAddr,
        visitor: VisitorId,
        site: &str,
        visit: Visit,
    ) -> Result<OpenPage, TooMany> {
        let address = rate_limit_key(address);
        let site = site.strip_prefix("www.").unwrap_or(site);
        let mut guard = lock(&self.counts);
        let counts = &mut *guard;
        if counts.day != now / DAY {
            counts.day = now / DAY;
            counts.today = 0;
            counts.addresses_today.clear();
        }
        if counts.window != now / WINDOW {
            let last = std::mem::take(&mut counts.visits);
            let is_next = counts.window + 1 == now / WINDOW;
            counts.earlier_visits = if is_next { last } else { HashSet::new() };
            counts.window = now / WINDOW;
            counts.visitors.clear();
            counts.addresses.clear();
            counts.sites.clear();
        }
        let share = self.per_day.div_ceil(SHARE);
        if counts.today >= self.per_day || of(&counts.addresses_today, &address) >= share {
            return Err(TooMany::Today);
        }
        if of(&counts.visitors, &visitor) >= PER_VISITOR
            || of(&counts.addresses, &address) >= PER_ADDRESS
            || counts.sites.get(site).copied().unwrap_or(0) >= PER_SITE
            || of(&counts.open_visitors, &visitor) >= OPEN_PER_VISITOR
            || of(&counts.open_addresses, &address) >= OPEN_PER_ADDRESS
        {
            return Err(TooMany::ForNow);
        }
        counts.today += 1;
        counts.visits.insert(visit);
        *counts.addresses_today.entry(address).or_default() += 1;
        *counts.visitors.entry(visitor).or_default() += 1;
        *counts.addresses.entry(address).or_default() += 1;
        *counts.sites.entry(site.to_string()).or_default() += 1;
        *counts.open_visitors.entry(visitor).or_default() += 1;
        *counts.open_addresses.entry(address).or_default() += 1;
        Ok(OpenPage {
            counts: self.counts.clone(),
            visitor,
            address,
        })
    }
}

impl Drop for OpenPage {
    fn drop(&mut self) {
        let mut counts = lock(&self.counts);
        leave(&mut counts.open_visitors, &self.visitor);
        leave(&mut counts.open_addresses, &self.address);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1));
    const PLANE: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 2));

    /// How many pages open before the first refusal, and that refusal.
    fn opened(
        limits: &Limits,
        now: u64,
        page: impl Fn(u32) -> (IpAddr, VisitorId, String),
    ) -> (u32, TooMany) {
        for n in 0.. {
            let (address, visitor, site) = page(n);
            if let Err(why) = limits.open(now, address, visitor, &site, id(n)) {
                return (n, why);
            }
        }
        unreachable!("there is no limit")
    }

    fn id(n: u32) -> VisitorId {
        u128::from(n).to_le_bytes()
    }

    #[test]
    fn a_visitor_an_address_and_a_site_each_have_a_limit() {
        let limits = Limits::new(100_000);
        let one = opened(&limits, 0, |n| (HOME, id(0), n.to_string()));
        assert_eq!(one, (PER_VISITOR, TooMany::ForNow));
        // The rest of the address's share is there for others, and for no more than that.
        let rest = opened(&limits, 0, |n| (HOME, id(n + 1), n.to_string()));
        assert_eq!(rest, (PER_ADDRESS - PER_VISITOR, TooMany::ForNow));
        let planes = |n: u32| IpAddr::V4((0x0100_0000 + n).into());
        let site = opened(&limits, 0, |n| {
            (
                planes(n),
                id(n + 1000),
                format!("{}a.example", ["", "www."][n as usize % 2]),
            )
        });
        assert_eq!(site, (PER_SITE, TooMany::ForNow));
        assert!(limits.open(WINDOW, HOME, id(0), "a.example", id(0)).is_ok());
    }

    #[test]
    fn one_address_cannot_use_up_the_day() {
        let limits = Limits::new(20);
        let mine = opened(&limits, 0, |n| (HOME, id(n), n.to_string()));
        assert_eq!(mine, (5, TooMany::Today));
        let others = |n: u32| (IpAddr::V4((0x0100_0000 + n).into()), id(n), n.to_string());
        assert_eq!(opened(&limits, WINDOW, others), (15, TooMany::Today));
        assert!(limits.open(DAY, HOME, id(0), "a.example", id(0)).is_ok());
    }

    #[test]
    fn pages_on_their_way_take_places_until_they_end() {
        let limits = Limits::new(1000);
        let open = |visitor| limits.open(0, PLANE, id(visitor), "a.example", id(0));
        let mut mine: Vec<_> = (0..OPEN_PER_VISITOR).map(|_| open(0).unwrap()).collect();
        assert!(open(0).is_err());
        let _others: Vec<_> = (OPEN_PER_VISITOR..OPEN_PER_ADDRESS)
            .map(|n| open(n).unwrap())
            .collect();
        assert!(open(99).is_err());
        mine.pop();
        assert!(open(0).is_ok());
    }

    #[test]
    fn a_visit_is_known_for_ten_to_twenty_minutes() {
        let limits = Limits::new(1000);
        let open = |now, visit| drop(limits.open(now, HOME, id(0), "a.example", id(visit)));
        assert!(!limits.has_opened(0, &id(1)));
        open(WINDOW - 1, 1);
        for now in [WINDOW - 1, WINDOW] {
            assert!(limits.has_opened(now, &id(1)) && !limits.has_opened(now, &id(2)));
        }
        assert!(!limits.has_opened(2 * WINDOW, &id(1)));
        open(WINDOW, 2);
        assert!(limits.has_opened(2 * WINDOW - 1, &id(1)));
        open(2 * WINDOW, 3);
        assert!(!limits.has_opened(2 * WINDOW, &id(1)) && limits.has_opened(2 * WINDOW, &id(2)));
        open(4 * WINDOW, 4);
        assert!(!limits.has_opened(4 * WINDOW, &id(3)));
    }
}
