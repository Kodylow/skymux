//! Sends questions to the relay as soon as there is a connection, and fetches the answers. The relay
//! works on them while the connection is gone.

use crate::proxy::express::ExpressRoute;
use crate::questions::{QuestionId, Questions, State};
use crate::saved::now;
use bytes::Buf;
use skymux_core::StreamEvent;
use skymux_proto::ask::{AskReply, AskRequest, ASKED};
use std::collections::HashMap;
use std::time::Duration;
use tokio::task::{AbortHandle, JoinSet};

/// Longer than the relay works on one question. After this, ask for the reply again.
const SILENCE: Duration = Duration::from_secs(5 * 60);
/// An answer takes a few KB. The relay does not decide how much memory this device spends on one.
const MAX_REPLY_BYTES: usize = 256 * 1024;
const FIRST_RETRY: Duration = Duration::from_secs(1);
const LAST_RETRY: Duration = Duration::from_secs(30);
const LOOK_AGAIN: Duration = Duration::from_secs(60 * 60);

const TURNED_OFF: &str = "Answers are off on this SkyMux server. Whoever runs it can turn them on.";
const TOO_OLD: &str = "This SkyMux server is too old to answer questions.";
const SEALED: &str = "This SkyMux server is sealed, and can't answer questions yet.";
const DAMAGED: &str = "The answer arrived damaged. Ask again.";

/// One try to get the reply to a question. `None` if the connection broke first, or if the question
/// is not open any more.
async fn fetch(route: &ExpressRoute, questions: &Questions, id: QuestionId) -> Option<State> {
    route.connected().await;
    // Looked up only now: the device may have slept for days, and the question can be too old.
    let open = questions.open().await.ok()?;
    let question = open.into_iter().find(|q| q.id == id)?;
    let request = AskRequest {
        ask_id: id,
        question: question.text,
        forget: false,
    };
    let request = serde_json::to_vec(&request).ok()?;
    let Some(mut stream) = route.tell_relay(request).await.ok()? else {
        return Some(State::Failed(SEALED.to_string()));
    };
    let mut kind = None;
    let mut reply = Vec::new();
    loop {
        match tokio::time::timeout(SILENCE, stream.recv()).await.ok()?? {
            StreamEvent::Data(mut chunk) if !chunk.is_empty() => {
                if kind.is_none() {
                    kind = Some(chunk.get_u8());
                    if kind == Some(ASKED) && question.state == State::Waiting {
                        questions.set(id, State::Sent(now())).await.ok()?;
                    }
                }
                if reply.len() + chunk.len() > MAX_REPLY_BYTES {
                    return Some(State::Failed(DAMAGED.to_string()));
                }
                reply.extend_from_slice(&chunk);
            }
            StreamEvent::Fin => break,
            StreamEvent::Data(_) => {}
            _ => return None,
        }
    }
    Some(match (kind?, serde_json::from_slice(&reply)) {
        (ASKED, Ok(AskReply::Answer(answer))) => State::Answered(answer),
        (ASKED, Ok(AskReply::Failed(reason))) => State::Failed(reason),
        (ASKED, Ok(AskReply::TurnedOff)) => State::Failed(TURNED_OFF.to_string()),
        (ASKED, Err(_)) => State::Failed(DAMAGED.to_string()),
        _ => State::Failed(TOO_OLD.to_string()),
    })
}

/// Tell the relay that nobody needs its reply any more. It forgets by itself after a day.
async fn forget(route: &ExpressRoute, id: QuestionId) {
    let request = AskRequest {
        ask_id: id,
        question: String::new(),
        forget: true,
    };
    let Ok(request) = serde_json::to_vec(&request) else {
        return;
    };
    route.connected().await;
    if let Ok(Some(mut stream)) = route.tell_relay(request).await {
        // Nothing follows but the end.
        stream.recv().await;
    }
}

async fn get_answer(route: ExpressRoute, questions: Questions, id: QuestionId) {
    let mut wait = FIRST_RETRY;
    let state = loop {
        if let Some(state) = fetch(&route, &questions, id).await {
            break state;
        }
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(LAST_RETRY);
    };
    if let Err(e) = questions.set(id, state).await {
        tracing::debug!(error = %e, "an answer could not be stored");
    }
}

/// Never returns.
pub(crate) async fn keep_asking(questions: Questions, route: ExpressRoute) {
    let mut changes = Questions::changes();
    let mut asking: HashMap<QuestionId, AbortHandle> = HashMap::new();
    let mut tasks = JoinSet::new();
    loop {
        changes.borrow_and_update();
        match questions.open().await {
            Ok(open) => {
                asking.retain(|id, task| {
                    if open.iter().any(|q| q.id == *id) {
                        return !task.is_finished();
                    }
                    // Its answer is stored, or someone removed it.
                    task.abort();
                    let (route, id) = (route.clone(), *id);
                    tasks.spawn(async move { forget(&route, id).await });
                    false
                });
                for question in open {
                    asking.entry(question.id).or_insert_with(|| {
                        tasks.spawn(get_answer(route.clone(), questions.clone(), question.id))
                    });
                }
            }
            Err(e) => tracing::debug!(error = %e, "cannot read the questions"),
        }
        while tasks.try_join_next().is_some() {}
        // Looks again now and then, to give up on old questions.
        let _ = tokio::time::timeout(LOOK_AGAIN, changes.changed()).await;
    }
}
