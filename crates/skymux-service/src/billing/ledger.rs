//! Durable record of what each payment bought.
//!
//! Every paid Checkout Session or subscription is one row in `pass_grants`, keyed by its Stripe ID,
//! so repeated webhooks and page reloads can never grant time twice. Refunded payments are kept in
//! `refunded_payments`, which makes a refund stick even if it arrives before the grant or the buyer
//! reloads the success page afterwards. `anon_accounts` holds the result of replaying the grants.

use super::sub_lock::{KeyedLocks, PgSubLock, SubscriptionLock};
use super::together::Together;
use crate::clock::now_unix_secs;
use crate::db::{with_timeout, Database, SharedClient, DB_TIMEOUT};
use anyhow::{anyhow, Context, Result};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, OnceCell};
use tokio_postgres::types::Type;
use tokio_postgres::{Client, Row, Transaction};

/// Serializes ledger writes so a refund and a grant for the same payment cannot miss each other.
const LEDGER_LOCK_ID: i64 = 0x5359_4D58_5041_5353;

const SCHEMA_SQL: &str = "
    CREATE TABLE IF NOT EXISTS public.anon_accounts (
        anon_id_hash TEXT PRIMARY KEY,
        plan_tier TEXT NOT NULL DEFAULT 'free',
        active_until TIMESTAMPTZ,
        stripe_session_id TEXT,
        stripe_subscription_id TEXT,
        created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
        updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
    );
    CREATE TABLE IF NOT EXISTS public.pass_grants (
        grant_id TEXT PRIMARY KEY,
        anon_id_hash TEXT NOT NULL,
        plan_tier TEXT NOT NULL,
        payment_intent TEXT,
        granted_at BIGINT NOT NULL,
        duration_secs BIGINT,
        fixed_until BIGINT,
        CHECK ((duration_secs IS NULL) <> (fixed_until IS NULL))
    );
    CREATE INDEX IF NOT EXISTS pass_grants_account ON public.pass_grants (anon_id_hash);
    CREATE INDEX IF NOT EXISTS pass_grants_payment ON public.pass_grants (payment_intent);
    CREATE TABLE IF NOT EXISTS public.refunded_payments (
        payment_intent TEXT PRIMARY KEY,
        recorded_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
    );
    -- Carry over passes sold before the ledger existed. Only old rows have Stripe IDs here.
    INSERT INTO public.pass_grants (grant_id, anon_id_hash, plan_tier, granted_at, fixed_until)
    SELECT COALESCE(stripe_subscription_id, stripe_session_id), anon_id_hash, plan_tier,
           EXTRACT(EPOCH FROM created_at)::BIGINT, EXTRACT(EPOCH FROM active_until)::BIGINT
    FROM public.anon_accounts
    WHERE COALESCE(stripe_subscription_id, stripe_session_id) IS NOT NULL
      AND active_until IS NOT NULL
    ON CONFLICT (grant_id) DO NOTHING;";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnonAccountRecord {
    pub anon_id_hash: String,
    pub plan_tier: String,
    pub active_until_unix: Option<i64>,
}

impl AnonAccountRecord {
    pub(crate) fn free(anon_id_hash: &str) -> Self {
        Self {
            anon_id_hash: anon_id_hash.to_string(),
            plan_tier: "free".to_string(),
            active_until_unix: None,
        }
    }

    pub fn is_active(&self) -> bool {
        self.active_until_unix
            .is_some_and(|until| until > now_unix_secs() as i64)
    }
}

/// How long a payment is worth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Term {
    /// A one-time pass. It starts when granted, or when the buyer's previous pass runs out.
    Duration { secs: i64 },
    /// A subscription. Stripe decides the end, and later updates replace it.
    Until { unix: i64 },
}

#[derive(Debug, Clone)]
pub(crate) struct Grant {
    /// Stripe Checkout Session ID for passes, Stripe subscription ID for subscriptions.
    pub(crate) grant_id: String,
    pub(crate) anon_id_hash: String,
    pub(crate) plan_tier: String,
    pub(crate) payment_intent: Option<String>,
    pub(crate) granted_at: i64,
    pub(crate) term: Term,
}

