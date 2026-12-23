//! Dense storage under keys it hands out itself.
//!
//! Whoever inserts a value keeps its key, so finding it again is an array read instead of a hash
//! and a probe. A key never matches the value that later takes the same slot, so an answer that
//! comes late finds nothing rather than a stranger.

/// Low bits of a [`Key`] that name the slot. The rest count insertions, which 4 KB pieces would
/// use up after 4 PB.
const SLOT_BITS: u32 = 24;
/// Ends the list of free slots.
const NO_SLOT: u32 = u32::MAX;
/// An empty [`Slots`] with more slots than this gives its memory back.
const KEEP_SLOTS: usize = 256;

/// Names one value of one [`Slots`]. Keys are ordered by when their values were inserted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Key(u64);

impl Key {
    fn slot(self) -> usize {
        (self.0 & ((1 << SLOT_BITS) - 1)) as usize
    }
}

#[derive(Debug)]
enum Slot<T> {
    Used(Key, T),
    Free { next: u32 },
}

#[derive(Debug)]
pub(crate) struct Slots<T> {
    slots: Vec<Slot<T>>,
    free: u32,
    len: usize,
    inserted: u64,
}

impl<T> Default for Slots<T> {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            free: NO_SLOT,
            len: 0,
            inserted: 0,
        }
    }
}

impl<T> Slots<T> {
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Callers bound how much they store. Panics at 16 million values.
    pub(crate) fn insert(&mut self, value: T) -> Key {
        let slot = if self.free == NO_SLOT {
            self.slots.len()
        } else {
            self.free as usize
        };
        assert!(slot < 1 << SLOT_BITS, "too many values");
        let key = Key(self.inserted << SLOT_BITS | slot as u64);
        self.inserted += 1;
        self.len += 1;
        match self.slots.get_mut(slot) {
            Some(free) => {
                if let Slot::Free { next } = *free {
                    self.free = next;
                }
                *free = Slot::Used(key, value);
            }
            None => self.slots.push(Slot::Used(key, value)),
        }
        key
    }

    pub(crate) fn get(&self, key: Key) -> Option<&T> {
        match self.slots.get(key.slot()) {
            Some(Slot::Used(k, value)) if *k == key => Some(value),
            _ => None,
        }
    }

    pub(crate) fn get_mut(&mut self, key: Key) -> Option<&mut T> {
        match self.slots.get_mut(key.slot()) {
            Some(Slot::Used(k, value)) if *k == key => Some(value),
            _ => None,
        }
    }

    pub(crate) fn contains(&self, key: Key) -> bool {
        self.get(key).is_some()
    }

    pub(crate) fn remove(&mut self, key: Key) -> Option<T> {
        self.get(key)?;
        let free = Slot::Free { next: self.free };
        let Slot::Used(_, value) = std::mem::replace(&mut self.slots[key.slot()], free) else {
            return None;
        };
        self.free = key.slot() as u32;
        self.len -= 1;
        if self.len == 0 && self.slots.len() > KEEP_SLOTS {
            self.slots = Vec::new();
            self.free = NO_SLOT;
        }
        Some(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_find_their_own_value_and_never_a_later_one() {
        let mut slots = Slots::default();
        let a = slots.insert("a");
        let b = slots.insert("b");
        assert_eq!(slots.remove(a), Some("a"));
        assert_eq!(slots.remove(a), None);
        let c = slots.insert("c");
        assert_eq!(c.slot(), a.slot(), "slots are used again");
        assert_eq!((slots.get(a), slots.contains(b)), (None, true));
        assert_eq!(slots.get_mut(c), Some(&mut "c"));
        assert!(a < b && b < c, "in order of insertion");
        assert_eq!(slots.len(), 2);
    }

    #[test]
    fn a_burst_gives_its_memory_back() {
        let mut slots = Slots::default();
        let keys: Vec<_> = (0..=KEEP_SLOTS).map(|n| slots.insert(n)).collect();
        for key in &keys {
            slots.remove(*key);
        }
        assert!(slots.is_empty());
        assert_eq!(slots.slots.capacity(), 0);
        slots.insert(7);
        assert_eq!(slots.get(keys[0]), None, "old keys stay invalid");
    }
}
