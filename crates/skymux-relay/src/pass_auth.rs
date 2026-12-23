//! Admission of paid pass codes on the tunnel endpoint.
//!
//! Passengers on one aircraft share an address, so a rejected pass must only ever count
//! against itself. A pass that keeps failing is refused for a few seconds at a time without
//! another account lookup, and every other pass at that address carries on unaffected.
//!
//! Guessing is limited separately: each address may try a bounded number of *different*
//! unknown passes, refilled at a steady rate. The budget slows an attacker down but never
//! closes the address: a pass that worked before is exempt, and a new one gets in on a retry.

use crate::billing::{hash_anon_code, BillingService};
use skymux_proto::security::rate_limit_key;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Failures of one pass before it is refused without a lookup.
const FREE_FAILURES: u32 = 5;
/// Kept short because renewing reactivates the same code, and the phone should then connect
/// almost at once.
const REJECTED_PASS_BACKOFF: Duration = Duration::from_secs(5);
/// Different unknown passes one address may try in a burst, and the refill rate after that.
const GUESS_BURST: f64 = 64.0;
const GUESSES_PER_SEC: f64 = 2.0;
/// Bounds memory. The least recently used entries go first.
const MAX_ENTRIES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PassDecision {
    Active,
    Rejected,
    /// This address is trying too many different passes; worth retrying shortly.
    Throttled,
}

#[derive(Default)]
pub(crate) struct PassGate {
    state: Mutex<GateState>,
}

#[derive(Default)]
struct GateState {
    failures: HashMap<(IpAddr, String), PassFailures>,
    budgets: HashMap<IpAddr, GuessBudget>,
    /// Hashes of passes that worked last time. They are still looked up, but not as guesses.
    known_valid: HashMap<String, Instant>,
}

struct PassFailures {
    count: u32,
    last_seen: Instant,
    blocked_until: Option<Instant>,
}

struct GuessBudget {
    tokens: f64,
    last_seen: Instant,
}

impl PassGate {
    pub(crate) async fn decide(
        &self,
        billing: &BillingService,
        peer: IpAddr,
        pass: &str,
    ) -> PassDecision {
        let address = rate_limit_key(peer);
        let key = (address, hash_anon_code(pass));
        if let Err(refusal) = self.lock().admit(&key, Instant::now()) {
            return refusal;
        }
        if billing.is_active_anon_token(pass).await {
            self.lock().succeeded(&key, Instant::now());
            PassDecision::Active
        } else {
            self.lock().failed(key, Instant::now());
            PassDecision::Rejected
        }
    }