/// Replays an account's grants into its current plan and expiry. Refunded grants must be excluded.
fn entitlement(anon_id_hash: &str, mut grants: Vec<Grant>) -> AnonAccountRecord {
    grants.sort_by(|a, b| (a.granted_at, &a.grant_id).cmp(&(b.granted_at, &b.grant_id)));
    let mut record = AnonAccountRecord::free(anon_id_hash);
    let mut passes_end = 0i64;
    for grant in grants {
        let until = match grant.term {
            Term::Duration { secs } => {
                passes_end = passes_end.max(grant.granted_at).saturating_add(secs);
                passes_end
            }
            Term::Until { unix } => unix,
        };
        if until > record.active_until_unix.unwrap_or(0) {
            record.active_until_unix = Some(until);
            record.plan_tier = grant.plan_tier;
        }
    }
    record
}

#[derive(Default)]
struct MemoryLedger {
    grants: HashMap<String, Grant>,
    refunded: HashSet<String>,
}

impl MemoryLedger {
    fn account(&self, anon_id_hash: &str) -> AnonAccountRecord {
        let live = self
            .grants
            .values()
            .filter(|g| g.anon_id_hash == anon_id_hash)
            .filter(|g| {
                g.payment_intent
                    .as_ref()
                    .is_none_or(|pi| !self.refunded.contains(pi))
            })
            .cloned()
            .collect();
        entitlement(anon_id_hash, live)
    }
}

/// How long a new tunnel waits to hear about its pass. Devices give up after 12 seconds.
const LOOKUP_PATIENCE: Duration = Duration::from_secs(10);

struct PgLedger {
    db: Database,
    lookups: Together<AnonAccountRecord>,
    schema: OnceCell<()>,
}

enum Backend {
    Postgres(PgLedger),
    Memory(Mutex<MemoryLedger>),
}

pub(crate) struct Ledger {
    backend: Backend,
    sub_locks: KeyedLocks,
    #[cfg(test)]
    lookups: std::sync::atomic::AtomicUsize,
}

impl Ledger {
    pub(crate) fn new(db_url: Option<String>) -> Self {
        let backend = match db_url {
            Some(url) => Backend::Postgres(PgLedger {
                db: Database::new(url),
                lookups: Together::default(),
                schema: OnceCell::new(),
            }),
            None => Backend::Memory(Mutex::default()),
        };
        Self {
            backend,
            sub_locks: KeyedLocks::default(),
            #[cfg(test)]
            lookups: Default::default(),
        }
    }

    /// Serializes Stripe reads and ledger writes for one subscription, both within this process
    /// and across processes sharing PostgreSQL.
    pub(crate) async fn lock_subscription(
        &self,
        subscription_id: &str,
    ) -> Result<SubscriptionLock> {
        let local = self.sub_locks.lock(subscription_id).await;
        let pg = match &self.backend {
            Backend::Postgres(pg) => Some(pg.lock_subscription(subscription_id).await?),
            Backend::Memory(_) => None,
        };
        Ok(SubscriptionLock::new(pg, local, subscription_id))
    }

    /// `true` when purchases survive a restart.
    pub(crate) fn is_durable(&self) -> bool {
        matches!(self.backend, Backend::Postgres(_))
    }

    /// Creates the tables if needed, which also proves that the database can be reached.
    pub(crate) async fn ensure_ready(&self) -> Result<()> {
        match &self.backend {
            Backend::Postgres(pg) => with_timeout(async { pg.reader().await.map(|_| ()) }).await,
            Backend::Memory(_) => Ok(()),
        }
    }

    #[cfg(test)]
    pub(crate) fn lookups(&self) -> usize {
        self.lookups.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) async fn account(&self, anon_id_hash: &str) -> Result<AnonAccountRecord> {
        #[cfg(test)]
        self.lookups
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        match &self.backend {
            Backend::Postgres(pg) => pg.account(anon_id_hash).await,
            Backend::Memory(mem) => Ok(mem.lock().await.account(anon_id_hash)),
        }
    }

