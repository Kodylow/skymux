//! Decides which settings to try next, and which to keep. Runs without anyone's help.
//!
//! For each distance to the relay there is a set of settings that has worked best so far. One
//! change to it is on trial at a time: first with a few devices, then with all that take part. It
//! becomes the best if it opens pages sooner and that is very unlikely to be luck. If the gain is
//! too small to matter, or it does harm, the next change gets its turn. Meanwhile some devices
//! compare the best settings with SkyMux's own, and if those turn out better, everyone goes back
//! to them.

use super::checkups::Checkups;
use super::evidence::Evidence;
use serde::{Deserialize, Serialize};
use skymux_proto::checkup::Checkup;
use skymux_proto::learning::{Lesson, Reach, Speed, Trial, TrialResult};
use skymux_proto::tuning::{Changes, Setting};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::Duration;

/// How sure to be, and how careful.
#[derive(Debug, Clone, Copy)]
pub struct Rules {
    /// Comparisons with a few devices before all of them join in.
    pub first_comparisons: u32,
    /// How many devices those are.
    pub first_share: f64,
    /// People who must have had a say before anything is decided.
    pub people: usize,
    /// Comparisons that make one say. Their average counts as one number.
    pub per_say: u32,
    /// Anyone's results that come sooner after the one before are ignored.
    pub between_results: Duration,
    /// How long devices have peace after a lesson.
    pub between_lessons: Duration,
    /// A change that has not proven itself by then is dropped.
    pub most_comparisons: u32,
    /// The odds against luck that make a change the best one.
    pub better_odds: f64,
    /// The odds against a gain worth having that end a trial.
    pub dull_odds: f64,
    /// The smallest gain worth having.
    pub worth: f64,
    /// Share of the devices that compare the best settings with SkyMux's own.
    pub check_share: f64,
    /// Comparisons after which such a check starts over, so that old ones don't hide a change.
    pub check_length: u32,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            first_comparisons: 40,
            first_share: 0.1,
            people: 20,
            per_say: 4,
            // An honest device needs longer.
            between_results: Duration::from_secs(4 * 60),
            between_lessons: Duration::from_secs(60 * 60),
            most_comparisons: 3000,
            better_odds: 100.0,
            dull_odds: 20.0,
            worth: 0.03,
            check_share: 0.25,
            check_length: 500,
        }
    }
}

/// Changes that did well in the lab. They get their turn first.
const SEEDS: [(Reach, &[(Setting, f64)]); 1] = [
    // 40 ms, 1% loss, 5 and 20 Mbps: pages about 12% sooner in three runs of `field_trial`.
    (Reach::Near, &[(Setting::PageShare, 2.0)]),
];
/// Every so many trials, change several settings at once: the best set may be out of reach in
/// single steps.
const LEAP_EVERY: u32 = 4;
/// How far one step goes towards the limit.
const STEP: f64 = 0.5;
/// Decisions kept for whoever wants to read them.
const MAX_EVENTS: usize = 200;
/// The largest gain or loss that a say can stand for. Real ones are smaller, so a larger one is
/// luck or a lie.
const MAX_SAY: f64 = 0.3;
/// Sets of settings remembered as tried.
const MAX_TRIED: usize = 200;

/// What one person said about a trial.
#[derive(Debug, Clone, Default)]
struct Voice {
    /// Comparisons since the last say, and their sum.
    comparisons: u32,
    sum: f64,
    says: u32,
}

/// A trial and what came of it so far.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Attempt {
    id: u32,
    old: Changes,
    new: Changes,
    comparisons: u32,
    sum: f64,
    better: Evidence,
    /// That the gain is not worth having.
    dull: Evidence,
    /// That the new side is worse.
    worse: Evidence,
    /// How many people had a say. After a restart nobody knows who they were, so it stays the same
    /// until more than that had one since.
    people: usize,
    /// Never stored.
    #[serde(skip)]
    voices: HashMap<String, Voice>,
}

impl Attempt {
    fn new(id: u32, old: Changes, new: Changes) -> Self {
        Self {
            id,
            old,
            new,
            comparisons: 0,
            sum: 0.0,
            better: Evidence::default(),
            dull: Evidence::default(),
            worse: Evidence::default(),
            people: 0,
            voices: HashMap::new(),
        }
    }

