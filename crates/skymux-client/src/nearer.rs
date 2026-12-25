//! Sites that are closer to this device than the relay is.
//!
//! Every request through the relay first travels to the relay. Where a site is closer than that, as on
//! most home Wi-Fi with a relay in another region, the relay can only make it slower. So SkyMux steps
//! aside there and connects directly.
//!
//! Whether a site is close is measured each time, by opening the connection: it has to be there sooner
//! than an answer from the relay could be. A link that loses packets or keeps a long queue fails that
//! test, and there the relay is worth its detour.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

/// With a longer round trip to the relay than this, opening a connection says little. Satellite planes
/// answer for the site within milliseconds, and saving round trips matters more there than a detour.
const MOST_TRIP: Duration = Duration::from_millis(150);
/// The connection has to open within this share of a round trip to the relay. An answer through the
/// relay also needs the way from there to the site.
const SHARE: f64 = 0.9;
/// How long a site counts as far, so that only the first connection to it waits for the test.
const FAR_FOR: Duration = Duration::from_secs(300);
const MAX_KNOWN: usize = 1024;

/// What the tests on this network showed.
#[derive(Default)]
pub(crate) struct Nearer {
    far_until: Mutex<HashMap<String, Instant>>,
}

impl Nearer {
    /// How long a direct connection to `host` may take to open to be worth more than the relay, which
    /// is `trip` away. `None` if the relay is the better way whatever happens.
    pub(crate) fn patience(&self, host: &str, trip: Duration) -> Option<Duration> {
        let far = self.lock().get(host).is_some_and(|until| *until > Instant::now());
        (trip <= MOST_TRIP && !far).then(|| trip.mul_f64(SHARE))
    }

    /// Notes that `host` took longer than that.
    pub(crate) fn is_far(&self, host: &str) {
        let now = Instant::now();
        let mut far = self.lock();
        if far.len() >= MAX_KNOWN {
            far.retain(|_, until| *until > now);
            if far.len() >= MAX_KNOWN {
                far.clear();
            }
        }
        far.insert(host.to_string(), now + FAR_FOR);
    }

    pub(crate) fn network_changed(&self) {
        self.lock().clear();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Instant>> {
        self.far_until.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
