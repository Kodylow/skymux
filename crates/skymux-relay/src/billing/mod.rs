//! Pure-Rust, zero-PII anonymous billing backed by Stripe REST API + PostgreSQL.
//!
//! Privacy architecture (Mullvad-style):
//! - Clients hold a 128-bit random account code (`SKYMUX-XXXX-...`) locally.
//! - SkyMux NEVER stores emails, names, IP addresses, or raw account codes.
//! - PostgreSQL (`public.anon_accounts`) stores ONLY `SHA-256(normalized_code)`,
//!   the active `plan_tier`, `active_until`, and opaque Stripe session/subscription IDs.
//! - Stripe credentials are fetched dynamically from the Replit Connector API (never cached).

mod accounts;
mod checkout;
mod http;
mod stripe_client;

pub use accounts::{hash_anon_code, is_valid_anon_code_format, AnonAccountRecord};
pub use http::{handle_billing_request, is_billing_path};
pub use stripe_client::{verify_stripe_signature, StripePlanPrice};

use anyhow::{anyhow, Result};
use checkout::CachedPlans;
use ring::rand::{SecureRandom, SystemRandom};
use skymux_proto::security::PerIpRateLimiter;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

const BILLING_WRITE_RATE_WINDOW_SECS: u64 = 60;
const BILLING_WRITE_RATE_MAX_REQS: usize = 20;
const BILLING_WRITE_RATE_MAX_TRACKED_IPS: usize = 2048;

pub struct BillingService {
    pub(crate) rng: SystemRandom,
    pub(crate) db_url: Option<String>,
    pub(crate) mem_fallback: Mutex<HashMap<String, AnonAccountRecord>>,
    pub(crate) plans_cache: Mutex<CachedPlans>,
    /// Singleflight lock preventing concurrent cold-start calls from creating duplicate Stripe products.
    pub(crate) seed_lock: Mutex<()>,
    /// Short-TTL cache of `anon_id_hash -> (active_until_unix, cached_at_unix)` to avoid opening
    /// 8 simultaneous PostgreSQL TLS connections when an 8-carrier client connects.
    pub(crate) active_token_cache: Mutex<HashMap<String, (i64, u64)>>,
    /// Per-IP sliding-window limiter for billing write endpoints (prevents DB/Stripe spam).
    pub(crate) write_rate_limit: PerIpRateLimiter,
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
            db_url,
            mem_fallback: Mutex::new(HashMap::new()),
            plans_cache: Mutex::new(CachedPlans::default()),
            seed_lock: Mutex::new(()),
            active_token_cache: Mutex::new(HashMap::new()),
            write_rate_limit: PerIpRateLimiter::new(
                BILLING_WRITE_RATE_MAX_REQS,
                Duration::from_secs(BILLING_WRITE_RATE_WINDOW_SECS),
                BILLING_WRITE_RATE_MAX_TRACKED_IPS,
            ),
        }
    }

    pub async fn check_write_rate_limit(&self, peer_ip: std::net::IpAddr) -> bool {
        self.write_rate_limit.check_and_record(peer_ip).is_ok()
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
