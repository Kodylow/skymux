//! PostgreSQL tests for per-subscription advisory locking, lock-session loss and cancellation.

use super::ledger::{Grant, Ledger, Term};
use super::sub_lock::subscription_lock_keys;
use crate::clock::now_unix_secs;
use crate::db::Database;
use std::time::Duration;

const DAY: i64 = 86_400;

fn pass_grant(id: &str, anon_id_hash: &str, granted_at: i64) -> Grant {
    Grant {
        grant_id: format!("cs_{id}"),
        anon_id_hash: anon_id_hash.to_string(),
        plan_tier: "flight_pass".to_string(),
        payment_intent: Some(format!("pi_{id}")),
        granted_at,
        term: Term::Duration { secs: DAY },
    }
}

fn sub_grant(grant_id: &str, anon_id_hash: &str, until: i64) -> Grant {
    Grant {
        grant_id: grant_id.to_string(),
        anon_id_hash: anon_id_hash.to_string(),
        plan_tier: "pro".to_string(),
        payment_intent: None,
        granted_at: 1,
        term: Term::Until { unix: until },
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL: set SKYMUX_TEST_DATABASE_URL and run with --ignored"]
async fn postgres_subscription_lock_serializes_rejects_lost_sessions_and_clears_on_cancel() {
    let url = std::env::var("SKYMUX_TEST_DATABASE_URL").expect("SKYMUX_TEST_DATABASE_URL");
    let suffix = format!("{}_{}", std::process::id(), now_unix_secs());
    let db = Database::new(url.clone());

    // 1. Two separate Ledger instances serialize on the same subscription via PostgreSQL advisory
    //    locks, never block unrelated ledger writes, and release the lock when dropped.
    let a = Ledger::new(Some(url.clone()));
    let b = Ledger::new(Some(url.clone()));
    let sub_id = format!("sub_cross_{suffix}");
    let held = a.lock_subscription(&sub_id).await.unwrap();
    let other = b
        .lock_subscription(&format!("sub_other_{suffix}"))
        .await
        .unwrap();
    other.release().await;
    b.record_grant(pass_grant(
        &format!("concurrent_{suffix}"),
        &format!("hash_concurrent_{suffix}"),
        now_unix_secs() as i64,
    ))
    .await
    .unwrap();
    let sub_id_b = sub_id.clone();
    let waiter = tokio::spawn(async move {
        let guard = b.lock_subscription(&sub_id_b).await.unwrap();
        guard.release().await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !waiter.is_finished(),
        "second process bypassed PostgreSQL advisory lock"
    );
    drop(held);
    tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .expect("advisory lock was not freed on drop")
        .unwrap();

    // 2. If the lock session is lost (`pg_terminate_backend` or `idle_session_timeout`), a stale
    //    grant using that lock must fail instead of overwriting a newer committed state.
    let stale_ledger = Ledger::new(Some(url.clone()));
    let fresh_ledger = Ledger::new(Some(url.clone()));
    let lost_sub = format!("sub_lost_{suffix}");
    let lost_hash = format!("hash_lost_{suffix}");
    let mut stale_lock = stale_ledger.lock_subscription(&lost_sub).await.unwrap();
    let (k1, k2) = subscription_lock_keys(&lost_sub);
    let admin = db.connect().await.unwrap();
    let killed: bool = admin
        .query_one(
            "SELECT pg_terminate_backend(pid, 2000) FROM pg_locks
             WHERE locktype = 'advisory' AND objsubid = 2 AND classid = $1 AND objid = $2
               AND granted",
            &[&(k1 as u32), &(k2 as u32)],
        )
        .await
        .unwrap()
        .get(0);
    assert!(killed);
    let mut fresh_lock = fresh_ledger.lock_subscription(&lost_sub).await.unwrap();
    fresh_ledger
        .record_grant_locked(sub_grant(&lost_sub, &lost_hash, 0), &mut fresh_lock)
        .await
        .unwrap();
    fresh_lock.release().await;
    let stale_write = stale_ledger
        .record_grant_locked(
            sub_grant(&lost_sub, &lost_hash, now_unix_secs() as i64 + 30 * DAY),
            &mut stale_lock,
        )
        .await;
    assert!(
        stale_write.is_err(),
        "stale write succeeded after lock session died"
    );
    assert!(!fresh_ledger.account(&lost_hash).await.unwrap().is_active());

    // 3. Canceling a waiter clears its queued `pg_locks` entry even while the holder stays busy.
    let cancel_sub = format!("sub_cancel_{suffix}");
    let (ck1, ck2) = subscription_lock_keys(&cancel_sub);
    let holder = stale_ledger.lock_subscription(&cancel_sub).await.unwrap();
    let cancel_sub_b = cancel_sub.clone();
    let waiting = tokio::spawn(async move {
        let _ = fresh_ledger.lock_subscription(&cancel_sub_b).await;
    });
    let count_waiting = || async {
        let row = admin
            .query_one(
                "SELECT count(*) FROM pg_locks
                 WHERE locktype = 'advisory' AND objsubid = 2
                   AND classid = $1 AND objid = $2 AND NOT granted",
                &[&(ck1 as u32), &(ck2 as u32)],
            )
            .await
            .unwrap();
        row.get::<_, i64>(0)
    };
    tokio::time::timeout(Duration::from_secs(4), async {
        while count_waiting().await != 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("waiter never queued in pg_locks");
    waiting.abort();
    let _ = waiting.await;
    tokio::time::timeout(Duration::from_secs(4), async {
        while count_waiting().await != 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("canceled waiter lingered in pg_locks");
    holder.release().await;

    // 4. Aborting a blocked write releases BOTH the subscription advisory lock and the global
    //    ledger lock immediately, even while an external row lock on `anon_accounts` stays held.
    let blocked_sub = format!("sub_blocked_{suffix}");
    let blocked_hash = format!("hash_blocked_{suffix}");
    stale_ledger
        .record_grant(sub_grant(
            &blocked_sub,
            &blocked_hash,
            now_unix_secs() as i64 + DAY,
        ))
        .await
        .unwrap();
    let row_locker = db.connect().await.unwrap();
    row_locker
        .batch_execute(&format!(
            "BEGIN; SELECT 1 FROM public.anon_accounts WHERE anon_id_hash = '{blocked_hash}' FOR UPDATE"
        ))
        .await
        .unwrap();
    let blocked_ledger = Ledger::new(Some(url));
    let blocked_sub_c = blocked_sub.clone();
    let blocked_hash_c = blocked_hash.clone();
    let blocked_task = tokio::spawn(async move {
        let mut lock = blocked_ledger
            .lock_subscription(&blocked_sub_c)
            .await
            .unwrap();
        let _ = blocked_ledger
            .record_grant_locked(
                sub_grant(
                    &blocked_sub_c,
                    &blocked_hash_c,
                    now_unix_secs() as i64 + 30 * DAY,
                ),
                &mut lock,
            )
            .await;
    });
    let (bk1, bk2) = subscription_lock_keys(&blocked_sub);
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let held_both: i64 = admin
                .query_one(
                    "SELECT count(*) FROM pg_locks
                     WHERE locktype = 'advisory' AND granted AND (
                         objsubid = 1 OR (objsubid = 2 AND classid = $1 AND objid = $2)
                     )",
                    &[&(bk1 as u32), &(bk2 as u32)],
                )
                .await
                .unwrap()
                .get(0);
            if held_both == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("blocked write never acquired both advisory locks");
    blocked_task.abort();
    let _ = blocked_task.await;
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let remaining: i64 = admin
                .query_one(
                    "SELECT count(*) FROM pg_locks
                     WHERE locktype = 'advisory' AND granted AND (
                         objsubid = 1 OR (objsubid = 2 AND classid = $1 AND objid = $2)
                     )",
                    &[&(bk1 as u32), &(bk2 as u32)],
                )
                .await
                .unwrap()
                .get(0);
            if remaining == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("aborted write left advisory locks held");
    tokio::time::timeout(
        Duration::from_secs(2),
        stale_ledger.record_refund(&format!("pi_unrelated_{suffix}")),
    )
    .await
    .expect("unrelated refund was blocked after aborted write")
    .unwrap();
    row_locker.batch_execute("ROLLBACK").await.unwrap();
}
