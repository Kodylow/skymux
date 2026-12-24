//! Numbers of the sender that can change while it runs, and how far they may move.
//!
//! A relay learns from many devices which values work best, and sends them out. So they can arrive
//! from outside: whatever they are, SkyMux still works, only slower. That is why every value has
//! limits here, and a set with anything else in it is refused as a whole.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

/// One number of the sender. The names are part of what devices and relays exchange.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Setting {
    /// How much of what the link holds large transfers may have on the way, at least and at most.
    /// More than 1 finds out when the link gets faster, and keeps it busy while some carriers wait
    /// for a lost packet. It goes down while every piece of a round waited in a queue, and up again
    /// when one did not.
    MinGain,
    MaxGain,
    /// Where that starts.
    FirstGain,
    /// How far it goes up after a round without a queue.
    GainStep,
    /// What it is multiplied by after a round that waited.
    GainCut,
    /// The same for the first round of each epoch. It empties the queue, so that the lowest round
    /// trip is that of the link and not of the link plus our own queue.
    DrainGain,
    /// How much more pages may have on the way than large transfers.
    PageShare,
    /// How much longer than the lowest round trip a round may take before it counts as time in a
    /// queue, as a part of that round trip.
    QueueSlack,
}

/// The values a setting may take.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Limits {
    pub lowest: f64,
    pub usual: f64,
    pub highest: f64,
}

impl Setting {
    pub const ALL: [Self; 8] = [
        Self::MinGain,
        Self::MaxGain,
        Self::FirstGain,
        Self::GainStep,
        Self::GainCut,
        Self::DrainGain,
        Self::PageShare,
        Self::QueueSlack,
    ];

    pub const fn limits(self) -> Limits {
        let (lowest, usual, highest) = match self {
            Self::MinGain => (0.8, 1.0, 1.25),
            Self::MaxGain => (1.25, 1.75, 3.0),
            Self::FirstGain => (1.0, 1.25, 2.0),
            Self::GainStep => (0.05, 0.25, 0.5),
            Self::GainCut => (0.7, 0.85, 0.95),
            Self::DrainGain => (0.5, 0.75, 1.0),
            Self::PageShare => (1.0, 1.25, 2.0),
            Self::QueueSlack => (0.05, 0.125, 0.4),
        };
        Limits {
            lowest,
            usual,
            highest,
        }
    }
}

/// The settings that differ from the usual ones. Every value is within its limits.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "BTreeMap<Setting, f64>", into = "BTreeMap<Setting, f64>")]
pub struct Changes(BTreeMap<Setting, f64>);

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OutOfLimits(Setting, f64);

impl fmt::Display for OutOfLimits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?} may not be {}", self.0, self.1)
    }
}

impl std::error::Error for OutOfLimits {}

impl Changes {
    pub fn get(&self, setting: Setting) -> f64 {
        let usual = setting.limits().usual;
        self.0.get(&setting).copied().unwrap_or(usual)
    }

    /// These changes and one more.
    pub fn with(&self, setting: Setting, value: f64) -> Result<Self, OutOfLimits> {
        let mut changes = self.0.clone();
        changes.insert(setting, value);
        Self::try_from(changes)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (Setting, f64)> + '_ {
        self.0.iter().map(|(setting, value)| (*setting, *value))
    }
}

impl TryFrom<BTreeMap<Setting, f64>> for Changes {
    type Error = OutOfLimits;

    fn try_from(mut changes: BTreeMap<Setting, f64>) -> Result<Self, OutOfLimits> {
        for (&setting, &value) in &changes {
            let limits = setting.limits();
            // Also refuses values that are not numbers.
            if !(limits.lowest..=limits.highest).contains(&value) {
                return Err(OutOfLimits(setting, value));
            }
        }
        changes.retain(|setting, value| *value != setting.limits().usual);
        Ok(Self(changes))
    }
}

impl From<Changes> for BTreeMap<Setting, f64> {
    fn from(changes: Changes) -> Self {
        changes.0
    }
}

/// A value for every setting, for code that asks often.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tuning([f64; Setting::ALL.len()]);

impl Tuning {
    pub(crate) fn get(&self, setting: Setting) -> f64 {
        self.0[setting as usize]
    }
}

impl Default for Tuning {
    fn default() -> Self {
        Self(Setting::ALL.map(|setting| setting.limits().usual))
    }
}

impl From<&Changes> for Tuning {
    fn from(changes: &Changes) -> Self {
        Self(Setting::ALL.map(|setting| changes.get(setting)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_setting_is_listed_in_order_with_sensible_limits() {
        for (i, setting) in Setting::ALL.into_iter().enumerate() {
            assert_eq!(setting as usize, i);
            let limits = setting.limits();
            assert!(limits.lowest < limits.usual && limits.usual < limits.highest);
        }
        let highest = |s: Setting| s.limits().highest;
        assert!(highest(Setting::MinGain) <= Setting::MaxGain.limits().lowest);
    }

    #[test]
    fn a_set_with_anything_wrong_in_it_is_refused() {
        let parse = serde_json::from_str::<Changes>;
        let good = parse(r#"{"max_gain":2.0,"min_gain":1.0}"#).unwrap();
        assert_eq!(good.get(Setting::MaxGain), 2.0);
        assert_eq!(good.iter().count(), 1, "usual values are left out");
        assert_eq!(serde_json::to_string(&good).unwrap(), r#"{"max_gain":2.0}"#);
        for bad in [
            r#"{"max_gain":100.0}"#,
            r#"{"max_gain":-1.0}"#,
            r#"{"max_gain":null}"#,
            r#"{"max_gain":2.0,"run":"sh"}"#,
        ] {
            assert!(parse(bad).is_err(), "accepted {bad}");
        }
        assert!(good.with(Setting::GainCut, f64::NAN).is_err());
    }
}
