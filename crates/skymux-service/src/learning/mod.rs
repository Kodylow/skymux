//! Learns from the devices that share, and tells all of them what works best.
//!
//! Results are added up as they arrive. No single one is stored, and nothing in the sums says who
//! sent them. Who took part in a running trial is only in memory, so that nobody has more say than
//! others. It goes when the trial ends or the relay restarts.

mod checkups;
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
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};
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
    /// There is something new to tell devices.
    untold: bool,
    told: Option<Instant>,
    /// When each person's last result came. Forgotten once the next one may come.
    heard: HashMap<String, Instant>,
}

pub struct Learning {
    rules: Rules,
    signer: Signer,
    state: Mutex<State>,
    lessons: watch::Sender<Bytes>,
    decided: Arc<Notify>,
}

impl Drop for Learning {
    fn drop(&mut self) {
        self.decided.notify_one();
    }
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
            state: Mutex::new(State {
                coach: None,
                unsaved: false,
                untold: false,
                told: None,
                heard: HashMap::new(),
            }),
            lessons: watch::Sender::default(),
            decided: Arc::default(),
        });
        tokio::spawn(Self::keep(
            Arc::downgrade(&learning),
            Store::new(db_url),
            learning.decided.clone(),
        ));
        learning
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn keep(owner: Weak<Self>, store: Store, decided: Arc<Notify>) {
        while owner.strong_count() != 0 {
            let (writer, coach) = loop {
                match store.load().await {
                    Ok(coach) => break coach,
                    Err(error) => warn!(%error, "cannot load what was learned; trying again"),
                }
                tokio::select! {
                    () = tokio::time::sleep(SAVE_EVERY) => {}
                    () = decided.notified() => {}
                }
                if owner.strong_count() == 0 {
                    return;
                }
            };
            {
                let Some(this) = owner.upgrade() else {
                    return;
                };
                let mut state = this.lock();
                let mut coach = coach.unwrap_or_default();
                coach.plan(&mut roll);
                state.coach = Some(coach);
                this.teach(&mut state);
            }
            let mut repeat = tokio::time::interval(REPEAT);
            repeat.tick().await;
            loop {
                let repeat_due = tokio::select! {
                    () = tokio::time::sleep(SAVE_EVERY) => false,
                    () = decided.notified() => false,
                    _ = repeat.tick() => true,
                };
                let Some(this) = owner.upgrade() else {
                    return;
                };
                if writer.closed() {
                    break;
                }
                let to_save = {
                    let mut state = this.lock();
                    let now = Instant::now();
                    let recent = |at: &Instant| now - *at < this.rules.between_results;
                    state.heard.retain(|_, at| recent(at));
                    if let Some(coach) = &mut state.coach {
                        coach.forget_old(now_unix_secs());
                    }
                    let rested = |at| now - at >= this.rules.between_lessons;
                    if repeat_due || (state.untold && state.told.is_none_or(rested)) {
                        this.teach(&mut state);
                    }
                    let unsaved = std::mem::take(&mut state.unsaved);
                    state.coach.clone().filter(|_| unsaved)
                };
                if let Some(coach) = to_save {
                    if let Err(error) = writer.save(&coach).await {
                        warn!(%error, "cannot save what was learned; trying again");
                        if writer.closed() {
                            break;
                        }
                        this.lock().unsaved = true;
                    }
                }
            }
            if let Some(this) = owner.upgrade() {
                let mut state = this.lock();
                state.coach = None;
                state.heard.clear();
                this.lessons.send_replace(Bytes::new());
            }
            drop(writer);
            tokio::time::sleep(SAVE_EVERY).await;
        }
    }

    /// Sends every device what is known now.
    fn teach(&self, state: &mut State) {
        let Some(coach) = &mut state.coach else {
            return;
        };
        let lesson = coach.lesson(&self.rules, now_unix_secs(), GOOD_FOR_SECS);
        state.unsaved = true;
        state.untold = false;
        state.told = Some(Instant::now());
        let json = serde_json::to_vec(&lesson).expect("names and numbers are valid JSON");
        self.lessons.send_replace(self.signer.sign(&json).into());
    }

    pub fn lessons(&self) -> watch::Receiver<Bytes> {
        self.lessons.subscribe()
    }

    pub fn learn(&self, person: &str, note: &Note) {
        let mut state = self.lock();
        let state = &mut *state;
        let Some(coach) = &mut state.coach else {
            return;
        };
        let now = Instant::now();
        let result = match note {
            Note::Trial(result) => result,
            Note::Checkup(checkup) => {
                state.unsaved |= coach.add_checkup(person, checkup, now_unix_secs());
                return;
            }
        };
        let last = state.heard.get(person);
        if last.is_some_and(|last| now - *last < self.rules.between_results) {
            return;
        }
        state.heard.insert(person.to_string(), now);
        let before = coach.events().count();
        let changed = coach.learn(person, result, &self.rules, now_unix_secs(), &mut roll);
        if coach.events().count() > before {
            if let Some(event) = coach.events().last() {
                info!(reach = ?event.reach, decision = ?event.decision, new = ?event.new, gain = event.gain, comparisons = event.comparisons, "learned something");
            }
        }
        state.unsaved = true;
        if changed {
            state.untold = true;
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

#[cfg(test)]
mod tests {
    use super::*;
    use skymux_proto::learning::{Speed, TrialResult};

    #[tokio::test]
    async fn a_flood_of_results_counts_once_and_sends_nothing_new() {
        let learning = Learning::start("secret", None, Rules::default());
        let mut lessons = learning.lessons();
        lessons.changed().await.unwrap();
        lessons.borrow_and_update();
        let comparisons = || {
            let report = learning.coach().unwrap().report().to_string();
            report.matches("\"comparisons\":0").count()
        };
        let untouched = comparisons();
        for trial in 0..=4 {
            for _ in 0..1000 {
                let (gain, speed) = (-1.0, Speed::Unknown);
                let result = TrialResult { trial, gain, speed };
                learning.learn("someone", &Note::Trial(result));
            }
        }
        assert!(comparisons() >= untouched - 1);
        tokio::task::yield_now().await;
        assert!(!lessons.has_changed().unwrap());
    }
}
