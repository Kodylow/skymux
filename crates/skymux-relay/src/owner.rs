//! Tells people apart, so that nobody can take all of what they share.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Whose page or connection it is. Not an address, because everyone on a plane may share one.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Owner {
    /// The hash of a pass, which covers all of its carriers.
    Pass(String),
    /// The id of a paired device.
    Device(String),
    /// A session of someone with the operator's own token or certificate, who can open as many
    /// sessions as they like. So a limit does not hold them back.
    Session(u64),
    /// A sister relay, on behalf of its devices.
    Sister,
    /// Everyone who reads on the website, without a pass or a device. Together they get what one
    /// person gets, because they can't be told apart for certain.
    Visitors,
}

impl Owner {
    /// The same for everything one person does. Everyone with the operator's token counts as one.
    /// `None` for a sister relay and for
    /// visitors, who are many people.
    pub(crate) fn person(&self) -> Option<String> {
        match self {
            Self::Pass(hash) => Some(format!("pass:{hash}")),
            Self::Device(id) => Some(format!("device:{id}")),
            Self::Session(_) => Some("operator".to_string()),
            Self::Sister | Self::Visitors => None,
        }
    }
}

/// Connections one person can have to the sealed service: four pages, as with pages that the relay
/// loads itself, the connection that waits for the next page, and one that is replacing it.
const MAX_PER_OWNER: usize = 6;

/// How many connections to the sealed service each person has. The service cannot count them itself,
/// because all of them come from this relay.
#[derive(Default)]
pub(crate) struct SealedStreams(Arc<Mutex<HashMap<Owner, usize>>>);

/// One of a person's connections, given back when dropped.
pub(crate) struct SealedSlot {
    streams: Arc<Mutex<HashMap<Owner, usize>>>,
    owner: Owner,
}

fn lock(streams: &Mutex<HashMap<Owner, usize>>) -> MutexGuard<'_, HashMap<Owner, usize>> {
    streams.lock().unwrap_or_else(PoisonError::into_inner)
}

impl SealedStreams {
    /// `None` if `owner` has too many already.
    pub(crate) fn enter(&self, owner: &Owner) -> Option<SealedSlot> {
        let mut streams = lock(&self.0);
        let open = streams.get(owner).copied().unwrap_or(0);
        if open >= MAX_PER_OWNER {
            return None;
        }
        streams.insert(owner.clone(), open + 1);
        Some(SealedSlot {
            streams: self.0.clone(),
            owner: owner.clone(),
        })
    }
}

impl Drop for SealedSlot {
    fn drop(&mut self) {
        let mut streams = lock(&self.streams);
        if let Some(open) = streams.get_mut(&self.owner) {
            *open -= 1;
            if *open == 0 {
                streams.remove(&self.owner);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_person_cannot_take_every_connection() {
        let streams = SealedStreams::default();
        let (greedy, other) = (Owner::Pass("a".to_string()), Owner::Session(1));
        let mut slots: Vec<_> = (0..MAX_PER_OWNER)
            .map(|_| streams.enter(&greedy).unwrap())
            .collect();
        assert!(streams.enter(&greedy).is_none());
        assert!(streams.enter(&other).is_some());

        slots.pop();
        slots.push(streams.enter(&greedy).unwrap());
        assert!(streams.enter(&greedy).is_none());

        drop(slots);
        assert!(lock(&streams.0).is_empty(), "people who left are forgotten");
    }
}
