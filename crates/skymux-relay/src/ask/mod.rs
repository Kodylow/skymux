//! Answers questions: an AI model searches the web here on the ground, and only its answer crosses
//! the satellite. The messages are in `skymux_proto::ask`.
//!
//! Each question is worked on by a task of its own, which does not care whether the device is still
//! there. The reply waits for the device, in memory only.

mod provider;
#[cfg(test)]
mod tests;

use crate::config::AnswersConfig;
use crate::edge::OriginFetcher;
use crate::owner::Owner;
use crate::session::RelayStream;
use bytes::Bytes;
use skymux_proto::ask::{AskReply, AskRequest, ASKED, KEPT_FOR, MAX_QUESTION_BYTES};
use skymux_proto::Frame;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{watch, Notify, Semaphore};

/// Questions to work on at once. Others wait for their turn.
const PARALLEL: usize = 8;
/// One person can hold only so many of those places. The holder of the relay's own token can take all.
const PARALLEL_PER_PERSON: usize = 2;
const DEADLINE: Duration = Duration::from_secs(4 * 60);
/// A copy of a question can still be on its way when the device says that it is done. For this long it
/// is not taken for a new one, which would cost money again.
const REMEMBERED_FOR: Duration = Duration::from_secs(60);
const DAY: u64 = 24 * 60 * 60;
/// How much of a day's questions one person can ask: a quarter.
const SHARE: u32 = 4;

const TOO_MANY: &str = "The SkyMux server has answered as many questions as it may today. \
    Ask again tomorrow.";
const TOO_MANY_OF_YOURS: &str = "You have asked as many questions as one person may in a day. \
    Ask again tomorrow.";
const FORGOTTEN: &str = "This device has the answer already, or no longer wants one.";
const TOO_LATE: &str = "Finding an answer took too long. Try a simpler question.";

type AskId = [u8; 16];

struct Job {
    person: String,
    reply: watch::Receiver<Option<AskReply>>,
    forgotten: Arc<Notify>,
    /// The places of this person, shared by all of their jobs.
    places: Arc<Semaphore>,
}

/// How many questions were asked since midnight, in UTC.
#[derive(Default)]
struct Today {
    day: u64,
    all: u32,
    /// Those of people who have a limit.
    by_person: HashMap<String, u32>,
}

impl Today {
    /// Count one more question, or say why it is one too many. Each costs money, so it counts even
    /// if no answer comes of it.
    fn count(
        &mut self,
        day: u64,
        person: &str,
        limited: bool,
        per_day: u32,
    ) -> Result<(), &'static str> {
        if self.day != day {
            *self = Self {
                day,
                ..Self::default()
            };
        }
        if self.all >= per_day {
            return Err(TOO_MANY);
        }
        if limited {
            let asked = self.by_person.entry(person.to_string()).or_default();
            if *asked >= per_day.div_ceil(SHARE) {
                return Err(TOO_MANY_OF_YOURS);
            }
            *asked += 1;
        }
        self.all += 1;
        Ok(())
    }
}

/// The questions that are being worked on, and the replies that wait to be fetched. The limits for
/// a day also bound how many there are.
#[derive(Default)]
struct Desk {
    jobs: HashMap<AskId, Job>,
    today: Today,
}

impl Desk {
    fn places_of(&self, person: &str, limited: bool) -> Arc<Semaphore> {
        let theirs = self.jobs.values().find(|job| job.person == person);
        let most = if limited {
            PARALLEL_PER_PERSON
        } else {
            PARALLEL
        };
        theirs.map_or_else(|| Arc::new(Semaphore::new(most)), |job| job.places.clone())
    }
}

/// One for the whole relay, because a client may come back on any carrier.
static DESK: LazyLock<Mutex<Desk>> = LazyLock::new(Mutex::default);
static SLOTS: Semaphore = Semaphore::const_new(PARALLEL);

