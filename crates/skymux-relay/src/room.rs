//! How much the relay keeps for devices that have lost their connection, so that neither many of
//! them nor one person can use it up.

use crate::config::MAX_KEPT_STREAMS;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Most bytes kept, over all devices.
pub(crate) const MAX_BYTES: usize = 256 * 1024 * 1024;
/// One person gets at most this part of everything.
const SHARE: usize = 4;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Amount {
    streams: usize,
    bytes: usize,
}

impl Amount {
    fn change(&mut self, from: Self, to: Self) {
        self.streams = self.streams - from.streams + to.streams;
        self.bytes = self.bytes - from.bytes + to.bytes;
    }

    fn fits(self, most: Self) -> bool {
        self.streams <= most.streams && self.bytes <= most.bytes
    }
}

#[derive(Default)]
struct Taken {
    all: Amount,
    by_person: HashMap<String, Amount>,
}

pub(crate) struct Room {
    most: Amount,
    taken: Mutex<Taken>,
}

impl Default for Room {
    fn default() -> Self {
        Self::new(MAX_KEPT_STREAMS, MAX_BYTES)
    }
}

impl Room {
    pub(crate) fn new(streams: usize, bytes: usize) -> Self {
        Self {
            most: Amount { streams, bytes },
            taken: Mutex::default(),
        }
    }

    /// Something kept for `person`, which takes no room yet. `None` is a sister relay, which serves
    /// many people.
    pub(crate) fn enter(self: &Arc<Self>, person: Option<String>) -> Place {
        Place {
            room: self.clone(),
            person,
            amount: Amount::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Taken> {
        self.taken.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What one part of the relay takes of a [`Room`], given back when dropped.
pub(crate) struct Place {
    room: Arc<Room>,
    person: Option<String>,
    amount: Amount,
}

impl Place {
    /// Takes this much from now on. Changes nothing and returns false if that is more than before
    /// and there is no room for it.
    pub(crate) fn resize(&mut self, streams: usize, bytes: usize) -> bool {
        let wanted = Amount { streams, bytes };
        if wanted == self.amount {
            return true;
        }
        let most = self.room.most;
        let share = Amount {
            streams: most.streams.div_ceil(SHARE),
            bytes: most.bytes / SHARE,
        };
        let grows = !wanted.fits(self.amount);
        let mut taken = self.room.lock();

        let mut all = taken.all;
        all.change(self.amount, wanted);
        if grows && !all.fits(most) {
            return false;
        }
        if let Some(person) = &self.person {
            let mut theirs = taken.by_person.get(person).copied().unwrap_or_default();
            theirs.change(self.amount, wanted);
            if grows && !theirs.fits(share) {
                return false;
            }
            if theirs == Amount::default() {
                taken.by_person.remove(person);
            } else {
                taken.by_person.insert(person.clone(), theirs);
            }
        }
        taken.all = all;
        drop(taken);
        self.amount = wanted;
        true
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.resize(0, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_person_leaves_room_for_others_and_gives_theirs_back() {
        let room = Arc::new(Room::new(8, 800));
        let enter = |person: &str| room.enter(Some(person.to_string()));
        let (mut phone, mut laptop) = (enter("ann"), enter("ann"));
        assert!(phone.resize(1, 150));
        assert!(!laptop.resize(1, 51), "over their share of the bytes");
        assert!(!laptop.resize(2, 1), "over their share of the streams");
        assert!(laptop.resize(1, 50));
        assert!(enter("ben").resize(2, 200));

        drop(phone);
        assert!(laptop.resize(2, 200));
        drop(laptop);
        assert_eq!(room.lock().all, Amount::default());
        assert!(room.lock().by_person.is_empty());
    }

    #[test]
    fn everyone_together_stays_within_the_limit() {
        let room = Arc::new(Room::new(8, 800));
        let mut sister = room.enter(None);
        assert!(sister.resize(1, 700), "it serves many people");
        let mut ann = room.enter(Some("ann".to_string()));
        assert!(!ann.resize(1, 101));
        assert!(ann.resize(1, 100));
    }
}
