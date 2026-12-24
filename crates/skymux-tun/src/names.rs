//! Placeholder addresses standing in for site names.

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex, MutexGuard};

/// 198.18.0.0/15 is reserved for network testing, so no real site uses it.
const FIRST: u32 = u32::from_be_bytes([198, 18, 0, 0]);
const RANGE_LEN: u32 = 1 << 17;
/// Where the VPN tells apps to send DNS queries.
pub const DNS_SERVER: Ipv4Addr = Ipv4Addr::new(198, 18, 0, 1);
/// Placeholders start here, clear of the DNS server.
const OFFSET: u32 = 256;
/// Names remembered before the oldest placeholder is used again. Far more than the lookups of
/// a flight, and enough to outlast any app's own DNS cache.
const MAX_NAMES: usize = 32 * 1024;

/// Which placeholder stands for which name. Android and apps remember the answer to a lookup when the
/// engine restarts, so give the next interface a clone of the same list. Otherwise their
/// connections would fail, or go to another site.
#[derive(Clone, Default)]
pub struct Names(Arc<Mutex<Table>>);

impl Names {
    /// Forget every name. New ones get other placeholders for as long as possible, so an app that
    /// still remembers an old one fails to connect instead of reaching another site.
    pub fn clear(&self) {
        let mut table = self.lock();
        table.by_name.clear();
        table.slots.fill("".into());
    }

    pub(crate) fn placeholder(&self, name: &str) -> Ipv4Addr {
        self.lock().placeholder(name)
    }

    pub(crate) fn destination(&self, addr: Ipv4Addr) -> Destination {
        self.lock().destination(addr)
    }

    fn lock(&self) -> MutexGuard<'_, Table> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[derive(Default)]
struct Table {
    slots: Vec<Arc<str>>,
    next: usize,
    by_name: HashMap<Arc<str>, usize>,
}

pub(crate) enum Destination {
    Name(Arc<str>),
    Address(Ipv4Addr),
    /// A placeholder that stands for nothing, for example from before SkyMux was turned off.
    Unknown,
}

impl Table {
    fn placeholder(&mut self, name: &str) -> Ipv4Addr {
        let slot = match self.by_name.get(name) {
            Some(slot) => *slot,
            None => self.assign(name.into()),
        };
        Ipv4Addr::from(FIRST + OFFSET + slot as u32)
    }

    fn assign(&mut self, name: Arc<str>) -> usize {
        let slot = self.next;
        self.next = (slot + 1) % MAX_NAMES;
        if slot == self.slots.len() {
            self.slots.push(name.clone());
        } else {
            let old = std::mem::replace(&mut self.slots[slot], name.clone());
            self.by_name.remove(&old);
        }
        self.by_name.insert(name, slot);
        slot
    }

    fn destination(&self, addr: Ipv4Addr) -> Destination {
        let Some(offset) = u32::from(addr)
            .checked_sub(FIRST)
            .filter(|o| *o < RANGE_LEN)
        else {
            return Destination::Address(addr);
        };
        offset
            .checked_sub(OFFSET)
            .and_then(|slot| self.slots.get(slot as usize))
            // Cleared, or a lookup of nothing.
            .filter(|name| !name.is_empty())
            .map_or(Destination::Unknown, |name| Destination::Name(name.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name_at(names: &Names, addr: Ipv4Addr) -> Option<String> {
        match names.destination(addr) {
            Destination::Name(name) => Some(name.to_string()),
            _ => None,
        }
    }

    #[test]
    fn a_reused_placeholder_no_longer_leads_to_the_old_name() {
        let names = Names::default();
        let first = names.placeholder("a.example");
        assert_eq!(names.placeholder("a.example"), first);
        for i in 0..MAX_NAMES {
            names.placeholder(&format!("{i}.example"));
        }
        assert_eq!(
            name_at(&names, first).as_deref(),
            Some(&*format!("{}.example", MAX_NAMES - 1))
        );
        let again = names.placeholder("a.example");
        assert_eq!(name_at(&names, again).as_deref(), Some("a.example"));
    }

    #[test]
    fn a_cleared_placeholder_stands_for_nothing() {
        let names = Names::default();
        let old = names.placeholder("a.example");
        names.clear();
        let new = names.placeholder("b.example");
        assert_eq!(name_at(&names, old), None);
        assert_eq!(name_at(&names, new).as_deref(), Some("b.example"));
        assert_ne!(names.placeholder("a.example"), old);
    }

    #[test]
    fn real_and_unassigned_addresses_are_told_apart() {
        let names = Names::default();
        let real = Ipv4Addr::new(93, 184, 216, 34);
        assert!(matches!(names.destination(real), Destination::Address(a) if a == real));
        assert!(matches!(
            names.destination(Ipv4Addr::new(198, 19, 255, 255)),
            Destination::Unknown
        ));
        assert!(matches!(
            names.destination(DNS_SERVER),
            Destination::Unknown
        ));
    }
}
