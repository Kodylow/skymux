//! Questions that someone asked, and the answers that came back. They are in one file beside the
//! saved pages, so a question outlives a lost connection and a restart.

use crate::saved::{now, SavedPages};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use skymux_proto::ask::Answer;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use tokio::sync::watch;

const FILE: &str = "questions.json";
const MAX_KEPT: usize = 50;
/// A question that found no connection for this long is no longer sent.
const WANTED_FOR: u64 = 3 * 24 * 60 * 60;
const NEVER_SENT: &str = "There was no connection for three days, so SkyMux stopped trying.";

/// Protects the file from two changes at once in this process.
static CHANGING: Mutex<()> = Mutex::new(());

pub(crate) type QuestionId = [u8; 16];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum State {
    Waiting,
    /// The relay has it and works on it, with or without a connection.
    Sent,
    Answered(Answer),
    /// Holds a sentence for the reader.
    Failed(String),
}

impl State {
    pub(crate) fn is_open(&self) -> bool {
        matches!(self, Self::Waiting | Self::Sent)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Question {
    pub(crate) id: QuestionId,
    pub(crate) text: String,
    /// In seconds since 1970.
    pub(crate) asked_at: u64,
    pub(crate) state: State,
}

/// The file, and news about it.
#[derive(Clone)]
pub(crate) struct Questions {
    saved: SavedPages,
    changes: Arc<watch::Sender<u64>>,
}

impl Questions {
    pub(crate) fn new(saved: SavedPages) -> Self {
        Self {
            saved,
            changes: Arc::default(),
        }
    }

    /// Whether the local page may show all of them.
    pub(crate) fn are_listed(&self) -> bool {
        self.saved.is_listed()
    }

    /// Hears of every change from now on.
    pub(crate) fn changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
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
        let changed = self.on_disk(|questions| {
            let _changing = CHANGING.lock().unwrap_or_else(PoisonError::into_inner);
            let mut list = questions.read();
            let result = change(&mut list);
            let file = serde_json::to_vec(&list)?;
            questions.saved.replace(&questions.path(), &file)?;
            Ok(result)
        });
        let result = changed.await?;
        self.changes.send_modify(|n| *n = n.wrapping_add(1));
        Ok(result)
    }

    pub(crate) async fn add(&self, text: String) -> io::Result<QuestionId> {
        let mut id = [0; 16];
        if SystemRandom::new().fill(&mut id).is_err() {
            return Err(io::Error::other("no random numbers available"));
        }
        self.change(move |list| {
            let question = Question {
                id,
                text,
                asked_at: now(),
                state: State::Waiting,
            };
            list.insert(0, question);
            list.truncate(MAX_KEPT);
            id
        })
        .await
    }

    /// Note what became of a question. Does nothing if someone removed it meanwhile.
    pub(crate) async fn set(&self, id: QuestionId, state: State) -> io::Result<()> {
        self.change(move |list| {
            if let Some(question) = list.iter_mut().find(|q| q.id == id) {
                question.state = state;
            }
        })
        .await
    }

    pub(crate) async fn remove(&self, id: QuestionId) -> io::Result<()> {
        self.change(move |list| list.retain(|q| q.id != id)).await
    }

    /// The questions to send, after giving up on those that waited too long.
    pub(crate) async fn open(&self) -> io::Result<Vec<Question>> {
        let is_late = |q: &Question| {
            q.state == State::Waiting && now().saturating_sub(q.asked_at) > WANTED_FOR
        };
        if self.list().await?.iter().any(is_late) {
            self.change(move |list| {
                for question in list.iter_mut().filter(|q| is_late(q)) {
                    question.state = State::Failed(NEVER_SENT.to_string());
                }
            })
            .await?;
        }
        let mut list = self.list().await?;
        list.retain(|q| q.state.is_open());
        Ok(list)
    }
}
