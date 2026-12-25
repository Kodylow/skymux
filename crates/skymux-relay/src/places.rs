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
    answer: Answer,
}

/// The place of one load. While the answer is overdue others may use it, but an answer is read only
/// with a place, so the places still limit what is in memory.
pub(crate) struct Place {
    places: Arc<Semaphore>,
    state: Mutex<State>,
}

impl Place {
    /// One of `places`, if any is free. Loads whose answer has come go first.
    pub(crate) fn take(places: &Arc<Semaphore>) -> Option<Self> {
        let held = places.clone().try_acquire_owned().ok()?;
        Some(Self {
            places: places.clone(),
            state: Mutex::new(State {
                held: Some(held),
                answer: Answer::Awaited,
            }),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lend(&self) {
        let mut state = self.state();
        if state.answer == Answer::Awaited {
            state.answer = Answer::Overdue;
            state.held = None;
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
        let has_place = {
            let mut state = self.state();
            state.answer = Answer::Here;
            state.held.is_some()
        };
        if !has_place {
            // Fails only for closed places, and these never are.
            let held = self.places.clone().acquire_owned().await.ok();
            self.state().held = held;
        }
    }

    /// Give the place back for good.
    pub(crate) fn leave(&self) {
        self.state().held = None;
    }

    pub(crate) fn is_overdue(&self) -> bool {
        self.state().answer == Answer::Overdue
    }

    pub(crate) fn is_answered(&self) -> bool {
        self.state().answer == Answer::Here
    }
}
