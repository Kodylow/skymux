//! Learns from the devices that share, and tells all of them what works best.
//!
//! Results are added up as they arrive. No single one is stored, and nothing in the sums says who
//! sent them. While a trial runs, a scrambled code for each person who takes part is kept with the
//! number of results they sent, so that nobody can decide alone. It goes when the trial ends.

mod coach;
mod evidence;
mod store;

pub use coach::{Coach, Decision, Event, Rules};

use self::store::Store;
use crate::clock::now_unix_secs;
use bytes::Bytes;
use ring::rand::{SecureRandom, SystemRandom};
use skymux_net::Signer;
use skymux_proto::learning::{Note, LESSON_PURPOSE};
use skymux_relay::{HttpRequest, HttpResponse};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::{watch, Notify};
use tracing::{info, warn};

/// Devices that hear nothing new for this long go back to their own settings.
const GOOD_FOR_SECS: u64 = 14 * 24 * 60 * 60;
/// How often to send the same again with a later date.
const REPEAT: Duration = Duration::from_secs(24 * 60 * 60);
/// How often results are written to the database. Decisions are written at once.
const SAVE_EVERY: Duration = Duration::from_secs(60);
const REPORT_PATH: &str = "/debug/learning";

struct State {
    /// `None` until it was loaded, so that an empty one never replaces what is stored.
    coach: Option<Coach>,
    unsaved: bool,
}

pub struct Learning {
    rules: Rules,
    signer: Signer,
    store: Store,
    state: Mutex<State>,
    lessons: watch::Sender<Bytes>,
    decided: Notify,
}

fn roll() -> f64 {
    let mut bytes = [0; 4];
    if SystemRandom::new().fill(&mut bytes).is_err() {
        warn!("no random numbers available");
    }
    f64::from(u32::from_be_bytes(bytes)) / (f64::from(u32::MAX) + 1.0)
}

impl Learning {
    /// Starts learning, or goes on with what `db_url` has. Needs a Tokio runtime.
    pub fn start(secret: &str, db_url: Option<String>, rules: Rules) -> Arc<Self> {
        let learning = Arc::new(Self {
            rules,
            signer: Signer::new(secret.as_bytes(), LESSON_PURPOSE),
            store: Store::new(db_url),
            state: Mutex::new(State {
                coach: None,
                unsaved: false,
            }),
            lessons: watch::Sender::default(),
            decided: Notify::new(),
        });
        tokio::spawn(learning.clone().keep());
        learning
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn keep(self: Arc<Self>) {
        let coach = loop {
            match self.store.load().await {
                Ok(coach) => break coach,
                Err(error) => warn!(%error, "cannot load what was learned; trying again"),
            }
            tokio::time::sleep(SAVE_EVERY).await;
        };
        {
            let mut state = self.lock();
            let mut coach = coach.unwrap_or_default();
            coach.plan(&mut roll);
            state.coach = Some(coach);
            self.teach(&mut state);
        }
        let mut repeat = tokio::time::interval(REPEAT);
        repeat.tick().await;
        loop {
            tokio::select! {
                () = tokio::time::sleep(SAVE_EVERY) => {}
                () = self.decided.notified() => {}
                _ = repeat.tick() => self.teach(&mut self.lock()),
            }
            let to_save = {
                let mut state = self.lock();
                let unsaved = std::mem::take(&mut state.unsaved);
                state.coach.clone().filter(|_| unsaved)
            };
            if let Some(coach) = to_save {
                if let Err(error) = self.store.save(&coach).await {
                    warn!(%error, "cannot save what was learned; trying again");
                    self.lock().unsaved = true;
                }
            }
        }
    }

    /// Sends every device what is known now.
    fn teach(&self, state: &mut State) {
        let Some(coach) = &mut state.coach else {
            return;
        };
        let lesson = coach.lesson(&self.rules, now_unix_secs(), GOOD_FOR_SECS);
        state.unsaved = true;
        let json = serde_json::to_vec(&lesson).expect("names and numbers are valid JSON");
        self.lessons.send_replace(self.signer.sign(&json).into());
    }

    pub fn lessons(&self) -> watch::Receiver<Bytes> {
        self.lessons.subscribe()
    }

    pub fn learn(&self, person: &str, note: &Note) {
        let mut state = self.lock();
        let Some(coach) = &mut state.coach else {
            return;
        };
        let before = coach.events().count();
        let changed = coach.learn(person, note, &self.rules, now_unix_secs(), &mut roll);
        if coach.events().count() > before {
            if let Some(event) = coach.events().last() {
                info!(reach = ?event.reach, decision = ?event.decision, new = ?event.new, gain = event.gain, comparisons = event.comparisons, "learned something");
            }
        }
        state.unsaved = true;
        if changed {
            self.teach(&mut state);
            self.decided.notify_one();
        }
    }

    /// A copy of everything learned so far.
    pub fn coach(&self) -> Option<Coach> {
        self.lock().coach.clone()
    }

    pub(crate) fn operator_only(request: &HttpRequest) -> bool {
        request.path == REPORT_PATH
    }

    pub(crate) fn respond(&self, request: &HttpRequest) -> Option<HttpResponse> {
        if !request.is_read() || request.path != REPORT_PATH {
            return None;
        }
        let report = self.lock().coach.as_ref().map(Coach::report);
        Some(HttpResponse::json("200 OK", &report))
    }
}
