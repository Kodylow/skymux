//! Compares verdicts with the faults that were put in.

use crate::cases::Case;
use serde::{Deserialize, Serialize};
use skymux_client::doctor::{judge, Cause, Evidence, Treatment};
use std::collections::BTreeMap;

#[derive(Serialize, Deserialize)]
pub struct Run {
    pub case: Case,
    pub evidence: Evidence,
    /// What was tried, for runs with `--fix`.
    pub treatment: Option<Treatment>,
}

#[derive(Default)]
struct Tally {
    right: usize,
    all: usize,
}

impl Tally {
    fn count(&mut self, right: bool) {
        self.all += 1;
        self.right += usize::from(right);
    }
}

impl std::fmt::Display for Tally {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let percent = 100.0 * self.right as f64 / self.all.max(1) as f64;
        write!(f, "{:>4} of {:<4} {percent:5.1}%", self.right, self.all)
    }
}

pub fn score(runs: &[Run], show_wrong: bool) {
    let mut exact: BTreeMap<usize, Tally> = BTreeMap::new();
    let mut first: BTreeMap<usize, Tally> = BTreeMap::new();
    let mut found: BTreeMap<String, Tally> = BTreeMap::new();
    let mut invented: BTreeMap<String, usize> = BTreeMap::new();
    for Run { case, evidence, .. } in runs {
        let verdict = judge(evidence);
        let named: Vec<Cause> = verdict.findings.iter().map(|f| f.cause).collect();
        let is_true = |c: &Cause| case.causes.contains(c) || case.also_true.contains(c);
        let faults = case.causes.len();
        let all_found = case.causes.iter().all(|c| named.contains(c));
        let is_exact = all_found && named.iter().all(is_true);
        exact.entry(faults).or_default().count(is_exact);
        first
            .entry(faults)
            .or_default()
            .count(named.first().map_or(faults == 0, is_true));
        for cause in &case.causes {
            let name = format!("{cause:?}");
            found.entry(name).or_default().count(named.contains(cause));
        }
        for cause in named.iter().filter(|c| !is_true(c)) {
            *invented.entry(format!("{cause:?}")).or_default() += 1;
        }
        if show_wrong && !is_exact {
            println!(
                "seed {} {}: put in {:?}, named {:?}",
                case.seed,
                case.base,
                case.causes,
                verdict
                    .findings
                    .iter()
                    .map(|f| (f.cause, f.page_seconds))
                    .collect::<Vec<_>>()
            );
        }
    }
    for (title, table) in [("exactly right", &exact), ("first cause right", &first)] {
        println!("{title}:");
        for (faults, tally) in table {
            println!("  {faults} faults           {tally}");
        }
        let all = table.values().fold(Tally::default(), |sum, t| Tally {
            right: sum.right + t.right,
            all: sum.all + t.all,
        });
        println!("  all                {all}");
    }
    println!("each fault found, and named when it wasn't there:");
    let names: std::collections::BTreeSet<_> = found.keys().chain(invented.keys()).collect();
    for name in names {
        let tally = found.get(name).map(ToString::to_string).unwrap_or_default();
        println!(
            "  {name:<18} {tally:<20} {:>3}",
            invented.get(name).unwrap_or(&0)
        );
    }
    fixes(runs);
}

/// How test pages opened without and with the fix that was tried.
fn fixes(runs: &[Run]) {
    let mut by_fix: BTreeMap<String, Vec<(f64, f64)>> = BTreeMap::new();
    for treatment in runs.iter().filter_map(|r| r.treatment) {
        if let (Some(fix), Some(with)) = (treatment.tried, treatment.page.with) {
            by_fix
                .entry(format!("{fix:?}"))
                .or_default()
                .push((treatment.page.without, with));
        }
    }
    for (fix, pages) in by_fix {
        let middle = |mut all: Vec<f64>| {
            all.sort_by(f64::total_cmp);
            all[all.len() / 2]
        };
        println!(
            "{fix} in {} homes: pages {:.2} s without, {:.2} s with it, {:.2} times as fast in the middle home; at least 20% faster in {}, slower in {}",
            pages.len(),
            middle(pages.iter().map(|p| p.0).collect()),
            middle(pages.iter().map(|p| p.1).collect()),
            middle(pages.iter().map(|p| p.0 / p.1.max(0.01)).collect()),
            pages.iter().filter(|p| p.1 < p.0 * 0.8).count(),
            pages.iter().filter(|p| p.1 > p.0 * 1.25).count(),
        );
    }
}
