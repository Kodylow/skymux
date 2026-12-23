use super::code::{hash_anon_code, is_valid_anon_code_format};
use super::ledger::AnonAccountRecord;
use super::state::BillingService;
use crate::clock::now_unix_secs;
use anyhow::Result;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tracing::warn;

const LEASE_RECHECK: Duration = Duration::from_secs(30);
/// Connections one code may hold at once. A client opens 12, and dropped ones can linger for
/// 90 seconds, so this leaves room for several devices on a bad link but stops public sharing.
pub(crate) const MAX_CONNECTIONS_PER_CODE: usize = 96;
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
            if !self.billing.is_active_hash(&self.anon_id_hash).await {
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
    pub async fn account(&self, anon_id_hash: &str) -> Result<AnonAccountRecord> {
        self.ledger.account(anon_id_hash).await
    }

    /// Admits one relay connection if `raw_token` is an account code with time left on it.
    pub async fn admit(self: &Arc<Self>, raw_token: &str) -> Option<PassLease> {
        if !is_valid_anon_code_format(raw_token) {
            return None;
        }
        let anon_id_hash = hash_anon_code(raw_token);
        if !self.is_active_hash(&anon_id_hash).await {
            return None;
        }
        {
            let mut open = lock(&self.open_connections);
            let count = open.entry(anon_id_hash.clone()).or_insert(0);
            if *count >= MAX_CONNECTIONS_PER_CODE {
                return None;
            }
            *count += 1;
        }
        Some(PassLease {
            billing: self.clone(),
            anon_id_hash,
        })
    }

    async fn is_active_hash(&self, anon_id_hash: &str) -> bool {
        let now = now_unix_secs();
        if let Some(active) = lock(&self.access_cache).fresh(anon_id_hash, now) {
            return active;
        }
        match self.ledger.account(anon_id_hash).await {
            Ok(record) => {
                let until = record.active_until_unix.unwrap_or(0);
                lock(&self.access_cache).insert(anon_id_hash.to_string(), until, now);
                until > now as i64
            }
            Err(e) => {
                // A database hiccup must not cut off someone whose paid time we already saw.
                warn!(error = %e, "could not check a pass; using the last known expiry");
                lock(&self.access_cache)
                    .entries
                    .get(anon_id_hash)
                    .is_some_and(|&(until, _)| until > now as i64)
            }
        }
    }

    pub(crate) fn forget_cached_access(&self, anon_id_hash: &str) {
        lock(&self.access_cache).entries.remove(anon_id_hash);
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
        assert!(svc.admit(&code).await.is_none());
        leases.pop();
        assert!(svc.admit(&code).await.is_some());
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
    async fn database_outage_keeps_known_passes_and_refuses_unknown_ones() {
        // Nothing listens on port 1, so every query fails.
        let url = "postgres://x@127.0.0.1:1/x?sslmode=disable".to_string();
        let svc = Arc::new(BillingService::new_with_db_url(Some(url)));
        let (code, hash) = svc.generate_anon_code().unwrap();
        assert!(svc.admit(&code).await.is_none());
        let now = now_unix_secs();
        lock(&svc.access_cache).insert(hash, now as i64 + 600, now - 120);
        assert!(svc.admit(&code).await.is_some());
    }
}