    /// Records what a payment bought. Repeating a one-time pass changes nothing; repeating a
    /// subscription replaces its end date.
    pub(crate) async fn record_grant(&self, grant: Grant) -> Result<AnonAccountRecord> {
        match &self.backend {
            Backend::Postgres(pg) => with_timeout(pg.record_grant(&grant)).await,
            Backend::Memory(mem) => Ok(record_grant_in_memory(mem, grant).await),
        }
    }

    /// Records a subscription grant through the connection that owns `lock`, so losing the
    /// PostgreSQL advisory-lock session aborts the write instead of committing stale state.
    pub(crate) async fn record_grant_locked(
        &self,
        grant: Grant,
        lock: &mut SubscriptionLock,
    ) -> Result<AnonAccountRecord> {
        if grant.grant_id != lock.subscription_id() {
            return Err(anyhow!("subscription lock does not match grant"));
        }
        match &self.backend {
            Backend::Postgres(_) => {
                let pg = lock
                    .pg_mut()
                    .ok_or_else(|| anyhow!("missing PostgreSQL subscription lock"))?;
                let client = pg.begin_query()?;
                let record = with_timeout(write_grant(client, &grant)).await?;
                pg.finish_query();
                Ok(record)
            }
            Backend::Memory(mem) => Ok(record_grant_in_memory(mem, grant).await),
        }
    }

    /// The subscription currently paying for this account, if any.
    pub(crate) async fn active_subscription(&self, anon_id_hash: &str) -> Result<Option<String>> {
        let now = now_unix_secs() as i64;
        match &self.backend {
            Backend::Postgres(pg) => {
                pg.db
                    .in_time(DB_TIMEOUT, pg.active_subscription(anon_id_hash, now))
                    .await
            }
            Backend::Memory(mem) => Ok(mem
                .lock()
                .await
                .grants
                .values()
                .find(|g| {
                    g.anon_id_hash == anon_id_hash
                        && matches!(g.term, Term::Until { unix } if unix > now)
                })
                .map(|g| g.grant_id.clone())),
        }
    }

    /// Marks a payment as refunded and returns the accounts whose access changed.
    pub(crate) async fn record_refund(&self, payment_intent: &str) -> Result<Vec<String>> {
        match &self.backend {
            Backend::Postgres(pg) => with_timeout(pg.record_refund(payment_intent)).await,
            Backend::Memory(mem) => {
                let mut mem = mem.lock().await;
                mem.refunded.insert(payment_intent.to_string());
                let hashes: BTreeSet<String> = mem
                    .grants
                    .values()
                    .filter(|g| g.payment_intent.as_deref() == Some(payment_intent))
                    .map(|g| g.anon_id_hash.clone())
                    .collect();
                Ok(hashes.into_iter().collect())
            }
        }
    }
}

impl PgLedger {
    async fn ensure_schema(&self) -> Result<()> {
        self.schema
            .get_or_try_init(|| async {
                let mut client = self.db.connect().await?;
                let tx = begin_write(&mut client).await?;
                tx.batch_execute(SCHEMA_SQL)
                    .await
                    .context("failed to create billing tables")?;
                tx.commit().await.context("failed to create billing tables")
            })
            .await
            .copied()
    }

    async fn reader(&self) -> Result<Arc<SharedClient>> {
        self.ensure_schema().await?;
        self.db.shared().await
    }

    async fn account(&self, anon_id_hash: &str) -> Result<AnonAccountRecord> {
        let query = |hashes| self.db.in_time(LOOKUP_PATIENCE, self.accounts(hashes));
        self.lookups.ask(anon_id_hash.to_string(), query).await
    }

    async fn accounts(&self, hashes: Vec<String>) -> Result<HashMap<String, AnonAccountRecord>> {
        // Naming the types saves the round trips that would ask the database for them. Every new
        // tunnel waits for this answer.
        let rows = self
            .reader()
            .await?
            .query_typed(
                "SELECT anon_id_hash, plan_tier, EXTRACT(EPOCH FROM active_until)::BIGINT
                 FROM public.anon_accounts WHERE anon_id_hash = ANY($1)",
                &[(&hashes, Type::TEXT_ARRAY)],
            )
            .await?;
        let free = hashes.into_iter().map(|hash| {
            let account = AnonAccountRecord::free(&hash);
            (hash, account)
        });
        let mut accounts: HashMap<_, _> = free.collect();
        for row in rows {
            let hash: String = row.get(0);
            let account = AnonAccountRecord {
                anon_id_hash: hash.clone(),
                plan_tier: row.get(1),
                active_until_unix: row.get(2),
            };
            accounts.insert(hash, account);
        }
        Ok(accounts)
    }

