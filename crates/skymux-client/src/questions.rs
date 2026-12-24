//! Questions that someone asked, and the answers that came back. They are in one file beside the
//! saved pages, so a question outlives a lost connection and a restart.

use crate::saved::{now, SavedPages};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use skymux_proto::ask::{Answer, KEPT_FOR};
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use tokio::sync::watch;

const FILE: &str = "questions.json";
const MAX_KEPT: usize = 50;
/// Most questions without an answer yet. Another app on a phone can ask too, and each costs the
/// relay's owner money.
const MAX_OPEN: usize = 5;
/// A question that found no connection for this long is no longer sent.
const WANTED_FOR: u64 = 3 * 24 * 60 * 60;
const NEVER_SENT: &str = "There was no connection for three days, so SkyMux stopped trying.";
const NOT_FETCHED: &str = "The answer did not reach this device within a day. Ask again.";
const OTHER_RELAY: &str = "You asked this on another SkyMux server. Ask again to send it to the \
    one you use now.";

/// Protects the file from two changes at once in this process.
static CHANGING: Mutex<()> = Mutex::new(());

/// Told after every change. One for the whole process, because an engine that was just stopped can
/// still write an answer that the next one waits for.
static CHANGES: LazyLock<watch::Sender<u64>> = LazyLock::new(|| watch::channel(0).0);

pub(crate) type QuestionId = [u8; 16];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum State {
    Waiting,
    /// The relay has it since this time and works on it, with or without a connection.
    Sent(u64),
    Answered(Answer),
    /// Holds a sentence for the reader.
    Failed(String),
}

impl State {
    pub(crate) fn is_open(&self) -> bool {
        matches!(self, Self::Waiting | Self::Sent(_))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Question {
    pub(crate) id: QuestionId,
    pub(crate) text: String,
    /// In seconds since 1970.
    pub(crate) asked_at: u64,
    pub(crate) state: State,
    /// The address of the relay it was meant for. The reader agreed to no other.
    pub(crate) relay: String,
}

impl Question {
    /// Why this is not sent to `relay` any more, if so.
    fn why_give_up(&self, relay: &str, now: u64) -> Option<&'static str> {
        let since = |then: u64| now.saturating_sub(then);
        match self.state {
            State::Waiting | State::Sent(_) if self.relay != relay => Some(OTHER_RELAY),
            State::Waiting if since(self.asked_at) > WANTED_FOR => Some(NEVER_SENT),
            State::Sent(at) if since(at) > KEPT_FOR.as_secs() => Some(NOT_FETCHED),
            _ => None,
        }
    }
}

/// Make room for one more question, without dropping one that is still open.
fn make_room(list: &mut Vec<Question>) {
    while list.len() >= MAX_KEPT {
        let Some(oldest) = list.iter().rposition(|q| !q.state.is_open()) else {
            return;
        };
        list.remove(oldest);
    }
}

/// The file with the questions.
#[derive(Clone)]
pub(crate) struct Questions {
    saved: SavedPages,
    /// The relay that this device uses now.
    relay: Arc<str>,
}

impl Questions {
    pub(crate) fn new(saved: SavedPages, relay: &str) -> Self {
        Self {
            saved,
            relay: relay.into(),
        }
    }

    /// Whether the local page may show all of them.
    pub(crate) fn are_listed(&self) -> bool {
        self.saved.is_listed()
    }

    /// Hears of every change from now on.
    pub(crate) fn changes(&self) -> watch::Receiver<u64> {
        CHANGES.subscribe()
    }

    fn path(&self) -> PathBuf {
        self.saved.dir().join(FILE)
    }

    fn read(&self) -> Vec<Question> {
        let file = fs::read(self.path()).unwrap_or_default();
        serde_json::from_slice(&file).unwrap_or_default()
    }

