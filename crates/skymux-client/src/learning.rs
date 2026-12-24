//! Makes SkyMux better for everyone, by comparing settings on the networks people use.
//!
//! The relay sends a [`Lesson`]: settings that worked best on other devices, and settings worth a
//! try. Every device uses the first kind. Only if its owner agreed to share does it also try the
//! second kind: it takes turns between the old and the new settings while the owner browses as
//! usual, and tells the relay which ones opened pages sooner, and by how much. Nothing extra is
//! downloaded for it.

use anyhow::{anyhow, Context, Result};
use ring::digest::{digest, SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use skymux_core::{CarrierPool, PoolConfig, Tally};
use skymux_net::{open_signed, AuthorKey};
use skymux_proto::checkup::Checkup;
use skymux_proto::learning::{
    Lesson, Note, Reach, Speed, Trial, TrialResult, LESSON_PURPOSE, MAX_GAIN, MAX_LESSON_LEN,
};
use skymux_proto::tuning::Changes;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;
use tracing::{debug, info, warn};

/// How long turns take.
#[derive(Debug, Clone, Copy)]
pub struct Pace {
    /// Not counted at the start of a turn, because what is on the way still follows the old
    /// settings.
    pub settle: Duration,
    /// Shortest turn after that.
    pub turn: Duration,
    /// Answers that a turn needs to mean something.
    pub answers: u32,
    /// A turn that isn't over by then is given up.
    pub longest_turn: Duration,
    /// Between one comparison and the next.
    pub rest: Duration,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            settle: Duration::from_secs(3),
            turn: Duration::from_secs(40),
            answers: 12,
            longest_turn: Duration::from_secs(5 * 60),
            rest: Duration::from_secs(3 * 60),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct LearningConfig {
    /// Where the newest lesson is kept, so that the next start has it at once.
    pub file: Option<PathBuf>,
    /// The owner of this device agreed to try settings and share how they did.
    pub share: bool,
    pub pace: Pace,
}

/// The furthest into the future a lesson may stay good. Its author is believed that long.
const LONGEST_GOOD: Duration = Duration::from_secs(60 * 24 * 60 * 60);
/// How often to look for the first measured round trip on a new connection.
const POLL: Duration = Duration::from_millis(250);

fn unix_now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.unwrap_or_default().as_secs()
}

/// A lesson with a valid signature.
struct Known {
    author: AuthorKey,
    lesson: Lesson,
}

impl Known {
    fn open(signed: &[u8], now: u64) -> Result<Self> {
        if signed.len() > MAX_LESSON_LEN {
            return Err(anyhow!("it is too long"));
        }
        let (author, json) =
            open_signed(signed, LESSON_PURPOSE).context("its signature is wrong")?;
        let lesson: Lesson = serde_json::from_slice(json)?;
        if lesson.good_until <= now {
            return Err(anyhow!("it is too old"));
        }
        if lesson.good_until > now + LONGEST_GOOD.as_secs() {
            return Err(anyhow!("it would be good for too long"));
        }
        Ok(Self { author, lesson })
    }

    /// Whether to believe `newer` instead. The first author stays the only one until their last
    /// lesson has run out, and an old lesson can't be sent again.
    fn gives_way_to(&self, newer: &Self, now: u64) -> Result<()> {
        if self.lesson.good_until <= now {
            return Ok(());
        }
        if newer.author != self.author {
            return Err(anyhow!("someone else signed it"));
        }
        if newer.lesson.number <= self.lesson.number {
            return Err(anyhow!("it is not newer"));
        }
        Ok(())
    }
}

/// Writes a file that only this user can read, because it says which relay and pass they use.
fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(contents)
}

/// Most checkups that wait for the relay. Older ones make room.
const MAX_WAITING: usize = 5;

/// Where checkups wait, one per line, until this device is connected to its relay.
fn waiting(lesson_file: &Path) -> PathBuf {
    lesson_file.with_file_name("checkups")
}

