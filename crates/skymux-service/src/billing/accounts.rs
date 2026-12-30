use super::code::{hash_anon_code, is_valid_anon_code_format};
use super::ledger::AnonAccountRecord;
use super::state::{Access, BillingService, LookupOutcome};
use crate::clock::now_unix_secs;
use anyhow::{anyhow, Result};
use futures_util::future::FutureExt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tracing::warn;

const LEASE_RECHECK: Duration = Duration::from_secs(30);
/// Connections one code may hold at once. A client opens 12, and dropped ones can linger for
/// 90 seconds, so this leaves room for several devices on a bad link but stops public sharing.
pub(crate) const MAX_CONNECTIONS_PER_CODE: usize = 96;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassDenied {
    Rejected,
    /// The database didn't answer, so the pass may be fine. Worth retrying shortly.
    Unchecked,
}

/// Permission for one relay connection, bought with a pass. Dropping it frees its slot.
pub struct PassLease {
    billing: Arc<BillingService>,
    anon_id_hash: String,
}

impl PassLease {
    pub(crate) fn pass_hash(&self) -> &str {
        &self.anon_id_hash
    }

    /// Resolves when the pass has expired or was refunded.
    pub async fn ended(&self) {
        loop {
            tokio::time::sleep(LEASE_RECHECK).await;
            if self.billing.access(&self.anon_id_hash).await != Access::Active {
                return;
            }
        }
    }
}