    /// Storage can stall, and the carriers must not wait for it.
    async fn on_disk<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Self) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let questions = self.clone();
        let task = tokio::task::spawn_blocking(move || work(&questions));
        task.await.map_err(io::Error::other)?
    }

    /// The latest first. A damaged or missing file has none.
    pub(crate) async fn list(&self) -> io::Result<Vec<Question>> {
        self.on_disk(|questions| Ok(questions.read())).await
    }

    async fn change<T: Send + 'static>(
        &self,
        change: impl FnOnce(&mut Vec<Question>) -> T + Send + 'static,
    ) -> io::Result<T> {
        self.on_disk(|questions| {
            let _changing = CHANGING.lock().unwrap_or_else(PoisonError::into_inner);
            let mut list = questions.read();
            let result = change(&mut list);
            let file = serde_json::to_vec(&list)?;
            questions.saved.replace(&questions.path(), &file)?;
            // Told from here, where nothing can be cancelled: whoever asked for the change may be
            // stopped as soon as another task sees it in the file.
            CHANGES.send_modify(|n| *n = n.wrapping_add(1));
            Ok(result)
        })
        .await
    }

    /// Returns `None` if too many questions wait for an answer already.
    pub(crate) async fn add(&self, text: String) -> io::Result<Option<QuestionId>> {
        let mut id = [0; 16];
        if SystemRandom::new().fill(&mut id).is_err() {
            return Err(io::Error::other("no random numbers available"));
        }
        let question = Question {
            id,
            text,
            asked_at: now(),
            state: State::Waiting,
            relay: self.relay.to_string(),
        };
        self.change(move |list| {
            if list.iter().filter(|q| q.state.is_open()).count() >= MAX_OPEN {
                return None;
            }
            make_room(list);
            list.insert(0, question);
            Some(id)
        })
        .await
    }

    /// Note what became of a question. Does nothing if someone removed it meanwhile, or if it has
    /// ended: a SkyMux that is just stopping can still write.
    pub(crate) async fn set(&self, id: QuestionId, state: State) -> io::Result<()> {
        self.change(move |list| {
            if let Some(question) = list.iter_mut().find(|q| q.id == id && q.state.is_open()) {
                question.state = state;
            }
        })
        .await
    }

    pub(crate) async fn remove(&self, id: QuestionId) -> io::Result<()> {
        self.change(move |list| list.retain(|q| q.id != id)).await
    }

    /// The questions to send, after giving up on those that are too old or were meant for another
    /// relay.
    pub(crate) async fn open(&self) -> io::Result<Vec<Question>> {
        let (relay, now) = (self.relay.clone(), now());
        let mut list = self.list().await?;
        if list.iter().any(|q| q.why_give_up(&relay, now).is_some()) {
            list = self
                .change(move |list| {
                    for question in list.iter_mut() {
                        if let Some(why) = question.why_give_up(&relay, now) {
                            question.state = State::Failed(why.to_string());
                        }
                    }
                    list.clone()
                })
                .await?;
        }
        list.retain(|q| q.state.is_open());
        Ok(list)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn question(state: State) -> Question {
        Question {
            id: [0; 16],
            text: String::new(),
            asked_at: 0,
            state,
            relay: "a".to_string(),
        }
    }

    #[test]
    fn a_question_goes_only_to_its_own_relay_and_not_for_ever() {
        let day = 24 * 60 * 60;
        let why = |state, relay, now| question(state).why_give_up(relay, now);
        assert_eq!(why(State::Waiting, "a", 2 * day), None);
        assert_eq!(why(State::Waiting, "a", 4 * day), Some(NEVER_SENT));
        assert_eq!(why(State::Sent(3 * day), "a", 4 * day), None);
        assert_eq!(why(State::Sent(3 * day), "a", 5 * day), Some(NOT_FETCHED));
        assert_eq!(why(State::Waiting, "b", 0), Some(OTHER_RELAY));
        assert_eq!(why(State::Sent(0), "b", 0), Some(OTHER_RELAY));
        assert_eq!(why(State::Failed(String::new()), "b", 9 * day), None);
    }

    #[test]
    fn new_questions_push_out_only_finished_ones() {
        let mut list = vec![question(State::Failed(String::new())); MAX_KEPT - 1];
        list.push(question(State::Waiting));
        make_room(&mut list);
        assert_eq!(list.len(), MAX_KEPT - 1);
        assert_eq!(list.last().unwrap().state, State::Waiting);
    }
}