fn desk() -> MutexGuard<'static, Desk> {
    DESK.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.unwrap_or_default().as_secs()
}

fn failed(reason: &str) -> AskReply {
    AskReply::Failed(reason.to_string())
}

/// Find the reply to a question that was asked before, or start working on a new one.
fn ask(
    request: AskRequest,
    config: AnswersConfig,
    origin: OriginFetcher,
    owner: &Owner,
) -> Result<watch::Receiver<Option<AskReply>>, AskReply> {
    let id = request.ask_id;
    // A sister relay passes on connections, not questions.
    let person = owner
        .person()
        .ok_or_else(|| failed("Ask your own SkyMux server."))?;
    let mut desk = desk();
    if let Some(job) = desk.jobs.get(&id) {
        return if job.person == person {
            Ok(job.reply.clone())
        } else {
            Err(failed("Someone else asked that question."))
        };
    }
    let question = request.question.trim().to_string();
    if question.is_empty() || question.len() > MAX_QUESTION_BYTES {
        return Err(failed("That question is empty or too long."));
    }
    // Whoever holds the relay's own token can open any number of sessions, and is trusted.
    let limited = !matches!(owner, Owner::Session(_));
    desk.today
        .count(now() / DAY, &person, limited, config.per_day)
        .map_err(failed)?;
    let (done, reply) = watch::channel(None);
    let forgotten = Arc::new(Notify::new());
    let places = desk.places_of(&person, limited);
    let job = Job {
        person,
        places: places.clone(),
        reply: reply.clone(),
        forgotten: forgotten.clone(),
    };
    desk.jobs.insert(id, job);
    drop(desk);
    tokio::spawn(async move {
        let work = async {
            // These fail only for a closed semaphore, and nobody closes them.
            let place = places.acquire().await;
            let slot = SLOTS.acquire().await;
            let answer = provider::answer(&question, now(), &config, &origin);
            let answer = tokio::time::timeout(DEADLINE, answer).await;
            let reply = match answer {
                Ok(Ok(answer)) => AskReply::Answer(answer),
                Ok(Err(reason)) => AskReply::Failed(reason),
                Err(_) => failed(TOO_LATE),
            };
            drop((slot, place));
            done.send_replace(Some(reply));
            tokio::time::sleep(KEPT_FOR).await;
        };
        tokio::select! {
            () = work => {}
            () = forgotten.notified() => {}
        }
        done.send_replace(Some(failed(FORGOTTEN)));
        tokio::time::sleep(REMEMBERED_FOR).await;
        self::desk().jobs.remove(&id);
    });
    Ok(reply)
}

/// The device has the reply to this question, or no longer wants one.
fn forget(id: &AskId, owner: &Owner) {
    if let Some(job) = desk().jobs.get(id) {
        if owner.person().as_ref() == Some(&job.person) {
            job.forgotten.notify_one();
        }
    }
}

/// Answers a question that arrived in a frame.
pub(crate) async fn serve(
    stream: Arc<RelayStream>,
    request: AskRequest,
    origin: OriginFetcher,
    owner: Owner,
) {
    let out = &stream.send;
    out.mark_as_page();
    let sent = async {
        if request.forget {
            forget(&request.ask_id, &owner);
            return Ok(());
        }
        out.write(Bytes::from_static(&[ASKED]))?;
        let reply = match origin.config.answers.clone() {
            None => AskReply::TurnedOff,
            Some(config) => match ask(request, config, origin, &owner) {
                Err(reply) => reply,
                Ok(mut reply) => {
                    let reply = reply.wait_for(Option::is_some).await?;
                    reply.clone().unwrap_or(AskReply::TurnedOff)
                }
            },
        };
        out.ready().await;
        out.write(serde_json::to_vec(&reply)?.into())
    };
    if sent.await.is_ok() {
        out.finish();
        out.finished().await;
    } else {
        stream.control(Frame::rst(stream.id));
    }
}