/// Keeps `checkup` for the relay. Call it only if this device's owner agreed to share.
pub fn share_checkup(lesson_file: &Path, checkup: &Checkup) -> Result<()> {
    let path = waiting(lesson_file);
    let before = std::fs::read_to_string(&path).unwrap_or_default();
    let new = serde_json::to_string(&Note::Checkup(*checkup))?;
    let mut lines: Vec<&str> = before.lines().chain([new.as_str()]).collect();
    lines.drain(..lines.len().saturating_sub(MAX_WAITING));
    path.parent().map_or(Ok(()), std::fs::create_dir_all)?;
    write_private(&path, lines.join("\n").as_bytes())
        .with_context(|| format!("can't write {}", path.display()))
}

/// Forgets the checkups that wait, for when the owner no longer wants to share.
pub fn forget_checkups(lesson_file: &Path) {
    let _ = std::fs::remove_file(waiting(lesson_file));
}

/// The checkups that wait. They are gone from the file afterwards, so none is sent twice.
fn take_checkups(lesson_file: &Path) -> Vec<Vec<u8>> {
    let path = waiting(lesson_file);
    let Ok(lines) = std::fs::read(&path) else {
        return Vec::new();
    };
    if std::fs::remove_file(&path).is_err() {
        return Vec::new();
    }
    let lines = lines.split(|byte| *byte == b'\n').take(MAX_WAITING);
    let notes = lines.filter(|line| matches!(Note::parse(line), Some(Note::Checkup(_))));
    notes.map(<[u8]>::to_vec).collect()
}

/// The lesson of one relay, in memory and on disk.
struct Notebook {
    file: Option<PathBuf>,
    /// The relay and pass it belongs to. Pairing again starts over, with whatever key the relay
    /// has then.
    relay: [u8; 32],
    known: Option<Known>,
}

impl Notebook {
    fn open(file: Option<PathBuf>, config: &PoolConfig) -> Self {
        let token = config.auth_token.as_deref().unwrap_or_default();
        let id = digest(
            &SHA256,
            format!("{}\0{token}", config.relay_addr).as_bytes(),
        );
        let relay: [u8; 32] = id.as_ref().try_into().expect("SHA-256 has 32 bytes");
        let saved = file.as_ref().and_then(|file| std::fs::read(file).ok());
        // What waits for another relay is none of this one's business.
        if let (Some(file), Some(saved)) = (&file, &saved) {
            if !saved.starts_with(&relay) {
                forget_checkups(file);
            }
        }
        let known = saved
            .as_deref()
            .and_then(|saved| saved.strip_prefix(&relay))
            .and_then(|signed| Known::open(signed, unix_now()).ok());
        Self { file, relay, known }
    }

    fn take_in(&mut self, signed: &[u8]) -> Result<()> {
        let now = unix_now();
        let newer = Known::open(signed, now)?;
        if let Some(known) = &self.known {
            known.gives_way_to(&newer, now)?;
        }
        self.known = Some(newer);
        if let Some(file) = &self.file {
            // Half a file has a wrong signature, so it counts as none.
            let written = file.parent().map_or(Ok(()), std::fs::create_dir_all);
            let contents = [&self.relay, signed].concat();
            if let Err(error) = written.and_then(|()| write_private(file, &contents)) {
                warn!(%error, "cannot keep what the relay has learned");
            }
        }
        Ok(())
    }

    fn lesson(&self) -> Option<&Lesson> {
        let lesson = &self.known.as_ref()?.lesson;
        (lesson.good_until > unix_now()).then_some(lesson)
    }

    fn best(&self, reach: Reach) -> Changes {
        let best = self.lesson().and_then(|lesson| lesson.best.get(&reach));
        best.cloned().unwrap_or_default()
    }

    /// What to try now, if chance has it.
    fn trial(&self, reach: Reach) -> Option<Trial> {
        let fitting = self.lesson()?.trials.iter().filter(|t| t.reach == reach);
        let mut fitting: Vec<_> = fitting.collect();
        while !fitting.is_empty() {
            let at = (random()? * fitting.len() as f64) as usize;
            let trial = fitting.swap_remove(at);
            if random()? < trial.share {
                return Some(trial.clone());
            }
        }
        None
    }
}

/// Evenly from 0 to 1, without 1.
fn random() -> Option<f64> {
    let mut bytes = [0; 4];
    SystemRandom::new().fill(&mut bytes).ok()?;
    Some(f64::from(u32::from_be_bytes(bytes)) / (f64::from(u32::MAX) + 1.0))
}

