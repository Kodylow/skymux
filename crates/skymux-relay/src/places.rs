//! Places for loading several things at once. One that gets no answer lends its place to others.

use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// How long a request keeps its place without an answer. Most sites answer far sooner.
const PATIENCE: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Answer {
    Awaited,
    Overdue,
    Here,
}

struct State {
    held: Option<OwnedSemaphorePermit>,
    /// What an answer needs besides the place.
    shared: Vec<OwnedSemaphorePermit>,
    answer: Answer,
}

/// The places for what one page loads. `shared` limits the answers that are read or waiting for more
/// work, over many pages.
pub(crate) struct Places {
    own: Arc<Semaphore>,
    shared: Arc<[Arc<Semaphore>]>,
}

impl Places {
    pub(crate) fn new(count: usize, shared: impl Into<Arc<[Arc<Semaphore>]>>) -> Self {
        Self {
            own: Arc::new(Semaphore::new(count)),
            shared: shared.into(),
        }
    }

    /// A place, if any is free. Loads whose answer has come go first.
    pub(crate) fn take(&self) -> Option<Place> {
        let held = self.own.clone().try_acquire_owned().ok()?;
        Some(Place {
            places: self.own.clone(),
            shared: self.shared.clone(),
            state: Mutex::new(State {
                held: Some(held),
                shared: Vec::new(),
                answer: Answer::Awaited,
            }),
        })
    }

    pub(crate) fn is_full(&self) -> bool {
        self.own.available_permits() == 0
    }
}

/// The place of one load. While the answer is overdue others may use it, but an answer is read only
/// with a place, so the places still limit what is in memory.
pub(crate) struct Place {
    places: Arc<Semaphore>,
    shared: Arc<[Arc<Semaphore>]>,
    state: Mutex<State>,
}

impl Place {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lend(&self) {
        let mut state = self.state();
        if state.answer == Answer::Awaited {
            state.answer = Answer::Overdue;
            state.held = None;
            state.shared.clear();
        }
    }

    /// Run a request that calls [`Self::answered`] as soon as its answer begins.
    pub(crate) async fn during<T>(&self, request: impl Future<Output = T>) -> T {
        self.state().answer = Answer::Awaited;
        let lend = async {
            tokio::time::sleep(PATIENCE).await;
            self.lend();
            std::future::pending().await
        };
        tokio::select! {
            biased;
            done = request => done,
            never = lend => never,
        }
    }

    /// Returns once the load has a place again to read its answer.
    pub(crate) async fn answered(&self) {
        let (has_place, has_shared) = {
            let mut state = self.state();
            state.answer = Answer::Here;
            (state.held.is_some(), !state.shared.is_empty())
        };
        if !has_place {
            // Fails only for closed places, and these never are.
            let held = self.places.clone().acquire_owned().await.ok();
            self.state().held = held;
        }
        if !has_shared {
            let mut permits = Vec::with_capacity(self.shared.len());
            for limit in self.shared.iter() {
                permits.extend(limit.clone().acquire_owned().await);
            }
            self.state().shared = permits;
        }
    }

    /// Give the place back for good.
    pub(crate) fn leave(&self) {
        let mut state = self.state();
        state.held = None;
        state.shared.clear();
    }

    pub(crate) fn is_overdue(&self) -> bool {
        self.state().answer == Answer::Overdue
    }

    pub(crate) fn is_answered(&self) -> bool {
        self.state().answer == Answer::Here
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn answers_of_all_pages_share_a_limit_that_dead_hosts_do_not_use() {
        let relay = Arc::new(Semaphore::new(2));
        let page = || Places::new(8, [relay.clone()]);
        let pages = [page(), page()];
        let dead: Vec<_> = pages[0].take().into_iter().chain(pages[0].take()).collect();
        for place in &dead {
            let never = place.during(std::future::pending::<()>());
            let _ = tokio::time::timeout(PATIENCE * 2, never).await;
        }
        assert_eq!(relay.available_permits(), 2);

        let answers: Vec<_> = pages.iter().filter_map(Places::take).collect();
        for place in &answers {
            place.during(place.answered()).await;
        }
        let late = pages[1].take().unwrap();
        let mut answered = std::pin::pin!(late.during(late.answered()));
        let wait = tokio::time::timeout(PATIENCE * 2, &mut answered).await;
        assert!(wait.is_err(), "read more than the relay may hold");
        answers[0].leave();
        answered.await;
        assert_eq!(relay.available_permits(), 0);
        late.leave();
        assert_eq!(relay.available_permits(), 1);
    }
}