    /// Returns whether the result counts.
    fn add(&mut self, person: &str, gain: f64, rules: &Rules) -> bool {
        let heard = self.voices.values().filter(|v| v.says > 0).count();
        let says: u32 = self.voices.values().map(|v| v.says).sum();
        let voice = self.voices.entry(person.to_string()).or_default();
        // Nobody speaks more often than people do on average.
        if voice.says as usize * heard.max(rules.people) > says as usize {
            return false;
        }
        self.comparisons += 1;
        self.sum += gain;
        voice.comparisons += 1;
        voice.sum += gain;
        if voice.comparisons < rules.per_say {
            return true;
        }
        let say = (voice.sum / f64::from(voice.comparisons)).clamp(-MAX_SAY, MAX_SAY);
        *voice = Voice {
            says: voice.says + 1,
            ..Voice::default()
        };
        self.people = self.people.max(heard + usize::from(voice.says == 1));
        self.better.add(say / MAX_SAY);
        self.dull.add((rules.worth - say) / (MAX_SAY + rules.worth));
        self.worse.add(-say / MAX_SAY);
        true
    }

    fn mean(&self) -> f64 {
        self.sum / f64::from(self.comparisons.max(1))
    }

    fn trial(&self, reach: Reach, share: f64) -> Trial {
        Trial {
            id: self.id,
            reach,
            old: self.old.clone(),
            new: self.new.clone(),
            share,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    /// The new settings are the best now.
    Kept,
    /// They gained too little, or did harm.
    Dropped,
    /// SkyMux's own settings are better after all.
    TakenBack,
    /// The best settings were compared with SkyMux's own again, and stay.
    Checked,
}

/// Something that was decided, and on what grounds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    /// Seconds since 1970.
    pub at: u64,
    pub reach: Reach,
    pub decision: Decision,
    pub old: Changes,
    pub new: Changes,
    /// Average logarithm of old page time over new. Of settings that were kept, it is a little too
    /// high, because luck helped to choose them. The next check has the honest number.
    pub gain: f64,
    pub comparisons: u32,
    pub people: usize,
}

/// What is known for one distance to the relay.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Course {
    best: Changes,
    attempt: Option<Attempt>,
    /// The best settings against SkyMux's own.
    check: Option<Attempt>,
    tried: VecDeque<Changes>,
    /// The step that worked last, to go on in the same direction.
    last_step: Option<(Setting, f64)>,
}

/// Everything the relay has learned.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Coach {
    courses: BTreeMap<Reach, Course>,
    trials: u32,
    /// Number of the last lesson.
    lessons: u64,
    events: VecDeque<Event>,
    /// How many comparisons came from each kind of network.
    networks: BTreeMap<Reach, BTreeMap<Speed, u64>>,
    #[serde(default)]
    checkups: Checkups,
}

/// Evenly from 0 to 1, without 1.
pub type Dice<'a> = &'a mut dyn FnMut() -> f64;

impl Coach {
    /// Takes in a result. Returns whether that changed what devices should do.
    pub fn learn(
        &mut self,
        person: &str,
        result: &TrialResult,
        rules: &Rules,
        now: u64,
        dice: Dice<'_>,
    ) -> bool {
        let find =
            |attempt: &Option<Attempt>| attempt.as_ref().is_some_and(|a| a.id == result.trial);
        let course = self
            .courses
            .iter_mut()
            .find(|(_, c)| find(&c.attempt) || find(&c.check));
        let Some((&reach, course)) = course else {
            // That trial is over.
            return false;
        };
        let is_check = find(&course.check);
        let (counted, decided) = if is_check {
            course.add_to_check(person, result, rules)
        } else {
            course.add_to_attempt(person, result, rules)
        };
        if counted {
            let speeds = self.networks.entry(reach).or_default();
            *speeds.entry(result.speed).or_default() += 1;
        }
        let Some((decision, ended)) = decided else {
            let first = rules.first_comparisons;
            let attempt = course.attempt.as_ref();
            // All devices may join in now.
            return counted && !is_check && attempt.is_some_and(|a| a.comparisons == first);
        };
        self.events.push_back(Event {
            at: now,
            reach,
            decision,
            gain: (ended.mean() * 1000.0).round() / 1000.0,
            old: ended.old,
            new: ended.new,
            comparisons: ended.comparisons,
            people: ended.people,
        });
        if self.events.len() > MAX_EVENTS {
            self.events.pop_front();
        }
        self.plan(dice);
        true
    }

