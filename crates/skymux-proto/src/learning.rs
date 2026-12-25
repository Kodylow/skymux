//! What devices and their relay tell each other so that SkyMux gets better for everyone.
//!
//! The relay suggests a trial: other settings for one kind of network. A device whose owner agreed
//! to share takes turns between today's settings and the new ones on the network it is on, and
//! sends back how the two compared, as a [`Note`]. What works goes out to every device in the next
//! [`Lesson`].
//!
//! A note is made of numbers and names from fixed lists. There is no field that could hold a
//! website, a Wi-Fi name, an address or a place. A lesson is made of settings within their
//! [limits](crate::tuning::Limits), so it can't make a device do anything new.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::checkup::Checkup;
use crate::tuning::Changes;

/// What the signature of a [`Lesson`] is for.
pub const LESSON_PURPOSE: &str = "skymux-lesson";
/// Longest note and lesson that anyone reads.
pub const MAX_NOTE_LEN: usize = 1024;
pub const MAX_LESSON_LEN: usize = 32 * 1024;
/// How far a [`TrialResult::gain`] can go either way.
pub const MAX_GAIN: f64 = 1.0;

/// How far away the relay is. Each distance has settings of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reach {
    /// Below 50 ms.
    Near,
    /// Below 200 ms: another continent, mobile data, or low satellites.
    Regional,
    /// Below 450 ms.
    Far,
    /// Satellites high above.
    Satellite,
}

impl Reach {
    pub const ALL: [Self; 4] = [Self::Near, Self::Regional, Self::Far, Self::Satellite];

    pub fn of(round_trip: Duration) -> Self {
        match round_trip.as_millis() {
            0..50 => Self::Near,
            50..200 => Self::Regional,
            200..450 => Self::Far,
            _ => Self::Satellite,
        }
    }
}

/// How fast large transfers were, roughly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Speed {
    /// There were none.
    Unknown,
    #[serde(rename = "under_2_mbps")]
    Under2Mbps,
    #[serde(rename = "under_10_mbps")]
    Under10Mbps,
    #[serde(rename = "under_50_mbps")]
    Under50Mbps,
    #[serde(rename = "over_50_mbps")]
    Over50Mbps,
}

impl Speed {
    pub fn of(bytes_per_sec: Option<f64>) -> Self {
        match bytes_per_sec.map(|rate| rate * 8.0 / 1e6) {
            None => Self::Unknown,
            Some(mbps) if mbps < 2.0 => Self::Under2Mbps,
            Some(mbps) if mbps < 10.0 => Self::Under10Mbps,
            Some(mbps) if mbps < 50.0 => Self::Under50Mbps,
            Some(_) => Self::Over50Mbps,
        }
    }
}

/// Two sets of settings to compare.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trial {
    pub id: u32,
    pub reach: Reach,
    pub old: Changes,
    pub new: Changes,
    /// How many of the devices that take part should try it, from 0 to 1.
    pub share: f64,
}

/// What a relay has learned.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lesson {
    /// Higher than that of every lesson before.
    pub number: u64,
    /// Seconds since 1970. After that a device goes back to its own settings.
    pub good_until: u64,
    /// Settings that beat the usual ones.
    pub best: BTreeMap<Reach, Changes>,
    pub trials: Vec<Trial>,
}

/// How one trial went on one device.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrialResult {
    pub trial: u32,
    /// How much sooner a page would open with the new settings, as the natural logarithm of old
    /// time over new. 0.1 means about 10% sooner. Within [`MAX_GAIN`] either way.
    pub gain: f64,
    pub speed: Speed,
}

/// Something a device found out.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Note {
    Trial(TrialResult),
    /// What a check of the connection found, and whether a fix helped.
    Checkup(Checkup),
}

impl Note {
    /// `None` for anything but a note that a device could have made.
    pub fn parse(json: &[u8]) -> Option<Self> {
        if json.len() > MAX_NOTE_LEN {
            return None;
        }
        let note = serde_json::from_slice(json).ok()?;
        match &note {
            Self::Trial(result) => (-MAX_GAIN..=MAX_GAIN).contains(&result.gain),
            Self::Checkup(checkup) => checkup.is_possible(),
        }
        .then_some(note)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checkup::{Cause, Fix};

    #[test]
    fn a_note_with_anything_else_in_it_is_refused() {
        let good = r#"{"trial":{"trial":7,"gain":0.12,"speed":"under_10_mbps"}}"#;
        let note = Note::Trial(TrialResult {
            trial: 7,
            gain: 0.12,
            speed: Speed::Under10Mbps,
        });
        assert_eq!(Note::parse(good.as_bytes()), Some(note));
        for bad in [
            good.replace("0.12", "7.5"),
            good.replace("0.12", "null"),
            good.replace("}}", r#","site":"example.com"}}"#),
            good.replace("under_10_mbps", "example.com"),
            format!("{good}{}", " ".repeat(MAX_NOTE_LEN)),
        ] {
            assert!(Note::parse(bad.as_bytes()).is_none(), "accepted {bad}");
        }
    }

    #[test]
    fn a_checkup_holds_only_known_names_and_page_times() {
        let good = r#"{"checkup":{"slowest":"line_loss","tried":"turn_on_boost","without":6.5,"with":3.0}}"#;
        let checkup = Checkup::new(Some(Cause::LineLoss), Some((Fix::TurnOnBoost, 3.1)), 6.4);
        assert_eq!(Note::parse(good.as_bytes()), Some(Note::Checkup(checkup)));
        for bad in [
            good.replace("line_loss", "example.com"),
            good.replace("6.5", "600"),
            good.replace("3.0", "null"),
            good.replace("}}", r#","wifi":"Home"}}"#),
        ] {
            assert!(Note::parse(bad.as_bytes()).is_none(), "accepted {bad}");
        }
        assert_eq!(Checkup::new(None, None, 1e9).without, 20.0);
    }

    #[test]
    fn a_lesson_with_a_wild_setting_is_refused() {
        let lesson = |value: f64| {
            format!(
                r#"{{"number":1,"good_until":2,"best":{{"satellite":{{"max_gain":{value}}}}},"trials":[]}}"#
            )
        };
        assert!(serde_json::from_str::<Lesson>(&lesson(2.5)).is_ok());
        assert!(serde_json::from_str::<Lesson>(&lesson(250.0)).is_err());
    }
}
