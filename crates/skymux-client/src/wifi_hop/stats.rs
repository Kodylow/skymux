//! Turns a run of pings into the few numbers that describe it.

use super::WifiHop;
use serde::{Deserialize, Serialize};

/// Longer than ordinary waiting for a turn on a busy channel.
const PAUSE_MS: f64 = 30.0;
/// Fewer than this say nothing about regularity.
const REGULAR_FROM: usize = 4;

/// A time in which nothing got through.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Pause {
    /// Since the first ping.
    pub at_ms: f64,
    pub lasts_ms: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HopStats {
    pub median_ms: f64,
    pub p95_ms: f64,
    pub lost_percent: f64,
    /// Share of the time spent in pauses.
    pub paused_percent: f64,
    pub pauses: Vec<Pause>,
    /// Set when pauses come like clockwork: the time from one to the next.
    pub regular_every_ms: Option<f64>,
}

/// The value that `share` of `sorted` are below.
pub(super) fn quantile(sorted: &[f64], share: f64) -> f64 {
    let last = sorted.len().saturating_sub(1);
    sorted
        .get((last as f64 * share).round() as usize)
        .copied()
        .unwrap_or(0.0)
}

impl WifiHop {
    pub fn stats(&self) -> HopStats {
        let mut rtts: Vec<f64> = self.answers.iter().filter_map(|a| a.rtt_ms).collect();
        rtts.sort_by(f64::total_cmp);
        let median_ms = quantile(&rtts, 0.5);
        let sent = self.answers.len().max(1) as f64;
        let lasted = self.answers.last().map_or(0.0, |a| a.sent_ms).max(1.0);
        let pauses = self.pauses(median_ms);
        let paused = pauses.iter().fold(0.0, |sum, p| sum + p.lasts_ms);
        HopStats {
            median_ms,
            p95_ms: quantile(&rtts, 0.95),
            lost_percent: 100.0 * (sent - rtts.len() as f64) / sent,
            paused_percent: (100.0 * paused / lasted).min(100.0),
            regular_every_ms: regular(&pauses),
            pauses,
        }
    }

    /// Pings sent during a pause wait for its end and arrive together, so the first of them waited
    /// longest and shows how long the pause was.
    fn pauses(&self, usual_ms: f64) -> Vec<Pause> {
        let mut found: Vec<Pause> = Vec::new();
        for answer in &self.answers {
            let Some(rtt) = answer.rtt_ms else { continue };
            let over = found.last().map_or(f64::MIN, |p| p.at_ms + p.lasts_ms);
            if answer.sent_ms >= over && rtt - usual_ms >= PAUSE_MS {
                found.push(Pause {
                    at_ms: answer.sent_ms,
                    lasts_ms: rtt - usual_ms,
                });
            }
        }
        found
    }
}

fn regular(pauses: &[Pause]) -> Option<f64> {
    if pauses.len() < REGULAR_FROM {
        return None;
    }
    let mut gaps: Vec<f64> = pauses.windows(2).map(|p| p[1].at_ms - p[0].at_ms).collect();
    gaps.sort_by(f64::total_cmp);
    let middle = quantile(&gaps, 0.5);
    let alike = gaps
        .iter()
        .filter(|gap| (*gap - middle).abs() < middle * 0.15);
    // A single one may have been missed or hidden in between.
    (alike.count() * 4 >= gaps.len() * 3).then_some(middle)
}

#[cfg(test)]
mod tests {
    use super::super::Answer;
    use super::*;

    /// Pings every 20 ms for 3 s, answered in 2 ms except during the pauses.
    fn hop(pauses: &[(f64, f64)]) -> WifiHop {
        let answers = (0..150).map(|i| {
            let sent_ms = f64::from(i) * 20.0;
            let ends = pauses
                .iter()
                .find(|(at, lasts)| (*at..at + lasts).contains(&sent_ms))
                .map_or(sent_ms, |(at, lasts)| at + lasts);
            Answer {
                sent_ms,
                rtt_ms: Some(ends - sent_ms + 2.0),
            }
        });
        WifiHop {
            router: [192, 0, 2, 1].into(),
            answers: answers.collect(),
        }
    }

    #[test]
    fn a_quiet_hop_has_no_pauses() {
        let stats = hop(&[]).stats();
        assert_eq!((stats.median_ms, stats.pauses.len()), (2.0, 0));
        assert_eq!(stats.lost_percent, 0.0);
    }

    #[test]
    fn a_radio_that_leaves_like_clockwork_is_told_from_one_that_does_not() {
        let every = |ms: f64| (0..5).map(|i| (100.0 + ms * f64::from(i), 70.0)).collect();
        let clockwork: Vec<_> = every(520.0);
        let stats = hop(&clockwork).stats();
        assert_eq!(stats.pauses.len(), 5);
        assert!((stats.regular_every_ms.unwrap() - 520.0).abs() < 1.0);
        let stats = hop(&[(100.0, 70.0), (300.0, 90.0), (1200.0, 60.0), (2700.0, 80.0)]).stats();
        assert_eq!((stats.pauses.len(), stats.regular_every_ms), (4, None));
    }
}
