//! Names what makes the Wi-Fi hop slow, and what each cause costs.

use super::stats::quantile;
use super::{HopStats, RadioInfo, RestCost};
use serde::{Deserialize, Serialize};

/// A good Wi-Fi hop answers this fast. Only what goes beyond it is a cost.
const GOOD_MEDIAN_MS: f64 = 3.0;
const GOOD_P95_MS: f64 = 8.0;
/// Below this the radios slow down and send most things twice.
const WEAK_DBM: i32 = -70;
const LAST_SLOW_BAND_MHZ: u32 = 2500;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WifiCauseKind {
    /// The device is far from the router, or something is in between.
    WeakSignal,
    /// Many devices take turns on the same channel.
    CrowdedChannel,
    /// Our own transfer fills a queue on this side of the internet link.
    WifiQueue,
    /// The radio dozes while an answer is on its way.
    RadioSleep,
    /// The radio leaves the channel, to look for other networks or for devices nearby.
    WifiPauses,
    /// The connection uses 2.4 GHz, which is slower and shared with more neighbours.
    SlowBand,
}

/// A likely cause. The costs of two causes can overlap, so they don't add up.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WifiCause {
    pub kind: WifiCauseKind,
    /// Added to an answer: usually, and to the slowest one in twenty.
    pub cost_ms: f64,
    pub cost_p95_ms: f64,
    pub lost_percent: f64,
}

/// Everything known about the hop. What was not measured stays `None`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Observed<'a> {
    pub quiet: Option<&'a HopStats>,
    /// During our own download or upload, whichever was worse.
    pub busy: Option<&'a HopStats>,
    pub rest: Option<&'a RestCost>,
    pub radio: RadioInfo,
}

/// The likely causes, dearest first. The caller decides which are worth mentioning.
pub fn causes(seen: &Observed) -> Vec<WifiCause> {
    let mut found = Vec::new();
    let weak = seen.radio.signal_dbm.is_some_and(|dbm| dbm < WEAK_DBM);
    let slow_band = seen
        .radio
        .frequency_mhz
        .is_some_and(|mhz| mhz < LAST_SLOW_BAND_MHZ);
    if let Some(quiet) = seen.quiet {
        let kind = if quiet.regular_every_ms.is_some() {
            WifiCauseKind::WifiPauses
        } else if weak {
            WifiCauseKind::WeakSignal
        } else if slow_band {
            WifiCauseKind::SlowBand
        } else {
            WifiCauseKind::CrowdedChannel
        };
        found.push(WifiCause {
            kind,
            cost_ms: beyond(quiet.median_ms, GOOD_MEDIAN_MS),
            cost_p95_ms: beyond(quiet.p95_ms, GOOD_P95_MS),
            lost_percent: quiet.lost_percent,
        });
        if let Some(busy) = seen.busy {
            found.push(WifiCause {
                kind: WifiCauseKind::WifiQueue,
                cost_ms: beyond(busy.median_ms, quiet.median_ms),
                cost_p95_ms: beyond(busy.p95_ms, quiet.p95_ms),
                lost_percent: beyond(busy.lost_percent, quiet.lost_percent),
            });
        }
    }
    if let Some(rest) = seen.rest {
        let (awake, rested) = (Spread::of(&rest.awake_ms), Spread::of(&rest.rested_ms));
        // Answers over a long link vary on their own. A difference that this explains is none.
        let noise = 2.0 * awake.error.hypot(rested.error);
        let real = rested.mean - awake.mean > noise;
        let cost = |rested, awake| if real { beyond(rested, awake) } else { 0.0 };
        found.push(WifiCause {
            kind: WifiCauseKind::RadioSleep,
            cost_ms: cost(rested.mean, awake.mean),
            cost_p95_ms: cost(rested.p95, awake.p95),
            lost_percent: 0.0,
        });
    }
    found.retain(|c| c.cost_ms > 0.0 || c.cost_p95_ms > 0.0 || c.lost_percent > 0.0);
    found.sort_by(|a, b| b.cost_ms.total_cmp(&a.cost_ms));
    found
}

fn beyond(value: f64, usual: f64) -> f64 {
    ((value - usual) * 10.0).round().max(0.0) / 10.0
}

struct Spread {
    mean: f64,
    p95: f64,
    /// Standard error of the mean.
    error: f64,
}

impl Spread {
    fn of(times: &[f64]) -> Self {
        let n = times.len().max(1) as f64;
        let mean = times.iter().sum::<f64>() / n;
        let variance = times.iter().map(|t| (t - mean).powi(2)).sum::<f64>() / (n - 1.0).max(1.0);
        let mut sorted = times.to_vec();
        sorted.sort_by(f64::total_cmp);
        Self {
            mean,
            p95: quantile(&sorted, 0.95),
            error: (variance / n).sqrt(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats(median_ms: f64, p95_ms: f64) -> HopStats {
        HopStats {
            median_ms,
            p95_ms,
            lost_percent: 0.0,
            paused_percent: 0.0,
            pauses: Vec::new(),
            regular_every_ms: None,
        }
    }

    fn kinds(seen: &Observed) -> Vec<WifiCauseKind> {
        causes(seen).iter().map(|c| c.kind).collect()
    }

    #[test]
    fn a_good_hop_has_no_causes() {
        let quiet = stats(2.0, 6.0);
        let seen = Observed {
            quiet: Some(&quiet),
            ..Observed::default()
        };
        assert_eq!(kinds(&seen), []);
    }

    #[test]
    fn a_slow_hop_is_blamed_on_what_the_radio_shows() {
        let quiet = stats(20.0, 90.0);
        let kind = |signal_dbm, frequency_mhz| {
            let radio = RadioInfo {
                signal_dbm: Some(signal_dbm),
                frequency_mhz: Some(frequency_mhz),
                link_mbps: None,
            };
            let quiet = Some(&quiet);
            kinds(&Observed {
                quiet,
                radio,
                ..Observed::default()
            })
        };
        assert_eq!(kind(-80, 5180), [WifiCauseKind::WeakSignal]);
        assert_eq!(kind(-50, 2437), [WifiCauseKind::SlowBand]);
        assert_eq!(kind(-50, 5180), [WifiCauseKind::CrowdedChannel]);
    }

    #[test]
    fn a_queue_shows_only_during_a_transfer() {
        let (quiet, busy) = (stats(2.0, 6.0), stats(150.0, 300.0));
        let found = causes(&Observed {
            quiet: Some(&quiet),
            busy: Some(&busy),
            ..Observed::default()
        });
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].kind, WifiCauseKind::WifiQueue);
        assert_eq!(found[0].cost_ms, 148.0);
    }

    #[test]
    fn a_sleeping_radio_counts_only_beyond_ordinary_variation() {
        let cost = |rested: &[f64]| {
            let rest = RestCost {
                awake_ms: vec![60.0, 62.0, 58.0, 61.0],
                rested_ms: rested.to_vec(),
            };
            causes(&Observed {
                rest: Some(&rest),
                ..Observed::default()
            })
        };
        assert!(cost(&[61.0, 59.0, 64.0, 60.0]).is_empty());
        let found = cost(&[100.0, 98.0, 105.0, 97.0]);
        assert_eq!(found[0].kind, WifiCauseKind::RadioSleep);
        assert!((found[0].cost_ms - 39.8).abs() < 0.1);
    }
}
