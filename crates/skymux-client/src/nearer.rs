//! Sites that are closer to this device than the relay is.
//!
//! Every request through the relay first travels to the relay. Where a site is closer than that, as on
//! most home Wi-Fi with a relay in another region, the relay can only make it slower. So SkyMux steps
//! aside there and connects directly.
//!
//! Whether a site is close is measured by opening a connection to it both ways at the same moment. A
//! page that is loading makes everything wait, so a time means nothing by itself. Both ways wait in
//! the same queue, though, and that makes them comparable.

use skymux_core::CarrierPool;
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::time::Instant;

/// With a longer round trip to the relay than this, opening a connection says little. Satellite planes
/// answer for the site within milliseconds, and saving round trips matters more there than a detour.
const MOST_TRIP: Duration = Duration::from_millis(150);
/// The only port that is tested. Others carry things that a second connection may disturb.
const PORT: u16 = 443;
/// How long the outcome of a test counts.
const KNOWN_FOR: Duration = Duration::from_secs(300);
const MAX_KNOWN: usize = 1024;

/// `host` as it is compared and remembered. Apps may write the same name in different ways.
pub(crate) fn same_name(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

#[derive(Default)]
struct Known {
    /// The network and relay that the rest was found out with.
    place: u64,
    /// Whether each site is near, and until when that counts.
    sites: HashMap<String, (bool, Instant)>,
}

/// What the tests on this network showed.
pub(crate) struct Nearer {
    known: Mutex<Known>,
    #[cfg(test)]
    relay_takes: Option<Duration>,
}

/// A connection to a site that may be near.
#[derive(Debug)]
pub(crate) struct Trial {
    host: String,
    place: u64,
    #[cfg(test)]
    pub(crate) relay_takes: Option<Duration>,
    /// The last connection to the site was quick enough.
    pub(crate) was_near: bool,
}

impl Nearer {
    pub(crate) fn new() -> Self {
        Self {
            known: Mutex::default(),
            #[cfg(test)]
            relay_takes: None,
        }
    }

    /// Tests every port, with a relay that seems to take `time` to reach any site.
    #[cfg(test)]
    pub(crate) fn pretending(time: Duration) -> Self {
        Self {
            relay_takes: Some(time),
            ..Self::new()
        }
    }

    /// `None` if the relay is the better way whatever a direct connection would show.
    pub(crate) fn trial(&self, pool: &CarrierPool, host: &str, port: u16) -> Option<Trial> {
        let place = *pool.network_changes().borrow();
        #[cfg(test)]
        if self.relay_takes.is_some() {
            return self.look(place, host);
        }
        // A direct connection could use only one of two networks, and wouldn't leave room for a call.
        if port != PORT || pool.uses_extra_network() || pool.in_call() {
            return None;
        }
        if pool.round_trip()? > MOST_TRIP {
            return None;
        }
        self.look(place, host)
    }

    fn look(&self, place: u64, host: &str) -> Option<Trial> {
        let host = same_name(host);
        let mut known = self.lock();
        if known.place != place {
            *known = Known {
                place,
                ..Known::default()
            };
        }
        let site = known.sites.get(&host);
        let was_near = site.and_then(|(near, until)| (*until > Instant::now()).then_some(*near));
        (was_near != Some(false)).then(|| Trial {
            host,
            place,
            #[cfg(test)]
            relay_takes: self.relay_takes,
            was_near: was_near == Some(true),
        })
    }

    /// Notes how a trial ended. It doesn't count if the device has moved since.
    pub(crate) fn note(&self, trial: &Trial, is_near: bool) {
        let now = Instant::now();
        let mut known = self.lock();
        if known.place != trial.place {
            return;
        }
        if known.sites.len() >= MAX_KNOWN && !known.sites.contains_key(&trial.host) {
            known.sites.retain(|_, (_, until)| *until > now);
            if known.sites.len() >= MAX_KNOWN {
                known.sites.clear();
            }
        }
        let outcome = (is_near, now + KNOWN_FOR);
        known.sites.insert(trial.host.clone(), outcome);
    }

    fn lock(&self) -> MutexGuard<'_, Known> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_far_site_is_not_tested_again_for_five_minutes() {
        let nearer = Nearer::new();
        let trial = nearer.look(0, "Example.com.").unwrap();
        assert!(!trial.was_near);
        nearer.note(&trial, false);
        assert!(nearer.look(0, "other.example").is_some());

        tokio::time::advance(Duration::from_secs(299)).await;
        for host in ["example.com", "EXAMPLE.com", "example.com."] {
            assert!(nearer.look(0, host).is_none(), "{host}");
        }
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(nearer.look(0, "example.com").is_some());
    }

    #[test]
    fn another_network_or_relay_starts_over() {
        let nearer = Nearer::new();
        let trial = nearer.look(0, "example.com").unwrap();
        nearer.note(&trial, true);
        assert!(nearer.look(0, "example.com").unwrap().was_near);
        assert!(!nearer.look(1, "example.com").unwrap().was_near);
        nearer.note(&trial, false);
        assert!(
            nearer.look(1, "example.com").is_some(),
            "that trial was on the old network"
        );
    }

    #[test]
    fn what_is_remembered_has_a_limit() {
        let nearer = Nearer::new();
        for n in 0..=MAX_KNOWN {
            let trial = nearer.look(0, &format!("{n}.example")).unwrap();
            nearer.note(&trial, false);
        }
        assert!(nearer.lock().sites.len() <= MAX_KNOWN);
        let last = format!("{MAX_KNOWN}.example");
        assert!(nearer.look(0, &last).is_none());
    }
}
