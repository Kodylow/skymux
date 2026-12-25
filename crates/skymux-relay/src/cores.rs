//! Limits how many cores page work may keep busy and how many pictures it holds, for one person and
//! over all.

use crate::owner::Owner;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};
use tokio::sync::Semaphore;

static CORES: LazyLock<usize> =
    LazyLock::new(|| std::thread::available_parallelism().map_or(1, |n| n.get()));

/// Page work that keeps a core busy. Holding it to the number of cores leaves the async workers,
/// which carry everyone's traffic, their share of the machine.
static CPU: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(*CORES)));

/// Pictures of pages that the relay holds as they came, up to 4 MB each. One core shrinks a few
/// dozen in a second, so more would only wait for it.
const MAX_PICTURES: usize = 48;
/// The same for all pages of one person. One page loads eight.
const MAX_PICTURES_EACH: usize = 16;
static PICTURES: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(MAX_PICTURES)));

/// The shares of people who have pages or work here: their cores and their pictures.
static SHARES: LazyLock<Mutex<HashMap<Owner, [Weak<Semaphore>; 2]>>> =
    LazyLock::new(Mutex::default);

/// One person's part of both, for all of their pages and installs together. Work waits for it before it
/// queues for a core, so a person with much to do never has more than this ahead of others.
#[derive(Clone)]
pub(crate) struct CpuShare {
    cores: Arc<Semaphore>,
    pictures: Arc<Semaphore>,
}

impl CpuShare {
    /// All cores but one, so that somebody else's page can start at once.
    pub(crate) fn of(owner: &Owner) -> Self {
        let mut shares = SHARES.lock().unwrap_or_else(PoisonError::into_inner);
        // Work that is under way still counts when its page is gone.
        let [cores, pictures] = shares.get(owner).cloned().unwrap_or_default();
        let or_new = |share: Weak<Semaphore>, most: usize| {
            let share = share.upgrade();
            share.unwrap_or_else(|| Arc::new(Semaphore::new(most)))
        };
        let share = Self {
            cores: or_new(cores, (*CORES - 1).max(1)),
            pictures: or_new(pictures, MAX_PICTURES_EACH),
        };
        shares.retain(|_, parts| parts.iter().any(|part| part.strong_count() > 0));
        let parts = [&share.cores, &share.pictures].map(Arc::downgrade);
        shares.insert(owner.clone(), parts);
        share
    }

    /// Whoever holds a picture needs a permit of each, taken in this order.
    pub(crate) fn pictures(&self) -> [Arc<Semaphore>; 2] {
        [self.pictures.clone(), PICTURES.clone()]
    }

    pub(crate) async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        let mine = self.cores.clone().acquire_owned().await.ok()?;
        let core = CPU.clone().acquire_owned().await.ok()?;
        let task = tokio::task::spawn_blocking(move || {
            // Held by the work itself, which goes on even if the page is given up.
            let _permits = (mine, core);
            work()
        });
        task.await.ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn one_person_has_one_share_until_their_work_is_done() {
        let (greedy, other) = (Owner::Session(u64::MAX), Owner::Session(u64::MAX - 1));
        let share = CpuShare::of(&greedy);
        let all = share.cores.available_permits() as u32;
        let running = share.cores.clone().acquire_many_owned(all).await.unwrap();
        drop(share);
        assert_eq!(CpuShare::of(&greedy).cores.available_permits(), 0);
        assert!(CpuShare::of(&other).run(|| true).await.unwrap());
        drop(running);
        assert!(CpuShare::of(&greedy).run(|| true).await.unwrap());
    }
}
