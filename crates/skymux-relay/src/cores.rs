//! Limits how many cores page work may keep busy, and how many of them for one person.

use crate::owner::Owner;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};
use tokio::sync::Semaphore;

static CORES: LazyLock<usize> =
    LazyLock::new(|| std::thread::available_parallelism().map_or(1, |n| n.get()));

/// Page work that keeps a core busy. Holding it to the number of cores leaves the async workers,
/// which carry everyone's traffic, their share of the machine.
static CPU: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(*CORES)));

/// The shares of people who have pages or work here.
static SHARES: LazyLock<Mutex<HashMap<Owner, Weak<Semaphore>>>> = LazyLock::new(Mutex::default);

/// One person's part of the cores, for all of their pages and installs together. Work waits for it before it
/// queues for a core, so a person with much to do never has more than this ahead of others.
#[derive(Clone)]
pub(crate) struct CpuShare(Arc<Semaphore>);

impl CpuShare {
    /// All cores but one, so that somebody else's page can start at once.
    pub(crate) fn of(owner: &Owner) -> Self {
        let mut shares = SHARES.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(share) = shares.get(owner).and_then(Weak::upgrade) {
            return Self(share);
        }
        shares.retain(|_, share| share.strong_count() > 0);
        let share = Arc::new(Semaphore::new((*CORES - 1).max(1)));
        shares.insert(owner.clone(), Arc::downgrade(&share));
        Self(share)
    }

    pub(crate) async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        let mine = self.0.clone().acquire_owned().await.ok()?;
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
        let all = share.0.available_permits() as u32;
        let running = share.0.clone().acquire_many_owned(all).await.unwrap();
        drop(share);
        assert_eq!(CpuShare::of(&greedy).0.available_permits(), 0);
        assert!(CpuShare::of(&other).run(|| true).await.unwrap());
        drop(running);
        assert!(CpuShare::of(&greedy).run(|| true).await.unwrap());
    }
}