/// Uses what the relay learns, and helps it learn while `share` says so. Never returns.
pub(crate) async fn keep_improving(
    pool: Arc<CarrierPool>,
    config: LearningConfig,
    mut share: watch::Receiver<bool>,
) {
    let mut lessons = pool.lessons();
    let mut network = pool.network_changes();
    let mut notebook = Notebook::open(config.file, pool.config());
    let mut in_use = Changes::default();
    let pace = config.pace;
    loop {
        let signed = lessons.borrow_and_update().clone();
        if !signed.is_empty() {
            match notebook.take_in(&signed) {
                Ok(()) => debug!("the relay sent a new lesson"),
                Err(error) => debug!(%error, "ignoring what the relay sent"),
            }
        }
        network.borrow_and_update();
        let sharing = *share.borrow_and_update();
        if let Some(file) = notebook.file.as_deref().filter(|_| !sharing) {
            forget_checkups(file);
        }

        let work = async {
            let reach = reach(&pool).await;
            if let Some(file) = notebook.file.as_deref().filter(|_| sharing) {
                take_checkups(file)
                    .into_iter()
                    .for_each(|note| pool.send_note(note));
            }
            let best = notebook.best(reach);
            if best != in_use {
                info!(?reach, ?best, "using better settings");
                pool.tune(best.clone());
                in_use = best.clone();
            }
            if let Some(trial) = notebook.trial(reach).filter(|_| sharing) {
                let turns = Turns {
                    pool: &pool,
                    pace: &pace,
                    afterwards: &best,
                };
                if let Some(result) = turns.compare(&trial).await {
                    debug!(?result, "tried other settings");
                    let note = serde_json::to_vec(&Note::Trial(result));
                    pool.send_note(note.expect("numbers and names are valid JSON"));
                }
            }
            tokio::time::sleep(pace.rest).await;
        };
        // A lesson that arrives in the middle of a comparison can wait. The rest can't.
        tokio::select! {
            () = work => {}
            _ = network.changed() => {}
            _ = share.changed() => {}
            _ = lessons.changed(), if notebook.known.is_none() => {}
        }
    }
}

/// Waits until it is known how far away the relay is.
async fn reach(pool: &CarrierPool) -> Reach {
    loop {
        pool.connected().await;
        if let Some(round_trip) = pool.round_trip() {
            return Reach::of(round_trip);
        }
        tokio::time::sleep(POLL).await;
    }
}

struct Turns<'a> {
    pool: &'a CarrierPool,
    pace: &'a Pace,
    afterwards: &'a Changes,
}

/// Ends the count and goes back to the best settings, also when a comparison is dropped halfway.
impl Drop for Turns<'_> {
    fn drop(&mut self) {
        self.pool.stop_tally();
        self.pool.tune(self.afterwards.clone());
    }
}

