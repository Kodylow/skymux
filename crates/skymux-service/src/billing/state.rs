//! What the shop keeps while it runs: its ledger, its way to Stripe, and what it checked recently.

use super::code::hash_anon_code;
use super::ledger::{AnonAccountRecord, Ledger};
use super::stripe_client::{StripeApi, StripePlanPrice};
use anyhow::{anyhow, Result};
use futures_util::future::{BoxFuture, Shared};
use ring::rand::{SecureRandom, SystemRandom};
use skymux_net::PerIpRateLimiter;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

const ACTIVE_CACHE_TTL_SECS: u64 = 30;
/// Short, so a buyer who tried to connect just before paying is let in quickly afterwards.
const INACTIVE_CACHE_TTL_SECS: u64 = 5;
const MAX_CACHED_CODES: usize = 4096;

const BILLING_WRITE_RATE_WINDOW_SECS: u64 = 60;
const BILLING_WRITE_RATE_MAX_REQS: usize = 20;
/// Status checks are cheaper, and the apps poll them while the buyer is paying.
const BILLING_READ_RATE_MAX_REQS: usize = 120;
const BILLING_WRITE_RATE_MAX_TRACKED_IPS: usize = 2048;

#[derive(Debug, Default)]
pub(crate) struct CachedPlans {
    pub(crate) fetched_at_unix: u64,
    pub(crate) plans: Vec<StripePlanPrice>,
}

/// What is known about a pass right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Access {
    Active,
    Inactive,
    /// The database didn't answer.
    Unknown,
}

impl Access {
    pub(super) fn known(is_active: bool) -> Self {
        if is_active {
            Self::Active
        } else {
            Self::Inactive
        }
    }
}

/// A recently fetched account record.
#[derive(Clone)]
pub(super) struct CachedAccount {
    pub(super) record: AnonAccountRecord,
    pub(super) cached_at: u64,
}

/// Outcome of a shared account lookup.
#[derive(Clone)]
pub(super) enum LookupOutcome {
    Found(AnonAccountRecord),
    Failed(Arc<str>),
    /// A payment or refund superseded this read. Waiters need the current account.
    Invalidated,
}

#[derive(Default)]
pub(crate) struct AccessCache {
    /// `anon_id_hash -> cached account record`
    pub(super) entries: HashMap<String, CachedAccount>,
    /// Lookups in progress, each with a number that tells it from a later one for the same hash.
    pub(super) lookups: HashMap<String, (u64, Shared<BoxFuture<'static, LookupOutcome>>)>,
    pub(super) next_lookup: u64,
}

impl AccessCache {
    pub(super) fn fresh(&self, hash: &str, now: u64) -> Option<AnonAccountRecord> {
        let entry = self.entries.get(hash)?;
        let active = entry
            .record
            .active_until_unix
            .is_some_and(|until| until > now as i64);
        let ttl = if active {
            ACTIVE_CACHE_TTL_SECS
        } else {
            INACTIVE_CACHE_TTL_SECS
        };
        (now.saturating_sub(entry.cached_at) < ttl).then(|| entry.record.clone())
    }

    pub(super) fn insert(&mut self, record: AnonAccountRecord, now: u64) {
        if self.entries.len() >= MAX_CACHED_CODES {
            // Made-up codes must not push out paying ones.
            self.entries.retain(|_, entry| {
                entry
                    .record
                    .active_until_unix
                    .is_some_and(|until| until > now as i64)
            });
            if self.entries.len() >= MAX_CACHED_CODES {
                self.entries.clear();
            }
        }
        self.entries.insert(
            record.anon_id_hash.clone(),
            CachedAccount {
                record,
                cached_at: now,
            },
        );
    }
}

pub struct BillingService {
    pub(crate) rng: SystemRandom,
    pub(crate) ledger: Ledger,
    pub(crate) stripe: StripeApi,
    pub(crate) plans_cache: Mutex<CachedPlans>,
    /// Singleflight lock preventing concurrent cold-start calls from creating duplicate Stripe products.
    pub(crate) seed_lock: Mutex<()>,
    /// Recently checked passes, so a client opening a dozen connections costs one query.
    pub(crate) access_cache: std::sync::Mutex<AccessCache>,
    /// Relay connections currently open per account hash.
    pub(crate) open_connections: std::sync::Mutex<HashMap<String, usize>>,
    /// Per-IP sliding-window limiter for billing write endpoints (prevents DB/Stripe spam).
    pub(crate) write_rate_limit: PerIpRateLimiter,
    pub(crate) read_rate_limit: PerIpRateLimiter,
}

impl BillingService {
    pub fn new_from_env() -> Arc<Self> {
        Arc::new(Self::new_with_db_url(crate::db::url_from_env()))
    }

    pub(crate) fn new_with_db_url(db_url: Option<String>) -> Self {
        Self {
            rng: SystemRandom::new(),
            ledger: Ledger::new(db_url),
            stripe: StripeApi::Live,
            plans_cache: Mutex::new(CachedPlans::default()),
            seed_lock: Mutex::new(()),
            access_cache: std::sync::Mutex::default(),
            open_connections: std::sync::Mutex::default(),
            write_rate_limit: PerIpRateLimiter::new(
                BILLING_WRITE_RATE_MAX_REQS,
                Duration::from_secs(BILLING_WRITE_RATE_WINDOW_SECS),
                BILLING_WRITE_RATE_MAX_TRACKED_IPS,
            ),
            read_rate_limit: PerIpRateLimiter::new(
                BILLING_READ_RATE_MAX_REQS,
                Duration::from_secs(BILLING_WRITE_RATE_WINDOW_SECS),
                BILLING_WRITE_RATE_MAX_TRACKED_IPS,
            ),
        }
    }

    /// Creates the billing tables. Failure is not fatal: they are created on first use instead,
    /// and checkout stays closed until the database answers.
    pub async fn ensure_schema(&self) -> Result<()> {
        self.ledger.ensure_ready().await
    }

    /// Generate a 128-bit random Mullvad-style anonymous account code.
    /// Returns `(raw_code, sha256_hex_hash)`. Never log or persist `raw_code`.
    pub fn generate_anon_code(&self) -> Result<(String, String)> {
        let mut raw = [0u8; 16];
        self.rng
            .fill(&mut raw)
            .map_err(|_| anyhow!("CSPRNG failed generating anonymous account code"))?;
        let hex_upper: String = raw.iter().map(|b| format!("{b:02X}")).collect();
        let groups: Vec<&str> = hex_upper
            .as_bytes()
            .chunks(4)
            .filter_map(|c| std::str::from_utf8(c).ok())
            .collect();
        let code = format!("SKYMUX-{}", groups.join("-"));
        let hash = hash_anon_code(&code);
        Ok((code, hash))
    }
}
