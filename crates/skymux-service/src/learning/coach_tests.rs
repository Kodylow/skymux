use super::*;

const NOW: u64 = 1_800_000_000;

/// The same numbers in every run.
fn dice(seed: u64) -> impl FnMut() -> f64 {
    let mut state = seed;
    move || {
        // SplitMix64.
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// Sends results of the trial that `pick` finds, one from each of many people, until it is over.
/// Results differ by up to 0.4 either way.
fn run(coach: &mut Coach, dice: Dice<'_>, gain: f64, pick: impl Fn(&Lesson) -> Trial) -> Event {
    let rules = Rules::default();
    let trial = pick(&coach.lesson(&rules, NOW, 1000)).id;
    let before = coach.events().count();
    for person in 0..10_000 {
        let person = person / rules.per_say;
        let gain = gain + (dice() - 0.5) * 0.8;
        let speed = Speed::Unknown;
        let note = Note::Trial(TrialResult { trial, gain, speed });
        coach.learn(&person.to_string(), &note, &rules, NOW, dice);
        if coach.events().count() > before {
            return coach.events().last().unwrap().clone();
        }
    }
    panic!("no decision");
}

fn trying(lesson: &Lesson) -> Trial {
    let fits = |t: &&Trial| t.reach == Reach::Satellite && t.share != Rules::default().check_share;
    lesson.trials.iter().find(fits).unwrap().clone()
}

fn check(lesson: &Lesson) -> Trial {
    let fits = |t: &&Trial| t.reach == Reach::Satellite && t.share == Rules::default().check_share;
    lesson.trials.iter().find(fits).unwrap().clone()
}

#[test]
fn a_gain_is_kept_and_taken_back_if_it_turns_into_harm() {
    let mut dice = dice(1);
    let mut coach = Coach::default();
    coach.plan(&mut dice);
    assert!(coach.best(Reach::Satellite).is_empty());

    let event = run(&mut coach, &mut dice, -0.1, trying);
    assert_eq!(event.decision, Decision::Dropped);
    assert!(coach.best(Reach::Satellite).is_empty());

    let event = run(&mut coach, &mut dice, 0.15, trying);
    assert_eq!(event.decision, Decision::Kept);
    let lesson = coach.lesson(&Rules::default(), NOW, 1000);
    assert_eq!(lesson.best[&Reach::Satellite], event.new);
    assert_eq!(lesson.best.len(), 1, "other distances keep their own");
    assert_eq!(trying(&lesson).old, event.new);
    assert!(check(&lesson).old.is_empty());

    assert_eq!(
        run(&mut coach, &mut dice, 0.15, check).decision,
        Decision::Checked
    );
    assert_eq!(coach.best(Reach::Satellite), event.new);
    assert_eq!(
        run(&mut coach, &mut dice, -0.15, check).decision,
        Decision::TakenBack
    );
    let lesson = coach.lesson(&Rules::default(), NOW, 1000);
    assert!(lesson.best.is_empty());
    assert!(trying(&lesson).old.is_empty());
}

/// Whether a change ends up as the best for everyone. Liars speak first and say `lie` for ever,
/// the others tell the truth, more or less.
fn is_kept(seed: u64, gain: f64, liars: u32, lie: f64) -> bool {
    let mut dice = dice(seed);
    let mut coach = Coach::default();
    coach.plan(&mut dice);
    let rules = Rules::default();
    let trial = trying(&coach.lesson(&rules, NOW, 1000)).id;
    for round in 0..200 {
        for person in 0..40 {
            for _ in 0..rules.per_say {
                let honest = gain + (dice() - 0.5) * 0.8;
                let gain = if person < liars { lie } else { honest };
                let speed = Speed::Unknown;
                let note = Note::Trial(TrialResult { trial, gain, speed });
                coach.learn(&person.to_string(), &note, &rules, NOW, &mut dice);
                if let Some(event) = coach.events().last() {
                    assert!(event.people >= rules.people, "round {round}");
                    return event.decision == Decision::Kept;
                }
            }
        }
    }
    false
}

#[test]
fn a_few_liars_cannot_push_a_bad_change_through_or_stop_a_good_one() {
    let kept = |gain, liars, lie| (0..100).filter(|s| is_kept(*s, gain, liars, lie)).count();
    assert_eq!(kept(-0.1, 3, 1.0), 0);
    assert!(kept(-0.05, 3, 1.0) <= 5);
    assert!(kept(0.15, 3, -1.0) >= 90);
}

#[test]
fn one_person_has_one_say_until_others_had_theirs() {
    let mut dice = dice(2);
    let mut coach = Coach::default();
    coach.plan(&mut dice);
    let rules = Rules::default();
    let trial = trying(&coach.lesson(&rules, NOW, 1000)).id;
    let mut send = |person: usize| {
        let (gain, speed) = (-1.0, Speed::Unknown);
        let note = Note::Trial(TrialResult { trial, gain, speed });
        coach.learn(&person.to_string(), &note, &rules, NOW, &mut dice);
        coach.events().count()
    };
    for _ in 0..1000 {
        assert_eq!(send(0), 0);
    }
    for person in 1..rules.people - 1 {
        for _ in 0..rules.per_say {
            assert_eq!(send(person), 0, "too few people, even to drop it");
        }
    }
    for _ in 1..rules.per_say {
        assert_eq!(send(rules.people - 1), 0);
    }
    assert_eq!(send(rules.people - 1), 1);
}

#[test]
fn it_starts_small_and_survives_being_stored() {
    let mut dice = dice(3);
    let mut coach = Coach::default();
    coach.plan(&mut dice);
    let rules = Rules::default();
    let first = coach.lesson(&rules, NOW, 1000);
    assert!(first.trials.iter().all(|t| t.share == rules.first_share));
    let trial = trying(&first).id;
    let mut told = 0;
    for person in 0..rules.first_comparisons {
        let note = Note::Trial(TrialResult {
            trial,
            gain: 0.03,
            speed: Speed::Unknown,
        });
        told += u32::from(coach.learn(&person.to_string(), &note, &rules, NOW, &mut dice));
    }
    assert_eq!(told, 1, "devices hear that more of them may join");

    let stored = serde_json::to_string(&coach).unwrap();
    assert!(!stored.contains("\"39\""), "who took part is not stored");
    let mut coach: Coach = serde_json::from_str(&stored).unwrap();
    let second = coach.lesson(&rules, NOW, 1000);
    assert!(second.number > first.number);
    assert!(second
        .trials
        .iter()
        .any(|t| t.id == trial && t.share == 1.0));
}