    /// Returns whether it counts.
    pub(super) fn add_checkup(&mut self, person: &str, checkup: &Checkup, now: u64) -> bool {
        self.checkups.add(person, checkup, now)
    }

    /// Forgets who took part in checks once that no longer matters.
    pub(super) fn forget_old(&mut self, now: u64) {
        self.checkups.forget_old(now);
    }

    /// Makes sure that something is on trial at every distance.
    pub fn plan(&mut self, dice: Dice<'_>) {
        for reach in Reach::ALL {
            let course = self.courses.entry(reach).or_default();
            if course.attempt.is_none() {
                self.trials += 1;
                let new = course.next(reach, self.trials, dice);
                let old = course.best.clone();
                course.attempt = Some(Attempt::new(self.trials, old, new));
            }
            if course.check.is_none() && !course.best.is_empty() {
                self.trials += 1;
                let (old, new) = (Changes::default(), course.best.clone());
                course.check = Some(Attempt::new(self.trials, old, new));
            }
        }
    }

    /// What to tell devices now.
    pub fn lesson(&mut self, rules: &Rules, now: u64, good_for: u64) -> Lesson {
        self.lessons = now.max(self.lessons + 1);
        let best = self.courses.iter().filter(|(_, c)| !c.best.is_empty());
        let mut trials = Vec::new();
        for (&reach, course) in &self.courses {
            if let Some(attempt) = &course.attempt {
                let few = attempt.comparisons < rules.first_comparisons;
                let share = if few { rules.first_share } else { 1.0 };
                trials.push(attempt.trial(reach, share));
            }
            if let Some(check) = &course.check {
                trials.push(check.trial(reach, rules.check_share));
            }
        }
        Lesson {
            number: self.lessons,
            good_until: now + good_for,
            best: best.map(|(reach, c)| (*reach, c.best.clone())).collect(),
            trials,
        }
    }

    pub fn best(&self, reach: Reach) -> Changes {
        self.courses
            .get(&reach)
            .map_or_else(Changes::default, |c| c.best.clone())
    }

    pub fn events(&self) -> impl Iterator<Item = &Event> {
        self.events.iter()
    }

    /// What an operator may want to know. Holds nothing about any person.
    pub fn report(&self) -> serde_json::Value {
        let running = |attempt: &Option<Attempt>| {
            attempt.as_ref().map(|a| {
                serde_json::json!({
                    "old": a.old,
                    "new": a.new,
                    "comparisons": a.comparisons,
                    "people": a.people,
                    "gain": (a.mean() * 1000.0).round() / 1000.0,
                })
            })
        };
        let courses: BTreeMap<Reach, _> = self
            .courses
            .iter()
            .map(|(reach, c)| {
                let course = serde_json::json!({
                    "best": c.best,
                    "trying": running(&c.attempt),
                    "against_own_settings": running(&c.check),
                });
                (*reach, course)
            })
            .collect();
        serde_json::json!({
            "settings": courses,
            "networks": self.networks,
            "checkups": self.checkups.report(),
            "decisions": self.events.iter().rev().collect::<Vec<_>>(),
        })
    }
}

type Decided = Option<(Decision, Attempt)>;

impl Course {
    fn add_to_attempt(
        &mut self,
        person: &str,
        result: &TrialResult,
        rules: &Rules,
    ) -> (bool, Decided) {
        let Some(attempt) = &mut self.attempt else {
            return (false, None);
        };
        if !attempt.add(person, result.gain, rules) {
            return (false, None);
        }
        if attempt.people < rules.people {
            return (true, None);
        }
        let decision = if attempt.better.odds() >= rules.better_odds {
            Decision::Kept
        } else if attempt.dull.odds() >= rules.dull_odds
            || attempt.comparisons >= rules.most_comparisons
        {
            Decision::Dropped
        } else {
            return (true, None);
        };
        let ended = self.attempt.take().expect("just used");
        self.remember(ended.new.clone());
        if decision == Decision::Kept {
            self.last_step = only_step(&ended.old, &ended.new);
            self.best = ended.new.clone();
            self.check = None;
        } else {
            self.last_step = None;
        }
        (true, Some((decision, ended)))
    }