    fn lock(&self) -> MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl GateState {
    fn admit(&mut self, key: &(IpAddr, String), now: Instant) -> Result<(), PassDecision> {
        if let Some(known) = self.failures.get(key) {
            // A repeat of a known-bad pass is not a new guess, so it costs no budget.
            return match known.blocked_until {
                Some(until) if now < until => Err(PassDecision::Rejected),
                _ => Ok(()),
            };
        }
        if self.known_valid.contains_key(&key.1) {
            return Ok(());
        }
        if !self.budgets.contains_key(&key.0) {
            evict_oldest(&mut self.budgets, |b| b.last_seen);
        }
        let budget = self.budgets.entry(key.0).or_insert(GuessBudget {
            tokens: GUESS_BURST,
            last_seen: now,
        });
        let elapsed = now.saturating_duration_since(budget.last_seen);
        budget.tokens = (budget.tokens + elapsed.as_secs_f64() * GUESSES_PER_SEC).min(GUESS_BURST);
        budget.last_seen = now;
        if budget.tokens < 1.0 {
            return Err(PassDecision::Throttled);
        }
        budget.tokens -= 1.0;
        Ok(())
    }

    fn succeeded(&mut self, key: &(IpAddr, String), now: Instant) {
        let already_known = self.known_valid.contains_key(&key.1);
        if !already_known {
            evict_oldest(&mut self.known_valid, |seen| *seen);
        }
        self.known_valid.insert(key.1.clone(), now);
        // A valid pass was no guess, so give back what it was charged. Passes already known,
        // as failing or as valid, were not charged.
        if self.failures.remove(key).is_none() && !already_known {
            if let Some(budget) = self.budgets.get_mut(&key.0) {
                budget.tokens = (budget.tokens + 1.0).min(GUESS_BURST);
            }
        }
    }

    fn failed(&mut self, key: (IpAddr, String), now: Instant) {
        self.known_valid.remove(&key.1);
        if !self.failures.contains_key(&key) {
            evict_oldest(&mut self.failures, |f| f.last_seen);
        }
        let entry = self.failures.entry(key).or_insert(PassFailures {
            count: 0,
            last_seen: now,
            blocked_until: None,
        });
        entry.count = entry.count.saturating_add(1);
        entry.last_seen = now;
        if entry.count >= FREE_FAILURES {
            entry.blocked_until = Some(now + REJECTED_PASS_BACKOFF);
        }
    }
}

/// Make room for one more entry in a full map.
fn evict_oldest<K: Clone + Eq + std::hash::Hash, V>(
    map: &mut HashMap<K, V>,
    last_seen: impl Fn(&V) -> Instant,
) {
    if map.len() < MAX_ENTRIES {
        return;
    }
    let oldest = map
        .iter()
        .min_by_key(|(_, v)| last_seen(v))
        .map(|(k, _)| k.clone());
    if let Some(key) = oldest {
        map.remove(&key);
    }
}

/// The pass code in a raw upgrade request head, if it carries one.
pub(crate) fn pass_in_head(head: &str) -> Option<&str> {
    head.split("\r\n")
        .skip(1)
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.split_once(':'))
        .filter_map(|(name, value)| {
            let value = value.trim();
            if name.trim().eq_ignore_ascii_case("x-skymux-account") {
                Some(value)
            } else if name.trim().eq_ignore_ascii_case("authorization") {
                value
                    .strip_prefix("Bearer ")
                    .or_else(|| value.strip_prefix("bearer "))
                    .map(str::trim)
            } else {
                None
            }
        })
        .find(|v| {
            v.get(..7)
                .is_some_and(|p| p.eq_ignore_ascii_case("SKYMUX-"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CABIN: &str = "203.0.113.7";

    fn cabin() -> IpAddr {
        CABIN.parse().unwrap()
    }

    async fn billing_with_active_pass() -> (BillingService, String) {
        let billing = BillingService::new_with_db_url(None);
        let (code, hash) = billing.generate_anon_code().unwrap();
        billing
            .activate_anon_plan(&hash, "flight_pass", i64::MAX / 2, None, None)
            .await
            .unwrap();
        (billing, code)
    }

    #[tokio::test]
    async fn redialling_expired_passes_never_block_a_valid_one_at_the_same_address() {
        let (billing, valid) = billing_with_active_pass().await;
        let gate = PassGate::default();
        for _ in 0..200 {
            for expired in ["SKYMUX-AAAA-0001", "SKYMUX-AAAA-0002", "SKYMUX-AAAA-0003"] {
                let decision = gate.decide(&billing, cabin(), expired).await;
                assert_eq!(decision, PassDecision::Rejected);
            }
            let decision = gate.decide(&billing, cabin(), &valid).await;
            assert_eq!(decision, PassDecision::Active);
        }
    }

    #[tokio::test]
    async fn guessing_many_passes_is_throttled_then_recovers_and_is_per_address() {
        let (billing, valid) = billing_with_active_pass().await;
        let gate = PassGate::default();
        let mut throttled = 0;
        for n in 0..200 {
            let guess = format!("SKYMUX-BBBB-{n:04}");
            if gate.decide(&billing, cabin(), &guess).await == PassDecision::Throttled {
                throttled += 1;
            }
        }
        assert!(throttled > 100, "only {throttled} of 200 guesses throttled");

        let elsewhere = "198.51.100.1".parse().unwrap();
        assert_eq!(
            gate.decide(&billing, elsewhere, &valid).await,
            PassDecision::Active
        );

        let key = (rate_limit_key(cabin()), hash_anon_code(&valid));
        let soon = Instant::now() + Duration::from_secs(2);
        assert_eq!(gate.lock().admit(&key, soon), Ok(()));
    }

    #[tokio::test]
    async fn a_pass_that_worked_before_reconnects_while_a_neighbour_floods_guesses() {
        let (billing, valid) = billing_with_active_pass().await;
        let gate = PassGate::default();
        assert_eq!(
            gate.decide(&billing, cabin(), &valid).await,
            PassDecision::Active
        );
        for n in 0..200 {
            let guess = format!("SKYMUX-CCCC-{n:04}");
            gate.decide(&billing, cabin(), &guess).await;
            assert_eq!(
                gate.decide(&billing, cabin(), &valid).await,
                PassDecision::Active
            );
        }
    }

    #[test]
    fn a_rejected_pass_is_looked_up_again_within_seconds_so_renewal_works() {
        let mut state = GateState::default();
        let key = (cabin(), "hash".to_string());
        let now = Instant::now();
        for _ in 0..FREE_FAILURES {
            assert_eq!(state.admit(&key, now), Ok(()));
            state.failed(key.clone(), now);
        }
        assert_eq!(state.admit(&key, now), Err(PassDecision::Rejected));
        assert_eq!(state.admit(&key, now + REJECTED_PASS_BACKOFF), Ok(()));
    }

    #[test]
    fn finds_the_pass_in_either_header_and_ignores_other_tokens() {
        let head = |h: &str| format!("GET /mux HTTP/1.1\r\n{h}\r\n\r\n");
        assert_eq!(
            pass_in_head(&head("authorization: Bearer SKYMUX-1111-2222")),
            Some("SKYMUX-1111-2222")
        );
        assert_eq!(
            pass_in_head(&head("X-SkyMux-Account: skymux-1111-2222")),
            Some("skymux-1111-2222")
        );
        assert_eq!(pass_in_head(&head("Authorization: Bearer operator")), None);
    }
}
