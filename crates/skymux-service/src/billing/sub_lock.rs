//! Per-subscription locking for Stripe syncs.
//!
//! Serializes concurrent `sync_subscription` calls for the same subscription both within one
//! process and across processes sharing PostgreSQL, without holding any open transaction or the
//! global ledger lock while Stripe is queried.

use crate::db::{cancel_in_background, with_timeout, Database, TlsMode};
use anyhow::{anyhow, Result};
use ring::digest::{digest, SHA256};
use std::collections::HashMap;
use std::sync::{Arc, PoisonError, Weak};
use std::time::Duration;
use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio::task::AbortHandle;
use tokio_postgres::{CancelToken, Client};

/// How long one subscription sync waits for another sync of the same subscription to finish its
/// Stripe read and database write (`STRIPE_API_TIMEOUT_SECS` + `DB_TIMEOUT`).
const SUB_LOCK_TIMEOUT: Duration = Duration::from_secs(20);

/// Per-key async mutual exclusion for in-process callers. Idle entries are pruned automatically.
#[derive(Default)]
pub(super) struct KeyedLocks {
    locks: std::sync::Mutex<HashMap<String, Weak<Mutex<()>>>>,
}

impl KeyedLocks {
    pub(super) async fn lock(&self, key: &str) -> OwnedMutexGuard<()> {
        let entry = {
            let mut map = self.locks.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(existing) = map.get(key).and_then(Weak::upgrade) {
                existing
            } else {
                map.retain(|_, v| v.strong_count() > 0);
                let fresh = Arc::new(Mutex::new(()));
                map.insert(key.to_string(), Arc::downgrade(&fresh));
                fresh
            }
        };
        entry.lock_owned().await
    }
}

/// Two-argument PostgreSQL session advisory lock for one subscription ID.
///
/// PostgreSQL keeps 2-argument advisory locks in a separate namespace from 1-argument locks, so
/// these never collide with `LEDGER_LOCK_ID`. No transaction is held open while Stripe is called,
/// and the subsequent ledger write executes on this same connection so losing the session (idle
/// timeout, disconnect or `pg_terminate_backend`) invalidates the pending write instead of letting
/// a stale Stripe response commit on a fresh connection.
pub(super) struct PgSubLock {
    client: Option<Client>,
    connection: AbortHandle,
    keys: (i32, i32),
    tls: TlsMode,
    cancel_token: CancelToken,
    /// `true` while a statement is executing on `client` (awaiting the advisory lock or running
    /// the write transaction), so dropping this guard on cancellation or timeout sends a
    /// PostgreSQL CancelRequest and clears server locks immediately.
    query_in_flight: bool,
}

impl PgSubLock {
    pub(super) async fn acquire(db: &Database, subscription_id: &str) -> Result<Self> {
        let (client, connection) = with_timeout(db.open()).await?;
        let cancel_token = client.cancel_token();
        let keys = subscription_lock_keys(subscription_id);
        let mut guard = Self {
            client: Some(client),
            connection,
            keys,
            tls: db.tls_mode(),
            cancel_token,
            query_in_flight: true,
        };
        let client = guard.client.as_ref().expect("just set");
        tokio::time::timeout(
            SUB_LOCK_TIMEOUT,
            client.execute("SELECT pg_advisory_lock($1, $2)", &[&keys.0, &keys.1]),
        )
        .await
        .map_err(|_| anyhow!("timed out waiting for subscription sync lock"))??;
        guard.query_in_flight = false;
        Ok(guard)
    }

    pub(super) fn begin_query(&mut self) -> Result<&mut Client> {
        self.query_in_flight = true;
        self.client
            .as_mut()
            .ok_or_else(|| anyhow!("missing PostgreSQL subscription lock connection"))
    }

    pub(super) fn finish_query(&mut self) {
        self.query_in_flight = false;
    }

    async fn unlock(self) {
        if let Some(client) = self.client.as_ref() {
            let _ = with_timeout(async {
                client
                    .execute(
                        "SELECT pg_advisory_unlock($1, $2)",
                        &[&self.keys.0, &self.keys.1],
                    )
                    .await
                    .map_err(Into::into)
            })
            .await;
        }
    }
}

impl Drop for PgSubLock {
    fn drop(&mut self) {
        if self.query_in_flight {
            cancel_in_background(self.tls, self.cancel_token.clone());
        }
        self.client.take();
        self.connection.abort();
    }
}

/// Exclusive guard for syncing one subscription from Stripe into the ledger.
pub(crate) struct SubscriptionLock {
    // Field drop order matters: release PostgreSQL first, then wake local waiters.
    pg: Option<PgSubLock>,
    _local: OwnedMutexGuard<()>,
    subscription_id: String,
}

impl SubscriptionLock {
    pub(super) fn new(
        pg: Option<PgSubLock>,
        local: OwnedMutexGuard<()>,
        subscription_id: &str,
    ) -> Self {
        Self {
            pg,
            _local: local,
            subscription_id: subscription_id.to_string(),
        }
    }

    pub(super) fn subscription_id(&self) -> &str {
        &self.subscription_id
    }

    pub(super) fn pg_mut(&mut self) -> Option<&mut PgSubLock> {
        self.pg.as_mut()
    }

    pub(crate) async fn release(mut self) {
        if let Some(pg) = self.pg.take() {
            pg.unlock().await;
        }
    }
}

pub(super) fn subscription_lock_keys(subscription_id: &str) -> (i32, i32) {
    let hash = digest(
        &SHA256,
        format!("skymux-sub-lock:{subscription_id}").as_bytes(),
    );
    let b = hash.as_ref();
    let k1 = i32::from_be_bytes([b[0], b[1], b[2], b[3]]);
    let k2 = i32::from_be_bytes([b[4], b[5], b[6], b[7]]);
    (k1, k2)
}
