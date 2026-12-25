//! What the relay lets people take of its memory and its open connections, so that one of them
//! cannot leave nothing for the others.

use crate::machine::memory_of_machine;
use crate::owner::Owner;
use crate::traffic::{AllTraffic, Traffic};
use skymux_proto::budget::{Budget, Part};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError, Weak};

/// Bytes on their way between devices and websites, over all people. A download takes one or two MB.
const MAX_MEMORY: usize = 1024 * 1024 * 1024;
/// The same on a small machine, as a part of its memory. Each byte here can cost another in the
/// system's own buffers, and the rest of the relay needs room too.
const MEMORY_SHARE: usize = 4;
/// What everyone gets however much the others take: enough for a page, or a slow download.
const ALWAYS_MEMORY: usize = 4 * 1024 * 1024;
const ALWAYS_STREAMS: usize = 128;
/// What a connection to a website costs besides its bytes on the way: 14 KB while it is quiet.
const STREAM_MEMORY: usize = 32 * 1024;
/// Connections to websites for one person. A browser full of tabs has a few hundred.
const MAX_STREAMS_EACH: usize = 2048;

/// One person's part, shared by all of their sessions. Without limits for those who are many people.
#[derive(Clone)]
pub(crate) struct Person {
    /// See [`Owner::person`].
    pub(crate) name: Option<String>,
    pub(crate) memory: Option<Arc<Part>>,
    /// Counted apart from what goes to the devices. That waits when it is over the limit, but an upload
    /// has to end, and must not because of downloads.
    pub(crate) uploads: Option<Arc<Part>>,
    pub(crate) streams: Option<Arc<Part>>,
    /// Only for passes.
    pub(crate) traffic: Option<Arc<Traffic>>,
}

struct Known {
    memory: Weak<Part>,
    uploads: Weak<Part>,
    streams: Weak<Part>,
}

pub(crate) struct People {
    memory: Arc<Budget>,
    streams: Arc<Budget>,
    known: Mutex<HashMap<String, Known>>,
    traffic: AllTraffic,
}

impl Default for People {
    fn default() -> Self {
        Self::new(usize::MAX)
    }
}

impl People {
    /// With room for `streams` connections to websites, or fewer on a small machine.
    pub(crate) fn new(streams: usize) -> Self {
        let machine = memory_of_machine().unwrap_or(usize::MAX);
        let memory = MAX_MEMORY.min(machine / MEMORY_SHARE);
        let streams = streams.min(memory / STREAM_MEMORY);
        Self::with(
            Budget::new(memory, usize::MAX, ALWAYS_MEMORY),
            Budget::new(streams, MAX_STREAMS_EACH, ALWAYS_STREAMS),
        )
    }

    pub(crate) fn with(memory: Arc<Budget>, streams: Arc<Budget>) -> Self {
        Self {
            memory,
            streams,
            known: Mutex::default(),
            traffic: AllTraffic::default(),
        }
    }

    pub(crate) fn person(&self, owner: &Owner) -> Person {
        let name = owner.person();
        // The operator's token may serve a whole company, and a sister relay many people. Their
        // memory counts, each session on its own.
        if matches!(owner, Owner::Session(_) | Owner::Sister | Owner::Visitors) {
            return Person {
                name,
                memory: Some(self.memory.part()),
                uploads: Some(self.memory.part()),
                streams: None,
                traffic: None,
            };
        }
        let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        let key = name.clone().unwrap_or_default();
        // Everyone else has the operator's own token or a device that the operator paired.
        let has_pass = matches!(owner, Owner::Pass(_));
        let traffic = has_pass.then(|| self.traffic.of(&key));
        let found = known.get(&key);
        let found = found.and_then(|k| {
            Some((
                k.memory.upgrade()?,
                k.uploads.upgrade()?,
                k.streams.upgrade()?,
            ))
        });
        let (memory, uploads, streams) = found.unwrap_or_else(|| {
            known.retain(|_, person| person.memory.strong_count() > 0);
            let (memory, uploads) = (self.memory.part(), self.memory.part());
            let streams = self.streams.part();
            let person = Known {
                memory: Arc::downgrade(&memory),
                uploads: Arc::downgrade(&uploads),
                streams: Arc::downgrade(&streams),
            };
            known.insert(key, person);
            (memory, uploads, streams)
        });
        Person {
            name,
            memory: Some(memory),
            uploads: Some(uploads),
            streams: Some(streams),
            traffic,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skymux_proto::budget::Held;

    #[test]
    fn all_sessions_of_one_person_share_one_part() {
        let people = People::new(1000);
        let greedy = Owner::Pass("greedy".to_string());
        let (one, two) = (people.person(&greedy), people.person(&greedy));
        let mut streams = Held::new(one.streams);
        streams.add(500);
        assert!(Held::new(two.streams).is_full());
        let other = people.person(&Owner::Pass("other".to_string()));
        assert!(!Held::new(other.streams).is_full());

        drop((streams, one.memory, two.memory, other.memory));
        people.person(&Owner::Pass("next".to_string()));
        assert_eq!(
            people.known.lock().unwrap().len(),
            1,
            "gone people are forgotten"
        );
    }
}