impl Drop for PassLease {
    fn drop(&mut self) {
        let mut open = lock(&self.billing.open_connections);
        if let Some(count) = open.get_mut(&self.anon_id_hash) {
            *count -= 1;
            if *count == 0 {
                open.remove(&self.anon_id_hash);
            }
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl BillingService {
    /// Looks up an account using the shared short-lived cache and in-flight coalescing.
    pub async fn account(self: &Arc<Self>, anon_id_hash: &str) -> Result<AnonAccountRecord> {
        let lookup = {
            let mut cache = lock(&self.access_cache);
            if let Some(record) = cache.fresh(anon_id_hash, now_unix_secs()) {
                return Ok(record);
            }
            match cache.lookups.get(anon_id_hash) {
                Some((_, lookup)) => lookup.clone(),
                None => {
                    let id = cache.next_lookup;
                    cache.next_lookup += 1;
                    let lookup = self.clone().look_up(anon_id_hash.to_string(), id);
                    let lookup = lookup.boxed().shared();
                    let entry = (id, lookup.clone());
                    cache.lookups.insert(anon_id_hash.to_string(), entry);
                    // Finishes for the others even if the connection that started it goes away.
                    tokio::spawn(lookup.clone());
                    lookup
                }
            }
        };
        match lookup.await {
            LookupOutcome::Found(record) => Ok(record),
            LookupOutcome::Failed(error) => Err(anyhow!("{error}")),
        }
    }

    /// Admits one relay connection if `raw_token` is an account code with time left on it.
    pub async fn admit(self: &Arc<Self>, raw_token: &str) -> Result<PassLease, PassDenied> {
        if !is_valid_anon_code_format(raw_token) {
            return Err(PassDenied::Rejected);
        }
        let anon_id_hash = hash_anon_code(raw_token);
        match self.access(&anon_id_hash).await {
            Access::Active => {}
            Access::Inactive => return Err(PassDenied::Rejected),
            Access::Unknown => return Err(PassDenied::Unchecked),
        }
        {
            let mut open = lock(&self.open_connections);
            let count = open.entry(anon_id_hash.clone()).or_insert(0);
            if *count >= MAX_CONNECTIONS_PER_CODE {
                return Err(PassDenied::Rejected);
            }
            *count += 1;
        }
        Ok(PassLease {
            billing: self.clone(),
            anon_id_hash,
        })
    }

    async fn access(self: &Arc<Self>, anon_id_hash: &str) -> Access {
        let now = now_unix_secs() as i64;
        match self.account(anon_id_hash).await {
            Ok(record) => Access::known(record.active_until_unix.unwrap_or(0) > now),
            Err(e) => {
                // A database hiccup must not cut off someone whose paid time we already saw.
                warn!(error = %e, "could not check a pass; using the last known expiry");
                let cache = lock(&self.access_cache);
                let known = cache.entries.get(anon_id_hash);
                if known.is_some_and(|entry| {
                    entry
                        .record
                        .active_until_unix
                        .is_some_and(|until| until > now)
                }) {
                    Access::Active
                } else {
                    Access::Unknown
                }
            }
        }
    }

    async fn look_up(self: Arc<Self>, anon_id_hash: String, id: u64) -> LookupOutcome {
        let now = now_unix_secs();
        let answer = self.ledger.account(&anon_id_hash).await;
        let mut cache = lock(&self.access_cache);
        // A payment or refund during the lookup makes its answer too old to keep.
        let current =
            matches!(cache.lookups.get(&anon_id_hash), Some((latest, _)) if *latest == id);
        if current {
            cache.lookups.remove(&anon_id_hash);
        }
        match answer {
            Ok(record) => {
                if current {
                    cache.insert(record.clone(), now);
                }
                LookupOutcome::Found(record)
            }
            Err(e) => LookupOutcome::Failed(format!("{e:#}").into()),
        }
    }

    pub(crate) fn forget_cached_access(&self, anon_id_hash: &str) {
        let mut cache = lock(&self.access_cache);
        cache.entries.remove(anon_id_hash);
        cache.lookups.remove(anon_id_hash);
    }
}

#[cfg(test)]
impl BillingService {
    /// Records a one-hour pass as if it had been paid for, and returns its code.
    pub(crate) async fn sell_test_pass(&self) -> String {
        use crate::billing::ledger::{Grant, Term};
        let (code, hash) = self.generate_anon_code().unwrap();
        self.ledger
            .record_grant(Grant {
                grant_id: format!("cs_{hash}"),
                anon_id_hash: hash.clone(),
                plan_tier: "flight_pass".to_string(),
                payment_intent: Some(format!("pi_{hash}")),
                granted_at: now_unix_secs() as i64,
                term: Term::Duration { secs: 3600 },
            })
            .await
            .unwrap();
        code
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::billing::code::is_valid_sha256_hex;

    #[test]
    fn anon_code_hashing_normalizes_and_is_deterministic() {
        let h1 = hash_anon_code("SKYMUX-ABCD-1234");
        let h2 = hash_anon_code(" skymuxabcd1234 ");
        assert_eq!(h1, h2);
        assert!(is_valid_sha256_hex(&h1));
        assert_ne!(h1, hash_anon_code("SKYMUX-ABCD-1235"));
    }

    #[test]
    fn only_full_strength_codes_are_accepted() {
        let (code, _) = BillingService::new_with_db_url(None)
            .generate_anon_code()
            .unwrap();
        assert!(is_valid_anon_code_format(&code));
        assert!(is_valid_anon_code_format(&code.to_lowercase()));
        for weak in [
            "short",
            "SKYMUX-MYVACATION",
            "SKYMUX-0000-0000-0000-0000-0000-0000-0000-0000",
            "NOTSKYMUX-1234-5678-9012",
            &code[..code.len() - 1],
        ] {
            assert!(!is_valid_anon_code_format(weak), "{weak}");
        }
    }

    #[tokio::test]
    async fn one_code_cannot_hold_unlimited_connections() {
        let svc = Arc::new(BillingService::new_with_db_url(None));
        let code = svc.sell_test_pass().await;
        let mut leases = Vec::new();
        for _ in 0..MAX_CONNECTIONS_PER_CODE {
            leases.push(svc.admit(&code).await.expect("within the limit"));
        }
        assert_eq!(svc.admit(&code).await.err(), Some(PassDenied::Rejected));
        leases.pop();
        assert!(svc.admit(&code).await.is_ok());
        drop(leases);
        assert!(lock(&svc.open_connections).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn open_connection_ends_after_a_refund() {
        let svc = Arc::new(BillingService::new_with_db_url(None));
        let code = svc.sell_test_pass().await;
        let lease = svc.admit(&code).await.unwrap();
        let still_open = tokio::time::timeout(Duration::from_secs(300), lease.ended()).await;
        assert!(still_open.is_err());

        let hash = hash_anon_code(&code);
        for changed in svc
            .ledger
            .record_refund(&format!("pi_{hash}"))
            .await
            .unwrap()
        {
            svc.forget_cached_access(&changed);
        }
        tokio::time::timeout(Duration::from_secs(60), lease.ended())
            .await
            .expect("refunded pass must disconnect");
    }

    #[tokio::test]
    async fn a_client_opening_all_its_connections_at_once_costs_one_lookup() {
        let svc = Arc::new(BillingService::new_with_db_url(None));
        let code = svc.sell_test_pass().await;
        let leases = futures_util::future::join_all((0..12).map(|_| svc.admit(&code))).await;
        assert!(leases.iter().all(Result::is_ok));
        assert_eq!(svc.ledger.lookups(), 1);
        assert!(lock(&svc.access_cache).lookups.is_empty());
    }

    #[tokio::test]
    async fn an_answer_from_before_a_payment_is_not_kept() {
        let svc = Arc::new(BillingService::new_with_db_url(None));
        let (_, hash) = svc.generate_anon_code().unwrap();
        let active = AnonAccountRecord {
            anon_id_hash: hash.clone(),
            plan_tier: "flight_pass".to_string(),
            active_until_unix: Some(now_unix_secs() as i64 + 600),
        };
        lock(&svc.access_cache).lookups.insert(
            hash.clone(),
            (
                1,
                futures_util::future::ready(LookupOutcome::Found(active))
                    .boxed()
                    .shared(),
            ),
        );
        // The payment lets go of lookup 1, which is still running.
        svc.forget_cached_access(&hash);
        let outcome = svc.clone().look_up(hash.clone(), 1).await;
        assert!(matches!(outcome, LookupOutcome::Found(r) if !r.is_active()));
        let cache = lock(&svc.access_cache);
        assert_eq!(cache.fresh(&hash, now_unix_secs()), None);
    }

    #[tokio::test]
    async fn database_outage_keeps_known_passes_and_refuses_unknown_ones() {
        // Nothing listens on port 1, so every query fails.
        let url = "postgres://x@127.0.0.1:1/x?sslmode=disable".to_string();
        let svc = Arc::new(BillingService::new_with_db_url(Some(url)));
        let (code, hash) = svc.generate_anon_code().unwrap();
        assert_eq!(svc.admit(&code).await.err(), Some(PassDenied::Unchecked));
        let now = now_unix_secs();
        lock(&svc.access_cache).insert(
            AnonAccountRecord {
                anon_id_hash: hash,
                plan_tier: "flight_pass".to_string(),
                active_until_unix: Some(now as i64 + 600),
            },
            now - 120,
        );
        assert!(svc.admit(&code).await.is_ok());
    }
}