    async fn active_subscription(&self, anon_id_hash: &str, now: i64) -> Result<Option<String>> {
        let row = self
            .reader()
            .await?
            .query_opt(
                "SELECT grant_id FROM public.pass_grants
                 WHERE anon_id_hash = $1 AND fixed_until > $2 AND grant_id LIKE 'sub\\_%'
                 ORDER BY fixed_until DESC LIMIT 1",
                &[&anon_id_hash, &now],
            )
            .await?;
        Ok(row.map(|row| row.get(0)))
    }

    async fn lock_subscription(&self, subscription_id: &str) -> Result<PgSubLock> {
        self.ensure_schema().await?;
        PgSubLock::acquire(&self.db, subscription_id).await
    }

    async fn record_grant(&self, grant: &Grant) -> Result<AnonAccountRecord> {
        self.ensure_schema().await?;
        let mut client = self.db.connect().await?;
        write_grant(&mut client, grant).await
    }

    async fn record_refund(&self, payment_intent: &str) -> Result<Vec<String>> {
        self.ensure_schema().await?;
        let mut client = self.db.connect().await?;
        let tx = begin_write(&mut client).await?;
        tx.execute(
            "INSERT INTO public.refunded_payments (payment_intent) VALUES ($1)
             ON CONFLICT DO NOTHING",
            &[&payment_intent],
        )
        .await?;
        let hashes: Vec<String> = tx
            .query(
                "SELECT DISTINCT anon_id_hash FROM public.pass_grants WHERE payment_intent = $1",
                &[&payment_intent],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        for hash in &hashes {
            refresh_account(&tx, hash).await?;
        }
        tx.commit().await?;
        Ok(hashes)
    }
}

async fn record_grant_in_memory(mem: &Mutex<MemoryLedger>, grant: Grant) -> AnonAccountRecord {
    let mut mem = mem.lock().await;
    let hash = grant.anon_id_hash.clone();
    match mem.grants.get_mut(&grant.grant_id) {
        Some(existing) => {
            if matches!(grant.term, Term::Until { .. }) {
                existing.term = grant.term;
            }
        }
        None => {
            mem.grants.insert(grant.grant_id.clone(), grant);
        }
    }
    mem.account(&hash)
}

async fn write_grant(client: &mut Client, grant: &Grant) -> Result<AnonAccountRecord> {
    let tx = begin_write(client).await?;
    let (duration_secs, fixed_until) = match grant.term {
        Term::Duration { secs } => (Some(secs), None),
        Term::Until { unix } => (None, Some(unix)),
    };
    // The WHERE clause keeps a repeated one-time pass from changing anything.
    tx.execute(
        "INSERT INTO public.pass_grants
            (grant_id, anon_id_hash, plan_tier, payment_intent, granted_at,
             duration_secs, fixed_until)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         ON CONFLICT (grant_id) DO UPDATE SET fixed_until = EXCLUDED.fixed_until
         WHERE pass_grants.fixed_until IS NOT NULL AND EXCLUDED.fixed_until IS NOT NULL",
        &[
            &grant.grant_id,
            &grant.anon_id_hash,
            &grant.plan_tier,
            &grant.payment_intent,
            &grant.granted_at,
            &duration_secs,
            &fixed_until,
        ],
    )
    .await?;
    let record = refresh_account(&tx, &grant.anon_id_hash).await?;
    tx.commit().await?;
    Ok(record)
}

async fn begin_write(client: &mut Client) -> Result<Transaction<'_>> {
    let tx = client.transaction().await?;
    // Bound every write transaction on the server side too, so even SIGKILL during a blocked row
    // lock cannot leave advisory locks held indefinitely in PostgreSQL, without loosening a
    // stricter timeout already configured on the server or connection.
    tx.execute(
        "SELECT set_config('statement_timeout', $1, true)
         FROM pg_settings
         WHERE name = 'statement_timeout'
           AND (setting::bigint = 0 OR setting::bigint > $1::bigint)",
        &[&DB_TIMEOUT.as_millis().to_string()],
    )
    .await?;
    tx.execute("SELECT pg_advisory_xact_lock($1)", &[&LEDGER_LOCK_ID])
        .await?;
    Ok(tx)
}

