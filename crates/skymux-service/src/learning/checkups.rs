//! Adds up what people's checks found: what slows the internet down, how much, and which fix helps.
//! It shows where SkyMux still fails people, which is where work on it pays off next.

use serde::{Deserialize, Serialize};
use skymux_proto::checkup::{Cause, Checkup, Fix};
use std::collections::{BTreeMap, HashMap};

/// The same finding of the same person counts again after this long, in seconds.
const COUNTS_AGAIN: u64 = 30 * 24 * 60 * 60;
/// Findings of one person that count in a day.
const A_DAY: usize = 3;
const DAY: u64 = 24 * 60 * 60;
/// A page has to open in less than this part of the time before a fix counts as helping. The app
/// tells people the same.
const HELPED: f64 = 0.8;

type Finding = (Option<Cause>, Option<Fix>);

/// All checks with the same worst cause and the same fix.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Sum {
    slowest: Option<Cause>,
    tried: Option<Fix>,
    checks: u32,
    helped: u32,
    /// Seconds to open the test page, added up.
    without: f64,
    with: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Checkups {
    sums: Vec<Sum>,
    /// What counted from each person, and when. Never stored.
    #[serde(skip)]
    heard: HashMap<String, Vec<(Finding, u64)>>,
}

impl Checkups {
    /// Returns whether it counts.
    pub(super) fn add(&mut self, person: &str, checkup: &Checkup, now: u64) -> bool {
        let finding = (checkup.slowest, checkup.tried);
        let heard = self.heard.entry(person.to_string()).or_default();
        heard.retain(|(_, at)| now < at + COUNTS_AGAIN);
        let today = heard.iter().filter(|(_, at)| now < at + DAY).count();
        if today >= A_DAY || heard.iter().any(|(old, _)| *old == finding) {
            return false;
        }
        heard.push((finding, now));
        let at = self
            .sums
            .iter()
            .position(|sum| (sum.slowest, sum.tried) == finding);
        let at = at.unwrap_or_else(|| {
            self.sums.push(Sum {
                slowest: checkup.slowest,
                tried: checkup.tried,
                checks: 0,
                helped: 0,
                without: 0.0,
                with: 0.0,
            });
            self.sums.len() - 1
        });
        let sum = &mut self.sums[at];
        // Without a fix, people go on waiting as long as before.
        let with = checkup.with.unwrap_or(checkup.without);
        sum.checks += 1;
        sum.helped += u32::from(with < checkup.without * HELPED);
        sum.without += checkup.without;
        sum.with += with;
        true
    }

    /// Forgets people whose findings may all count again.
    pub(super) fn forget_old(&mut self, now: u64) {
        self.heard
            .retain(|_, heard| heard.iter().any(|(_, at)| now < at + COUNTS_AGAIN));
    }

    /// Worst first: the cause that people still lose most time to, whatever SkyMux tried.
    pub(super) fn report(&self) -> serde_json::Value {
        let mut causes: BTreeMap<Option<Cause>, Vec<&Sum>> = BTreeMap::new();
        for sum in &self.sums {
            causes.entry(sum.slowest).or_default().push(sum);
        }
        let mut causes: Vec<_> = causes.into_iter().collect();
        let still = |sums: &[&Sum]| sums.iter().map(|sum| sum.with).sum::<f64>();
        // Fine connections come last, however many there are.
        causes.sort_by(|(x, a), (y, b)| {
            let by_time = still(b).total_cmp(&still(a));
            x.is_none().cmp(&y.is_none()).then(by_time)
        });
        let average = |sum: f64, n: u32| (sum / f64::from(n.max(1)) * 10.0).round() / 10.0;
        causes
            .into_iter()
            .map(|(slowest, sums)| {
                let tried: Vec<_> = sums
                    .iter()
                    .map(|sum| {
                        serde_json::json!({
                            "fix": sum.tried,
                            "checks": sum.checks,
                            "helped": sum.helped,
                            "page_seconds_without": average(sum.without, sum.checks),
                            "page_seconds_with": average(sum.with, sum.checks),
                        })
                    })
                    .collect();
                serde_json::json!({
                    "slowest": slowest,
                    "checks": sums.iter().map(|sum| sum.checks).sum::<u32>(),
                    "seconds_still_waited": still(&sums).round(),
                    "tried": tried,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_person_counts_once_and_the_worst_cause_comes_first() {
        let mut checkups = Checkups::default();
        let boost = |with| Checkup::new(Some(Cause::LineLoss), Some((Fix::TurnOnBoost, with)), 6.0);
        for _ in 0..100 {
            checkups.add("one person", &boost(20.0), 0);
        }
        checkups.add("another", &boost(3.0), 0);
        let slow_line = Checkup::new(Some(Cause::SlowLine), None, 9.0);
        for person in ["one person", "another", "a third"] {
            checkups.add(person, &slow_line, 0);
        }
        for person in 0..100 {
            let fine = Checkup::new(None, None, 1.0);
            checkups.add(&format!("happy person {person}"), &fine, 0);
        }
        // Survives a restart, but who it was doesn't.
        let stored = serde_json::to_string(&checkups).unwrap();
        assert!(!stored.contains("person"), "{stored}");
        let checkups: Checkups = serde_json::from_str(&stored).unwrap();
        let expected = serde_json::json!([
            {"slowest": "slow_line", "checks": 3, "seconds_still_waited": 27.0, "tried": [
                {"fix": null, "checks": 3, "helped": 0,
                 "page_seconds_without": 9.0, "page_seconds_with": 9.0}]},
            {"slowest": "line_loss", "checks": 2, "seconds_still_waited": 23.0, "tried": [
                {"fix": "turn_on_boost", "checks": 2, "helped": 1,
                 "page_seconds_without": 6.0, "page_seconds_with": 11.5}]},
            {"slowest": null, "checks": 100, "seconds_still_waited": 100.0, "tried": [
                {"fix": null, "checks": 100, "helped": 0,
                 "page_seconds_without": 1.0, "page_seconds_with": 1.0}]},
        ]);
        assert_eq!(checkups.report(), expected);
    }

    #[test]
    fn a_month_later_it_counts_again() {
        let mut checkups = Checkups::default();
        let fine = Checkup::new(None, None, 1.0);
        for now in [0, COUNTS_AGAIN - 1, COUNTS_AGAIN] {
            checkups.add("someone", &fine, now);
        }
        assert_eq!(checkups.report()[0]["checks"], 2);
        checkups.forget_old(COUNTS_AGAIN + 1);
        assert_eq!(checkups.heard.len(), 1);
        checkups.forget_old(COUNTS_AGAIN * 2);
        assert!(checkups.heard.is_empty());
    }

    #[test]
    fn one_person_has_a_few_findings_a_day() {
        let mut checkups = Checkups::default();
        let causes = [
            Cause::Wifi,
            Cause::SlowLine,
            Cause::LineLoss,
            Cause::FarLink,
        ];
        let counted =
            causes.map(|c| checkups.add("someone", &Checkup::new(Some(c), None, 20.0), 0));
        assert_eq!(counted, [true, true, true, false]);
        assert!(checkups.add("someone", &Checkup::new(None, None, 1.0), DAY));
    }
}