impl Turns<'_> {
    /// Takes one turn with each side of `trial`, in random order. `None` if either says nothing.
    async fn compare(&self, trial: &Trial) -> Option<TrialResult> {
        // Start only once the device is in use.
        self.pool.start_tally(Instant::now());
        self.pool.next_answer().await;
        let old_first = random()? < 0.5;
        let (first, second) = if old_first {
            (&trial.old, &trial.new)
        } else {
            (&trial.new, &trial.old)
        };
        let first = self.turn(first).await?;
        let second = self.turn(second).await?;
        let (old, new) = if old_first {
            (first, second)
        } else {
            (second, first)
        };
        let speed_known = old.speed().is_some() && new.speed().is_some();
        let old_time = old.page_time(speed_known)?.as_secs_f64();
        let new_time = new.page_time(speed_known)?.as_secs_f64();
        let gain = (old_time / new_time).ln().clamp(-MAX_GAIN, MAX_GAIN);
        Some(TrialResult {
            trial: trial.id,
            gain: (gain * 100.0).round() / 100.0,
            speed: Speed::of(old.speed()),
        })
    }

    async fn turn(&self, settings: &Changes) -> Option<Tally> {
        self.pool.tune(settings.clone());
        let begins = Instant::now() + self.pace.settle;
        self.pool.start_tally(begins);
        tokio::time::sleep(self.pace.settle + self.pace.turn).await;
        loop {
            // A call changes how everything else is sent, and a second network carries a part.
            if self.pool.in_call() || self.pool.uses_extra_network() {
                return None;
            }
            let tally = self.pool.tally()?;
            if tally.answers() >= self.pace.answers {
                return Some(tally);
            }
            let left = self.pace.longest_turn.checked_sub(begins.elapsed())?;
            // Whether or not anything was answered, look at what waits.
            let _ = tokio::time::timeout(left, self.pool.next_answer()).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skymux_net::Signer;
    use skymux_proto::tuning::Setting;

    fn signed(by: &str, number: u64, good_for: u64) -> Vec<u8> {
        let best = Changes::default().with(Setting::MaxGain, 2.0).unwrap();
        let trial = Trial {
            id: 1,
            reach: Reach::Far,
            old: best.clone(),
            new: Changes::default(),
            share: 1.0,
        };
        let lesson = Lesson {
            number,
            good_until: unix_now() + good_for,
            best: [(Reach::Satellite, best)].into(),
            trials: vec![trial],
        };
        Signer::new(by.as_bytes(), LESSON_PURPOSE).sign(&serde_json::to_vec(&lesson).unwrap())
    }

    fn relay(token: &str) -> PoolConfig {
        let mut config = PoolConfig::default();
        config.auth_token = Some(token.to_string());
        config
    }

    #[test]
    fn only_newer_lessons_of_the_same_relay_are_believed() {
        let mut notes = Notebook::open(None, &relay("a"));
        assert!(notes.take_in(b"nonsense").is_err());
        assert!(notes.take_in(&signed("relay", 1, 0)).is_err(), "too old");
        assert!(notes.take_in(&signed("relay", 1, 1 << 30)).is_err());
        notes.take_in(&signed("relay", 5, 1000)).unwrap();
        assert!(notes.take_in(&signed("relay", 5, 1000)).is_err());
        assert!(notes.take_in(&signed("stranger", 6, 1000)).is_err());
        notes.take_in(&signed("relay", 6, 1000)).unwrap();
        // Once its last lesson has run out, a relay may start over with another key.
        notes.known.as_mut().unwrap().lesson.good_until = 0;
        assert!(notes.best(Reach::Satellite).is_empty());
        notes.take_in(&signed("new key", 1, 1000)).unwrap();
    }

    #[test]
    fn checkups_wait_for_the_relay_and_leave_once() {
        let dir = std::env::temp_dir().join(format!("skymux-checkups-{}", std::process::id()));
        let lesson = dir.join("lesson");
        for secs in 0..7 {
            share_checkup(&lesson, &Checkup::new(None, None, f64::from(secs))).unwrap();
        }
        let sent = take_checkups(&lesson);
        assert_eq!(sent.len(), MAX_WAITING);
        let newest = Note::Checkup(Checkup::new(None, None, 6.0));
        assert_eq!(Note::parse(sent.last().unwrap()), Some(newest));
        assert!(take_checkups(&lesson).is_empty());

        // Whatever else is in the file stays on this device.
        std::fs::write(waiting(&lesson), "example.com\n").unwrap();
        assert!(take_checkups(&lesson).is_empty());
        share_checkup(&lesson, &Checkup::new(None, None, 1.0)).unwrap();
        forget_checkups(&lesson);
        assert!(take_checkups(&lesson).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_lesson_is_kept_for_the_relay_it_came_from() {
        let dir = std::env::temp_dir().join(format!("skymux-learning-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = Some(dir.join("lesson"));
        let mut notes = Notebook::open(file.clone(), &relay("a"));
        notes.take_in(&signed("relay", 5, 1000)).unwrap();

        let again = Notebook::open(file.clone(), &relay("a"));
        assert!(!again.best(Reach::Satellite).is_empty());
        assert!(again.best(Reach::Near).is_empty());
        assert_eq!(again.trial(Reach::Far).unwrap().id, 1);
        assert!(again.trial(Reach::Near).is_none());
        let checkup = Checkup::new(None, None, 1.0);
        share_checkup(&dir.join("lesson"), &checkup).unwrap();
        Notebook::open(file.clone(), &relay("a"));
        assert!(waiting(&dir.join("lesson")).exists());
        assert!(Notebook::open(file, &relay("b")).known.is_none());
        assert!(!waiting(&dir.join("lesson")).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