    fn add_to_check(
        &mut self,
        person: &str,
        result: &TrialResult,
        rules: &Rules,
    ) -> (bool, Decided) {
        let Some(check) = &mut self.check else {
            return (false, None);
        };
        if !check.add(person, result.gain, rules) {
            return (false, None);
        }
        if check.people < rules.people {
            return (true, None);
        }
        let decision = if check.worse.odds() >= rules.better_odds {
            Decision::TakenBack
        } else if check.comparisons >= rules.check_length {
            Decision::Checked
        } else {
            return (true, None);
        };
        let ended = self.check.take().expect("just used");
        if decision == Decision::TakenBack {
            self.best = Changes::default();
            // It was compared with settings that nobody uses any more.
            self.attempt = None;
            self.last_step = None;
        }
        (true, Some((decision, ended)))
    }

    fn remember(&mut self, tried: Changes) {
        self.tried.push_back(tried);
        if self.tried.len() > MAX_TRIED {
            self.tried.pop_front();
        }
    }

    fn is_new(&self, changes: &Changes) -> bool {
        *changes != self.best && !self.tried.contains(changes)
    }

    /// The best settings with some of them moved.
    fn leap(&self, dice: Dice<'_>) -> Changes {
        let mut leap = self.best.clone();
        for setting in Setting::ALL {
            let roll = dice();
            if roll < 0.4 {
                let direction = if roll < 0.2 { 1.0 } else { -1.0 };
                leap = step(&leap, setting, direction).unwrap_or(leap);
            }
        }
        leap
    }

    /// What to try next.
    fn next(&self, reach: Reach, count: u32, dice: Dice<'_>) -> Changes {
        for (_, seed) in SEEDS.iter().filter(|(r, _)| *r == reach) {
            let seed = seed
                .iter()
                .try_fold(Changes::default(), |c, (s, v)| c.with(*s, *v));
            if let Some(seed) = seed.ok().filter(|seed| self.is_new(seed)) {
                return seed;
            }
        }
        if let Some((setting, up)) = self.last_step {
            let further = step(&self.best, setting, up);
            if let Some(further) = further.filter(|f| self.is_new(f)) {
                return further;
            }
        }
        if !count.is_multiple_of(LEAP_EVERY) {
            // Start anywhere, so that no setting always comes last.
            let start = (dice() * Setting::ALL.len() as f64) as usize;
            for i in 0..Setting::ALL.len() {
                let setting = Setting::ALL[(start + i) % Setting::ALL.len()];
                let first = if dice() < 0.5 { 1.0 } else { -1.0 };
                for direction in [first, -first] {
                    let near = step(&self.best, setting, direction);
                    if let Some(near) = near.filter(|n| self.is_new(n)) {
                        return near;
                    }
                }
            }
        }
        // Not one that was tried before, unless chance insists.
        let mut leap = self.leap(dice);
        for _ in 0..20 {
            if self.is_new(&leap) {
                break;
            }
            leap = self.leap(dice);
        }
        leap
    }
}

/// One setting moved towards its highest or lowest value. `None` if it is there already.
fn step(from: &Changes, setting: Setting, direction: f64) -> Option<Changes> {
    let limits = setting.limits();
    let now = from.get(setting);
    let end = if direction > 0.0 {
        limits.highest
    } else {
        limits.lowest
    };
    if (end - now).abs() < 0.05 * (limits.highest - limits.lowest) {
        return None;
    }
    let value = now + STEP * (end - now);
    from.with(setting, (value * 1000.0).round() / 1000.0).ok()
}

/// The setting that differs, and whether it went up, if there is only one.
fn only_step(old: &Changes, new: &Changes) -> Option<(Setting, f64)> {
    let mut moved = Setting::ALL
        .into_iter()
        .map(|setting| (setting, new.get(setting) - old.get(setting)))
        .filter(|(_, by)| *by != 0.0);
    let only = moved.next()?;
    moved.next().is_none().then_some((only.0, only.1.signum()))
}

#[cfg(test)]
#[path = "coach_tests.rs"]
mod tests;