async fn refresh_account(tx: &Transaction<'_>, anon_id_hash: &str) -> Result<AnonAccountRecord> {
    let rows = tx
        .query(
            "SELECT grant_id, anon_id_hash, plan_tier, payment_intent, granted_at,
                    duration_secs, fixed_until
             FROM public.pass_grants g
             WHERE anon_id_hash = $1
               AND NOT EXISTS (
                   SELECT 1 FROM public.refunded_payments r
                   WHERE r.payment_intent = g.payment_intent)",
            &[&anon_id_hash],
        )
        .await?;
    let grants = rows.iter().map(grant_from_row).collect::<Result<_>>()?;
    let record = entitlement(anon_id_hash, grants);
    let until = record.active_until_unix.map(|u| u as f64);
    tx.execute(
        "INSERT INTO public.anon_accounts (anon_id_hash, plan_tier, active_until)
         VALUES ($1, $2, to_timestamp($3))
         ON CONFLICT (anon_id_hash) DO UPDATE SET
            plan_tier = EXCLUDED.plan_tier,
            active_until = EXCLUDED.active_until,
            updated_at = NOW()",
        &[&anon_id_hash, &record.plan_tier, &until],
    )
    .await?;
    Ok(record)
}

fn grant_from_row(row: &Row) -> Result<Grant> {
    let term = match (row.get(5), row.get(6)) {
        (Some(secs), None) => Term::Duration { secs },
        (None, Some(unix)) => Term::Until { unix },
        _ => return Err(anyhow!("pass_grants row has no usable term")),
    };
    Ok(Grant {
        grant_id: row.get(0),
        anon_id_hash: row.get(1),
        plan_tier: row.get(2),
        payment_intent: row.get(3),
        granted_at: row.get(4),
        term,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 86_400;

    fn pass(id: &str, granted_at: i64) -> Grant {
        Grant {
            grant_id: format!("cs_{id}"),
            anon_id_hash: "h".to_string(),
            plan_tier: "flight_pass".to_string(),
            payment_intent: Some(format!("pi_{id}")),
            granted_at,
            term: Term::Duration { secs: DAY },
        }
    }

    fn subscription(until: i64) -> Grant {
        Grant {
            grant_id: "sub_1".to_string(),
            plan_tier: "pro".to_string(),
            payment_intent: None,
            term: Term::Until { unix: until },
            ..pass("unused", 1)
        }
    }

    #[test]
    fn overlapping_passes_add_up_and_separate_passes_do_not() {
        let overlapping = entitlement("h", vec![pass("b", 1_100), pass("a", 1_000)]);
        assert_eq!(overlapping.active_until_unix, Some(1_000 + 2 * DAY));

        let separate = entitlement("h", vec![pass("a", 1_000), pass("b", 1_000 + 5 * DAY)]);
        assert_eq!(separate.active_until_unix, Some(1_000 + 6 * DAY));
    }

    #[test]
    fn ended_subscription_leaves_a_paid_pass_running() {
        let ended = entitlement("h", vec![subscription(0), pass("a", 1_000)]);
        assert_eq!(ended.plan_tier, "flight_pass");
        assert_eq!(ended.active_until_unix, Some(1_000 + DAY));
    }

    /// Runs the same story against memory and, when `SKYMUX_TEST_DATABASE_URL` is set, PostgreSQL.
    async fn exercise(make: impl Fn() -> Ledger, suffix: &str) {
        let now = now_unix_secs() as i64;
        let hash = format!("hash-{suffix}");
        let named = |id: &str| Grant {
            anon_id_hash: hash.clone(),
            ..pass(&format!("{id}_{suffix}"), now)
        };
        let ledger = make();
        let first = ledger.record_grant(named("a")).await.unwrap();
        assert_eq!(first.active_until_unix, Some(now + DAY));

        // Twenty simultaneous deliveries of the same two payments still buy exactly two days.
        let ledger = Arc::new(ledger);
        let mut tasks = Vec::new();
        for i in 0..20 {
            let ledger = ledger.clone();
            let grant = named(if i % 2 == 0 { "a" } else { "b" });
            tasks.push(tokio::spawn(
                async move { ledger.record_grant(grant).await },
            ));
        }
        for task in tasks {
            task.await.unwrap().unwrap();
        }
        let both = ledger.account(&hash).await.unwrap();
        assert_eq!(both.active_until_unix, Some(now + 2 * DAY));

        // Refunding one leaves the other, and replaying the refunded one changes nothing.
        let refunded = format!("pi_a_{suffix}");
        assert_eq!(
            ledger.record_refund(&refunded).await.unwrap(),
            vec![hash.clone()]
        );
        let replayed = ledger.record_grant(named("a")).await.unwrap();
        assert_eq!(replayed.active_until_unix, Some(now + DAY));

        // A refund that arrives before its grant still wins.
        ledger
            .record_refund(&format!("pi_c_{suffix}"))
            .await
            .unwrap();
        let late = ledger.record_grant(named("c")).await.unwrap();
        assert_eq!(late.active_until_unix, Some(now + DAY));

        // A subscription is found while it runs, and its end date can move both ways.
        assert_eq!(ledger.active_subscription(&hash).await.unwrap(), None);
        let monthly = |until: i64| Grant {
            grant_id: format!("sub_{suffix}"),
            anon_id_hash: hash.clone(),
            ..subscription(until)
        };
        let renewed = ledger.record_grant(monthly(now + 30 * DAY)).await.unwrap();
        assert_eq!(renewed.plan_tier, "pro");
        assert_eq!(renewed.active_until_unix, Some(now + 30 * DAY));
        assert_eq!(
            ledger.active_subscription(&hash).await.unwrap(),
            Some(format!("sub_{suffix}"))
        );
        let ended = ledger.record_grant(monthly(0)).await.unwrap();
        assert_eq!(ended, late);
        assert_eq!(ledger.active_subscription(&hash).await.unwrap(), None);

        if ledger.is_durable() {
            let restarted = make();
            assert_eq!(restarted.account(&hash).await.unwrap(), late);
        }
    }

    #[tokio::test]
    async fn memory_ledger_is_idempotent_and_honours_refunds() {
        exercise(|| Ledger::new(None), "mem").await;
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL: set SKYMUX_TEST_DATABASE_URL and run with --ignored"]
    async fn postgres_ledger_is_idempotent_and_survives_restart() {
        let url = std::env::var("SKYMUX_TEST_DATABASE_URL").expect("SKYMUX_TEST_DATABASE_URL");
        let suffix = format!("{}_{}", std::process::id(), now_unix_secs());

        // A pass sold by the previous version is carried over.
        let old = Ledger::new(Some(url.clone()));
        old.ensure_ready().await.unwrap();
        let Backend::Postgres(pg) = &old.backend else {
            unreachable!()
        };
        let legacy = format!("legacy-{suffix}");
        pg.db
            .connect()
            .await
            .unwrap()
            .execute(
                "INSERT INTO public.anon_accounts
                    (anon_id_hash, plan_tier, active_until, stripe_session_id)
                 VALUES ($1, 'flight_pass', NOW() + INTERVAL '5 hours', $2)",
                &[&legacy, &format!("cs_{legacy}")],
            )
            .await
            .unwrap();
        let before = old.account(&legacy).await.unwrap();
        let upgraded = Ledger::new(Some(url.clone()));
        let replay = upgraded
            .record_grant(Grant {
                grant_id: format!("cs_{legacy}"),
                anon_id_hash: legacy.clone(),
                ..pass("legacy", now_unix_secs() as i64)
            })
            .await
            .unwrap();
        assert_eq!(replay, before);

        exercise(|| Ledger::new(Some(url.clone())), &suffix).await;
    }
}
