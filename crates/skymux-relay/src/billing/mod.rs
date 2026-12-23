//! Pure-Rust, zero-PII anonymous billing backed by Stripe REST API + PostgreSQL.
//!
//! Privacy architecture (Mullvad-style):
//! - Clients hold a 128-bit random account code (`SKYMUX-XXXX-...`) locally.
//! - SkyMux never stores or logs emails, names, IP addresses, or raw account codes.
//! - PostgreSQL stores `SHA-256(normalized_code)`, the plan and expiry, and the Stripe session,
//!   subscription, and payment IDs needed to honour refunds. See `ledger`.
//! - Stripe itself collects the buyer's payment details, and its dashboard links them to the
//!   account hash through Checkout metadata.
//! - Stripe credentials are read for each use and never cached.
//!
//! Selling with a live key requires `DATABASE_URL` and a Stripe webhook secret
//! (`STRIPE_WEBHOOK_SECRET`); checkout stays closed without them. A public Replit deployment also
//! refuses test keys unless `SKYMUX_ALLOW_TEST_PAYMENTS=1`. `SKYMUX_PUBLIC_ORIGIN` fixes the
//! `https://` site that buyers return to.

mod accounts;
mod checkout;
#[cfg(test)]
mod fake_stripe;
mod http;
mod ledger;
mod stripe_client;
mod webhook;

pub use accounts::{hash_anon_code, is_valid_anon_code_format, PassLease};
pub use http::{handle_billing_request, is_billing_path};
pub use ledger::AnonAccountRecord;
pub use stripe_client::{verify_stripe_signature, StripePlanPrice};

use accounts::AccessCache;
use anyhow::{anyhow, Result};
use checkout::CachedPlans;
use ledger::Ledger;
use ring::rand::{SecureRandom, SystemRandom};
use skymux_proto::security::PerIpRateLimiter;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use stripe_client::StripeApi;
use tokio::sync::Mutex;

const BILLING_WRITE_RATE_WINDOW_SECS: u64 = 60;
const BILLING_WRITE_RATE_MAX_REQS: usize = 20;
/// Status checks are cheaper, and the apps poll them while the buyer is paying.
const BILLING_READ_RATE_MAX_REQS: usize = 120;
const BILLING_WRITE_RATE_MAX_TRACKED_IPS: usize = 2048;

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
        let db_url = std::env::var("DATABASE_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        Arc::new(Self::new_with_db_url(db_url))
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

pub(crate) fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
