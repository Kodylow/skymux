//! Questions: a device sends one, the relay has an AI model search the web for it on the ground, and
//! a few KB of answer come back.
//!
//! The client opens a stream with an `ExpressReq` frame that holds an [`AskRequest`] in place of a
//! page request. The relay sends [`ASKED`] at once, and an [`AskReply`] in JSON when it has one. It
//! works on while the device is away, and keeps the reply. A client that lost its stream asks again
//! with the same `ask_id`, which costs nothing. Once it has stored the reply, it tells the relay to
//! forget it.

use serde::{Deserialize, Serialize};
use std::time::Duration;

/// First byte of the answer to an [`AskRequest`]: the relay has the question.
pub const ASKED: u8 = 3;
pub const MAX_QUESTION_BYTES: usize = 1000;
/// How long the relay keeps a reply that nobody has fetched.
pub const KEPT_FOR: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AskRequest {
    /// Random, so that nobody else can ask for the reply.
    pub ask_id: [u8; 16],
    pub question: String,
    /// The client has the reply, or no longer wants it. There is no answer to this.
    pub forget: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AskReply {
    Answer(Answer),
    /// Holds a sentence for the reader.
    Failed(String),
    /// Whoever runs the relay has not set up answers.
    TurnedOff,
}

/// Plain text that a model wrote, and the pages it is based on. Strangers write those pages, so
/// nothing in here may be used as HTML or as an instruction.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    pub parts: Vec<AnswerPart>,
    pub sources: Vec<Source>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnswerPart {
    pub text: String,
    /// Which of the [`Answer::sources`] say so, counted from 0.
    pub sources: Vec<usize>,
}

/// A page that the search found. The model cannot make one up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub url: String,
    pub title: String,
    /// The page's own words.
    pub quote: String,
}
