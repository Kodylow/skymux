//! Pure-Rust, zero-PII anonymous billing backed by Stripe REST API + PostgreSQL.
//!
//! Privacy architecture (Mullvad-style):
//! - Clients hold a 128-bit random account code (`SKYMUX-XXXX-...`) locally.
//! - SkyMux NEVER stores emails, names, IP addresses, or raw account codes.
//! - PostgreSQL (`public.anon_accounts`) stores ONLY `SHA-256(normalized_code)`,
//!   the active `plan_tier`, `active_until`, and opaque Stripe session/subscription IDs.
//! - Stripe credentials are fetched dynamically from the Replit Connector API (never cached).

use anyhow::{anyhow, Context, Result};
use ring::digest::{digest, SHA256};
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use rustls_pki_types::ServerName;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio_postgres::NoTls;
use tokio_rustls::TlsConnector;
use tracing::{info, warn};

const CONNECTOR_TIMEOUT_SECS: u64 = 12;
const STRIPE_API_TIMEOUT_SECS: u64 = 15;
const WEBHOOK_TOLERANCE_SECS: i64 = 300;
const PLANS_CACHE_TTL_SECS: u64 = 120;
const ACTIVE_TOKEN_CACHE_TTL_SECS: u64 = 30;
const BILLING_WRITE_RATE_WINDOW_SECS: u64 = 60;
const BILLING_WRITE_RATE_MAX_REQS: usize = 20;

#[derive(Debug, Clone)]
pub struct AnonAccountRecord {
    pub anon_id_hash: String,
    pub plan_tier: String,
    pub active_until_unix: Option<i64>,
    pub stripe_session_id: Option<String>,
    pub stripe_subscription_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct StripePlanPrice {
    pub price_id: String,
    pub product_id: String,
    pub name: String,
    pub description: String,
    pub unit_amount: i64,
    pub currency: String,
    pub is_recurring: bool,
    pub interval: Option<String>,
    pub plan_tier: String,
    pub duration_hours: u64,
}

impl StripePlanPrice {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "price_id": self.price_id,
            "product_id": self.product_id,
            "name": self.name,
            "description": self.description,
            "unit_amount": self.unit_amount,
            "currency": self.currency,
            "is_recurring": self.is_recurring,
            "interval": self.interval,
            "plan_tier": self.plan_tier,
            "duration_hours": self.duration_hours,
        })
    }
}

#[derive(Debug, Clone)]
struct StripeCredentials {
    secret_key: String,
    webhook_secret: Option<String>,
}

#[derive(Debug, Default)]
struct CachedPlans {
    fetched_at_unix: u64,
    plans: Vec<StripePlanPrice>,
}

pub struct BillingService {
    rng: SystemRandom,
    db_url: Option<String>,
    mem_fallback: Mutex<HashMap<String, AnonAccountRecord>>,
    plans_cache: Mutex<CachedPlans>,
    /// Singleflight lock preventing concurrent cold-start calls from creating duplicate Stripe products.
    seed_lock: Mutex<()>,
    /// Short-TTL cache of `anon_id_hash -> (active_until_unix, cached_at_unix)` to avoid opening
    /// 8 simultaneous PostgreSQL TLS connections when an 8-carrier client connects.
    active_token_cache: Mutex<HashMap<String, (i64, u64)>>,
    /// Per-IP sliding-window timestamps for billing write endpoints (prevents DB/Stripe spam).
    write_rate_limit: Mutex<HashMap<std::net::IpAddr, Vec<u64>>>,
}

impl BillingService {
    pub fn new_from_env() -> Arc<Self> {
        let db_url = std::env::var("DATABASE_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        Arc::new(Self {
            rng: SystemRandom::new(),
            db_url,
            mem_fallback: Mutex::new(HashMap::new()),
            plans_cache: Mutex::new(CachedPlans::default()),
            seed_lock: Mutex::new(()),
            active_token_cache: Mutex::new(HashMap::new()),
            write_rate_limit: Mutex::new(HashMap::new()),
        })
    }

    pub async fn check_write_rate_limit(&self, peer_ip: std::net::IpAddr) -> bool {
        let now = now_unix_secs();
        let cutoff = now.saturating_sub(BILLING_WRITE_RATE_WINDOW_SECS);
        let mut map = self.write_rate_limit.lock().await;
        if map.len() >= 2048 {
            map.retain(|_, v| {
                v.retain(|&ts| ts >= cutoff);
                !v.is_empty()
            });
        }
        let entries = map.entry(peer_ip).or_default();
        entries.retain(|&ts| ts >= cutoff);
        if entries.len() >= BILLING_WRITE_RATE_MAX_REQS {
            return false;
        }
        entries.push(now);
        true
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

    async fn connect_pg(&self) -> Result<Option<tokio_postgres::Client>> {
        let Some(url) = self.db_url.as_deref() else {
            return Ok(None);
        };
        let use_tls = !url.contains("sslmode=disable");
        if use_tls {
            let tls_cfg = build_rustls_client_config();
            let tls = tokio_postgres_rustls::MakeRustlsConnect::new(tls_cfg);
            let (client, conn) = tokio_postgres::connect(url, tls)
                .await
                .context("PostgreSQL TLS connect failed")?;
            tokio::spawn(async move {
                if let Err(e) = conn.await {
                    warn!(error = %e, "postgres TLS connection ended");
                }
            });
            Ok(Some(client))
        } else {
            let (client, conn) = tokio_postgres::connect(url, NoTls)
                .await
                .context("PostgreSQL connect failed")?;
            tokio::spawn(async move {
                if let Err(e) = conn.await {
                    warn!(error = %e, "postgres connection ended");
                }
            });
            Ok(Some(client))
        }
    }

    pub async fn ensure_schema(&self) -> Result<()> {
        let Some(client) = self.connect_pg().await? else {
            return Ok(());
        };
        client
            .batch_execute(
                "CREATE TABLE IF NOT EXISTS public.anon_accounts (
                    anon_id_hash TEXT PRIMARY KEY,
                    plan_tier TEXT NOT NULL DEFAULT 'free',
                    active_until TIMESTAMPTZ,
                    stripe_session_id TEXT,
                    stripe_subscription_id TEXT,
                    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
                );",
            )
            .await
            .context("failed to ensure public.anon_accounts table")?;
        Ok(())
    }

    pub async fn create_or_touch_anon_account(&self, anon_id_hash: &str) -> Result<AnonAccountRecord> {
        if let Some(client) = self.connect_pg().await? {
            let row = client
                .query_one(
                    "INSERT INTO public.anon_accounts (anon_id_hash)
                     VALUES ($1)
                     ON CONFLICT (anon_id_hash) DO UPDATE SET updated_at = NOW()
                     RETURNING anon_id_hash, plan_tier,
                               EXTRACT(EPOCH FROM active_until)::BIGINT AS active_until_unix,
                               stripe_session_id, stripe_subscription_id",
                    &[&anon_id_hash],
                )
                .await?;
            return Ok(AnonAccountRecord {
                anon_id_hash: row.get(0),
                plan_tier: row.get(1),
                active_until_unix: row.get(2),
                stripe_session_id: row.get(3),
                stripe_subscription_id: row.get(4),
            });
        }

        let mut map = self.mem_fallback.lock().await;
        let rec = map
            .entry(anon_id_hash.to_string())
            .or_insert_with(|| AnonAccountRecord {
                anon_id_hash: anon_id_hash.to_string(),
                plan_tier: "free".to_string(),
                active_until_unix: None,
                stripe_session_id: None,
                stripe_subscription_id: None,
            });
        Ok(rec.clone())
    }

    pub async fn get_anon_account(&self, anon_id_hash: &str) -> Result<Option<AnonAccountRecord>> {
        if let Some(client) = self.connect_pg().await? {
            let opt = client
                .query_opt(
                    "SELECT anon_id_hash, plan_tier,
                            EXTRACT(EPOCH FROM active_until)::BIGINT AS active_until_unix,
                            stripe_session_id, stripe_subscription_id
                     FROM public.anon_accounts
                     WHERE anon_id_hash = $1",
                    &[&anon_id_hash],
                )
                .await?;
            return Ok(opt.map(|row| AnonAccountRecord {
                anon_id_hash: row.get(0),
                plan_tier: row.get(1),
                active_until_unix: row.get(2),
                stripe_session_id: row.get(3),
                stripe_subscription_id: row.get(4),
            }));
        }

        let map = self.mem_fallback.lock().await;
        Ok(map.get(anon_id_hash).cloned())
    }

    /// Returns `true` if `raw_token` is a `SKYMUX-...` anonymous account code with an active paid plan.
    pub async fn is_active_anon_token(&self, raw_token: &str) -> bool {
        let trimmed = raw_token.trim();
        if !trimmed.to_ascii_uppercase().starts_with("SKYMUX-") || trimmed.len() < 16 {
            return false;
        }
        let hash = hash_anon_code(trimmed);
        let now_u64 = now_unix_secs();
        let now = now_u64 as i64;
        {
            let cache = self.active_token_cache.lock().await;
            if let Some(&(active_until, cached_at)) = cache.get(&hash) {
                if now_u64.saturating_sub(cached_at) < ACTIVE_TOKEN_CACHE_TTL_SECS {
                    return active_until > now;
                }
            }
        }
        match self.get_anon_account(&hash).await {
            Ok(Some(rec)) => {
                let until = rec.active_until_unix.unwrap_or(0);
                let mut cache = self.active_token_cache.lock().await;
                if cache.len() >= 1024 {
                    cache.clear();
                }
                cache.insert(hash, (until, now_u64));
                until > now
            }
            _ => false,
        }
    }

    pub async fn revoke_anon_plan(&self, anon_id_hash: &str) -> Result<()> {
        {
            let mut cache = self.active_token_cache.lock().await;
            cache.remove(anon_id_hash);
        }
        if let Some(client) = self.connect_pg().await? {
            client
                .execute(
                    "UPDATE public.anon_accounts
                     SET plan_tier = 'free', active_until = NOW(), updated_at = NOW()
                     WHERE anon_id_hash = $1",
                    &[&anon_id_hash],
                )
                .await?;
            return Ok(());
        }
        let mut map = self.mem_fallback.lock().await;
        if let Some(rec) = map.get_mut(anon_id_hash) {
            rec.plan_tier = "free".to_string();
            rec.active_until_unix = Some(now_unix_secs() as i64);
        }
        Ok(())
    }

    pub async fn activate_anon_plan(
        &self,
        anon_id_hash: &str,
        plan_tier: &str,
        active_until_unix: i64,
        stripe_session_id: Option<&str>,
        stripe_subscription_id: Option<&str>,
    ) -> Result<AnonAccountRecord> {
        if let Some(client) = self.connect_pg().await? {
            let until_f64 = active_until_unix as f64;
            let row = client
                .query_one(
                    "INSERT INTO public.anon_accounts (
                        anon_id_hash, plan_tier, active_until,
                        stripe_session_id, stripe_subscription_id, updated_at
                     )
                     VALUES ($1, $2, to_timestamp($3), $4, $5, NOW())
                     ON CONFLICT (anon_id_hash) DO UPDATE SET
                        plan_tier = EXCLUDED.plan_tier,
                        active_until = GREATEST(
                            COALESCE(public.anon_accounts.active_until, NOW()),
                            EXCLUDED.active_until
                        ),
                        stripe_session_id = COALESCE(EXCLUDED.stripe_session_id, public.anon_accounts.stripe_session_id),
                        stripe_subscription_id = COALESCE(EXCLUDED.stripe_subscription_id, public.anon_accounts.stripe_subscription_id),
                        updated_at = NOW()
                     RETURNING anon_id_hash, plan_tier,
                               EXTRACT(EPOCH FROM active_until)::BIGINT AS active_until_unix,
                               stripe_session_id, stripe_subscription_id",
                    &[
                        &anon_id_hash,
                        &plan_tier,
                        &until_f64,
                        &stripe_session_id,
                        &stripe_subscription_id,
                    ],
                )
                .await?;
            return Ok(AnonAccountRecord {
                anon_id_hash: row.get(0),
                plan_tier: row.get(1),
                active_until_unix: row.get(2),
                stripe_session_id: row.get(3),
                stripe_subscription_id: row.get(4),
            });
        }

        let mut map = self.mem_fallback.lock().await;
        let now = now_unix_secs() as i64;
        let rec = map
            .entry(anon_id_hash.to_string())
            .or_insert_with(|| AnonAccountRecord {
                anon_id_hash: anon_id_hash.to_string(),
                plan_tier: "free".to_string(),
                active_until_unix: None,
                stripe_session_id: None,
                stripe_subscription_id: None,
            });
        rec.plan_tier = plan_tier.to_string();
        let prev = rec.active_until_unix.unwrap_or(now);
        rec.active_until_unix = Some(prev.max(active_until_unix));
        if let Some(sid) = stripe_session_id {
            rec.stripe_session_id = Some(sid.to_string());
        }
        if let Some(sub) = stripe_subscription_id {
            rec.stripe_subscription_id = Some(sub.to_string());
        }
        Ok(rec.clone())
    }

    /// List active SkyMux plans directly from Stripe (idempotently seeding Flight Pass & Pro Relay if absent).
    pub async fn list_or_seed_plans(&self, force_refresh: bool) -> Result<Vec<StripePlanPrice>> {
        let now = now_unix_secs();
        if !force_refresh {
            let cache = self.plans_cache.lock().await;
            if !cache.plans.is_empty() && now.saturating_sub(cache.fetched_at_unix) < PLANS_CACHE_TTL_SECS {
                return Ok(cache.plans.clone());
            }
        }

        // Singleflight lock so concurrent cold-start requests never seed duplicate Stripe products.
        let _seed_guard = self.seed_lock.lock().await;
        if !force_refresh {
            let cache = self.plans_cache.lock().await;
            if !cache.plans.is_empty() && now.saturating_sub(cache.fetched_at_unix) < PLANS_CACHE_TTL_SECS {
                return Ok(cache.plans.clone());
            }
        }

        let creds = fetch_stripe_credentials().await?;
        let mut plans = fetch_active_skymux_plans(&creds.secret_key).await?;

        let has_flight_pass = plans.iter().any(|p| p.plan_tier == "flight_pass");
        let has_pro = plans.iter().any(|p| p.plan_tier == "pro");

        if !has_flight_pass {
            info!("seeding Stripe product: SkyMux Flight Pass ($4.99 / 24h)");
            let prod = stripe_post_form(
                &creds.secret_key,
                "/v1/products",
                &[
                    ("name", "SkyMux Flight Pass"),
                    (
                        "description",
                        "24-hour full-speed cabin Wi-Fi relay pass. Zero email, zero account PII.",
                    ),
                    ("metadata[plan_tier]", "flight_pass"),
                    ("metadata[duration_hours]", "24"),
                    ("metadata[zero_pii]", "true"),
                ],
            )
            .await?;
            if let Some(prod_id) = prod.get("id").and_then(|v| v.as_str()) {
                let _ = stripe_post_form(
                    &creds.secret_key,
                    "/v1/prices",
                    &[
                        ("product", prod_id),
                        ("unit_amount", "499"),
                        ("currency", "usd"),
                    ],
                )
                .await?;
            }
        }

        if !has_pro {
            info!("seeding Stripe product: SkyMux Pro Relay ($14.99 / month)");
            let prod = stripe_post_form(
                &creds.secret_key,
                "/v1/products",
                &[
                    ("name", "SkyMux Pro Relay"),
                    (
                        "description",
                        "Unlimited flights with priority GEO/LEO relay. Zero-PII anonymous token.",
                    ),
                    ("metadata[plan_tier]", "pro"),
                    ("metadata[duration_hours]", "744"),
                    ("metadata[zero_pii]", "true"),
                ],
            )
            .await?;
            if let Some(prod_id) = prod.get("id").and_then(|v| v.as_str()) {
                let _ = stripe_post_form(
                    &creds.secret_key,
                    "/v1/prices",
                    &[
                        ("product", prod_id),
                        ("unit_amount", "1499"),
                        ("currency", "usd"),
                        ("recurring[interval]", "month"),
                    ],
                )
                .await?;
            }
        }

        if !has_flight_pass || !has_pro {
            plans = fetch_active_skymux_plans(&creds.secret_key).await?;
        }

        plans.sort_by_key(|p| p.unit_amount);
        let mut cache = self.plans_cache.lock().await;
        cache.fetched_at_unix = now;
        cache.plans = plans.clone();
        Ok(plans)
    }

    pub async fn create_anonymous_checkout(
        &self,
        anon_id_hash: &str,
        price_id: &str,
        origin: &str,
    ) -> Result<(String, String)> {
        let plans = self.list_or_seed_plans(false).await?;
        let plan = plans
            .iter()
            .find(|p| p.price_id == price_id)
            .ok_or_else(|| anyhow!("Selected plan price not found"))?;

        self.create_or_touch_anon_account(anon_id_hash).await?;

        let creds = fetch_stripe_credentials().await?;
        let mode = if plan.is_recurring {
            "subscription"
        } else {
            "payment"
        };
        let duration_str = plan.duration_hours.to_string();
        let success_url = format!("{origin}/checkout/success?session_id={{CHECKOUT_SESSION_ID}}");
        let cancel_url = format!("{origin}/pricing?canceled=1");

        let mut form: Vec<(&str, &str)> = vec![
            ("mode", mode),
            ("line_items[0][price]", price_id),
            ("line_items[0][quantity]", "1"),
            ("client_reference_id", anon_id_hash),
            ("metadata[anon_id_hash]", anon_id_hash),
            ("metadata[plan_tier]", &plan.plan_tier),
            ("metadata[duration_hours]", &duration_str),
            ("metadata[zero_pii]", "true"),
            ("success_url", &success_url),
            ("cancel_url", &cancel_url),
        ];
        if plan.is_recurring {
            form.push(("subscription_data[metadata][anon_id_hash]", anon_id_hash));
            form.push(("subscription_data[metadata][plan_tier]", &plan.plan_tier));
            form.push(("subscription_data[metadata][zero_pii]", "true"));
        } else {
            form.push(("customer_creation", "if_required"));
        }

        let session = stripe_post_form(&creds.secret_key, "/v1/checkout/sessions", &form).await?;
        let url = session
            .get("url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("Stripe Checkout response missing url"))?
            .to_string();
        let session_id = session
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        Ok((url, session_id))
    }

    pub async fn verify_and_activate_session(&self, session_id: &str) -> Result<AnonAccountRecord> {
        if !session_id.starts_with("cs_")
            || !session_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return Err(anyhow!("Invalid Stripe session_id"));
        }
        let creds = fetch_stripe_credentials().await?;
        let path = format!("/v1/checkout/sessions/{session_id}?expand[]=subscription");
        let session = stripe_get_json(&creds.secret_key, &path).await?;
        self.apply_checkout_session_object(&session).await
    }

    async fn apply_checkout_session_object(
        &self,
        session: &serde_json::Value,
    ) -> Result<AnonAccountRecord> {
        let payment_status = session
            .get("payment_status")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !matches!(payment_status, "paid" | "no_payment_required") {
            return Err(anyhow!(
                "Payment not completed yet (payment_status={payment_status})"
            ));
        }

        let anon_id_hash = session
            .pointer("/metadata/anon_id_hash")
            .and_then(|v| v.as_str())
            .or_else(|| session.get("client_reference_id").and_then(|v| v.as_str()))
            .ok_or_else(|| anyhow!("Checkout session missing anon_id_hash"))?;

        if !is_valid_sha256_hex(anon_id_hash) {
            return Err(anyhow!("Invalid anon_id_hash in Stripe session"));
        }

        let plan_tier = session
            .pointer("/metadata/plan_tier")
            .and_then(|v| v.as_str())
            .unwrap_or("flight_pass");
        let duration_hours: u64 = session
            .pointer("/metadata/duration_hours")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse().ok())
            .unwrap_or(24)
            .clamp(1, 24 * 366);

        let now = now_unix_secs() as i64;
        // Anchor one-time pass expiry to Stripe's immutable `created` timestamp so replaying
        // `/api/billing/claim-session` is strictly idempotent and can never extend a pass for free.
        let base_ts = session
            .get("created")
            .and_then(|v| v.as_i64())
            .filter(|&ts| ts > 0 && ts <= now.saturating_add(300))
            .unwrap_or(now);
        let mut active_until = base_ts.saturating_add((duration_hours as i64).saturating_mul(3600));
        let mut sub_id: Option<String> = None;

        if let Some(sub_val) = session.get("subscription") {
            if let Some(s) = sub_val.as_str() {
                sub_id = Some(s.to_string());
            } else if let Some(obj) = sub_val.as_object() {
                if let Some(id) = obj.get("id").and_then(|v| v.as_str()) {
                    sub_id = Some(id.to_string());
                }
                if let Some(end) = obj.get("current_period_end").and_then(|v| v.as_i64()) {
                    if end > now {
                        active_until = end;
                    }
                }
            }
        }

        let session_id = session.get("id").and_then(|v| v.as_str());
        let rec = self
            .activate_anon_plan(
                anon_id_hash,
                plan_tier,
                active_until,
                session_id,
                sub_id.as_deref(),
            )
            .await?;
        {
            let mut cache = self.active_token_cache.lock().await;
            cache.insert(anon_id_hash.to_string(), (active_until, now_unix_secs()));
        }
        info!(
            anon_prefix = %&anon_id_hash[..12],
            plan_tier = %rec.plan_tier,
            "activated zero-PII anonymous plan"
        );
        Ok(rec)
    }

    pub async fn handle_stripe_webhook(&self, raw_body: &[u8], sig_header: &str) -> Result<()> {
        let creds = fetch_stripe_credentials().await?;
        let webhook_secret = creds
            .webhook_secret
            .or_else(|| std::env::var("STRIPE_WEBHOOK_SECRET").ok())
            .ok_or_else(|| anyhow!("Stripe webhook secret not configured"))?;

        verify_stripe_signature(raw_body, sig_header, &webhook_secret)?;

        let event: serde_json::Value = serde_json::from_slice(raw_body)
            .context("invalid JSON in Stripe webhook payload")?;
        let event_type = event
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        match event_type {
            "checkout.session.completed" | "checkout.session.async_payment_succeeded" => {
                if let Some(obj) = event.pointer("/data/object") {
                    self.apply_checkout_session_object(obj).await?;
                }
            }
            "customer.subscription.updated" | "customer.subscription.created" => {
                if let Some(obj) = event.pointer("/data/object") {
                    let status = obj.get("status").and_then(|v| v.as_str()).unwrap_or("");
                    if let Some(anon_hash) = obj
                        .pointer("/metadata/anon_id_hash")
                        .and_then(|v| v.as_str())
                        .filter(|h| is_valid_sha256_hex(h))
                    {
                        if matches!(status, "active" | "trialing") {
                            let plan_tier = obj
                                .pointer("/metadata/plan_tier")
                                .and_then(|v| v.as_str())
                                .unwrap_or("pro");
                            if let Some(end) =
                                obj.get("current_period_end").and_then(|v| v.as_i64())
                            {
                                let sub_id = obj.get("id").and_then(|v| v.as_str());
                                self.activate_anon_plan(anon_hash, plan_tier, end, None, sub_id)
                                    .await?;
                            }
                        } else if matches!(status, "canceled" | "unpaid" | "incomplete_expired") {
                            self.revoke_anon_plan(anon_hash).await?;
                        }
                    }
                }
            }
            "customer.subscription.deleted" => {
                if let Some(anon_hash) = event
                    .pointer("/data/object/metadata/anon_id_hash")
                    .and_then(|v| v.as_str())
                    .filter(|h| is_valid_sha256_hex(h))
                {
                    self.revoke_anon_plan(anon_hash).await?;
                }
            }
            _ => {}
        }

        Ok(())
    }
}

/// Deterministic SHA-256 hash of a Mullvad-style anonymous account code.
pub fn hash_anon_code(raw_code: &str) -> String {
    let normalized: String = raw_code
        .trim()
        .to_ascii_uppercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    let input = format!("skymux-anon-v1:{normalized}");
    let d = digest(&SHA256, input.as_bytes());
    d.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Constant-time Stripe webhook signature verification (`t=<ts>,v1=<hex_hmac_sha256>`).
pub fn verify_stripe_signature(payload: &[u8], sig_header: &str, secret: &str) -> Result<()> {
    let mut timestamp: Option<i64> = None;
    let mut v1_sigs: Vec<&str> = Vec::new();
    for part in sig_header.split(',') {
        let part = part.trim();
        if let Some(ts) = part.strip_prefix("t=") {
            timestamp = ts.parse::<i64>().ok();
        } else if let Some(sig) = part.strip_prefix("v1=") {
            v1_sigs.push(sig);
        }
    }
    let ts = timestamp.ok_or_else(|| anyhow!("Missing timestamp in Stripe-Signature"))?;
    if v1_sigs.is_empty() {
        return Err(anyhow!("Missing v1 signature in Stripe-Signature"));
    }

    let now = now_unix_secs() as i64;
    if (now - ts).abs() > WEBHOOK_TOLERANCE_SECS {
        return Err(anyhow!("Stripe webhook timestamp outside replay tolerance"));
    }

    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    let mut ctx = hmac::Context::with_key(&key);
    ctx.update(ts.to_string().as_bytes());
    ctx.update(b".");
    ctx.update(payload);
    let expected = ctx.sign();
    let expected_hex: String = expected
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();

    let matched = v1_sigs
        .iter()
        .any(|cand| constant_time_eq_bytes(cand.as_bytes(), expected_hex.as_bytes()));
    if !matched {
        return Err(anyhow!("Stripe webhook signature verification failed"));
    }
    Ok(())
}

fn constant_time_eq_bytes(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn build_rustls_client_config() -> rustls::ClientConfig {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("default TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth()
}

async fn https_request(
    method: &str,
    host: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout_secs: u64,
) -> Result<(u16, Vec<u8>)> {
    tokio::time::timeout(Duration::from_secs(timeout_secs), async move {
        let tcp = TcpStream::connect((host, 443))
            .await
            .with_context(|| format!("TCP connect to {host}:443 failed"))?;
        let tls_cfg = Arc::new(build_rustls_client_config());
        let connector = TlsConnector::from(tls_cfg);
        let server_name = ServerName::try_from(host.to_string())
            .map_err(|_| anyhow!("invalid TLS hostname: {host}"))?;
        let mut tls = connector
            .connect(server_name, tcp)
            .await
            .with_context(|| format!("TLS handshake to {host} failed"))?;

        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
        for (k, v) in headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        if let Some(b) = body {
            req.push_str(&format!("Content-Length: {}\r\n", b.len()));
        }
        req.push_str("\r\n");

        tls.write_all(req.as_bytes()).await?;
        if let Some(b) = body {
            tls.write_all(b).await?;
        }
        tls.flush().await?;

        let mut raw = Vec::with_capacity(4096);
        let mut chunk = [0u8; 4096];
        const MAX_RESP: usize = 2 * 1024 * 1024;
        loop {
            let n = tls.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            if raw.len() + n > MAX_RESP {
                return Err(anyhow!("HTTPS response exceeded 2 MiB limit"));
            }
            raw.extend_from_slice(&chunk[..n]);
        }

        let header_end = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or_else(|| anyhow!("Malformed HTTPS response from {host}"))?;
        let head = String::from_utf8_lossy(&raw[..header_end]);
        let status: u16 = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| anyhow!("Missing HTTP status code from {host}"))?;

        let is_chunked = head.lines().any(|l| {
            let ll = l.to_ascii_lowercase();
            ll.starts_with("transfer-encoding:") && ll.contains("chunked")
        });

        let body_slice = &raw[header_end + 4..];
        let decoded = if is_chunked {
            decode_chunked_body(body_slice)?
        } else {
            body_slice.to_vec()
        };
        Ok((status, decoded))
    })
    .await
    .map_err(|_| anyhow!("HTTPS request to {host}{path} timed out"))?
}

fn decode_chunked_body(mut input: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let Some(pos) = input.windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let len_str = std::str::from_utf8(&input[..pos])
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let len = usize::from_str_radix(len_str, 16)
            .map_err(|_| anyhow!("invalid chunked encoding length"))?;
        input = &input[pos + 2..];
        if len == 0 {
            break;
        }
        if input.len() < len {
            return Err(anyhow!("truncated chunked HTTP body"));
        }
        out.extend_from_slice(&input[..len]);
        input = &input[len..];
        if input.starts_with(b"\r\n") {
            input = &input[2..];
        }
    }
    Ok(out)
}

/// Fetch Stripe credentials dynamically from the Replit Connector API (never cached).
async fn fetch_stripe_credentials() -> Result<StripeCredentials> {
    if let (Ok(hostname), Some(x_replit_token)) = (
        std::env::var("REPLIT_CONNECTORS_HOSTNAME"),
        std::env::var("REPL_IDENTITY")
            .ok()
            .map(|t| format!("repl {t}"))
            .or_else(|| {
                std::env::var("WEB_REPL_RENEWAL")
                    .ok()
                    .map(|t| format!("depl {t}"))
            }),
    ) {
        let (status, body) = https_request(
            "GET",
            &hostname,
            "/api/v2/connection?include_secrets=true&connector_names=stripe",
            &[
                ("Accept", "application/json"),
                ("X_REPLIT_TOKEN", &x_replit_token),
            ],
            None,
            CONNECTOR_TIMEOUT_SECS,
        )
        .await?;

        if status == 200 {
            let parsed: serde_json::Value =
                serde_json::from_slice(&body).context("invalid JSON from Replit connector API")?;
            if let Some(settings) = parsed.pointer("/items/0/settings") {
                if let Some(secret_key) = settings
                    .get("secret")
                    .or_else(|| settings.get("secret_key"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    let webhook_secret = settings
                        .get("webhook_secret")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                        .filter(|s| !s.is_empty());
                    return Ok(StripeCredentials {
                        secret_key: secret_key.to_string(),
                        webhook_secret,
                    });
                }
            }
        }
    }

    if let Ok(secret_key) = std::env::var("STRIPE_SECRET_KEY") {
        if !secret_key.trim().is_empty() {
            return Ok(StripeCredentials {
                secret_key: secret_key.trim().to_string(),
                webhook_secret: std::env::var("STRIPE_WEBHOOK_SECRET").ok(),
            });
        }
    }

    Err(anyhow!(
        "Stripe integration not connected or missing secret key"
    ))
}

fn form_urlencode(pairs: &[(&str, &str)]) -> String {
    fn enc(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        for b in s.bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    out.push(b as char);
                }
                b' ' => out.push('+'),
                _ => out.push_str(&format!("%{b:02X}")),
            }
        }
        out
    }
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

async fn stripe_get_json(secret_key: &str, path: &str) -> Result<serde_json::Value> {
    let auth = format!("Bearer {secret_key}");
    let (status, body) = https_request(
        "GET",
        "api.stripe.com",
        path,
        &[("Authorization", &auth), ("Accept", "application/json")],
        None,
        STRIPE_API_TIMEOUT_SECS,
    )
    .await?;
    let parsed: serde_json::Value =
        serde_json::from_slice(&body).context("invalid JSON from Stripe API")?;
    if status < 200 || status >= 300 {
        let msg = parsed
            .pointer("/error/message")
            .and_then(|v| v.as_str())
            .unwrap_or("Stripe API error");
        return Err(anyhow!("Stripe GET {path} failed (HTTP {status}): {msg}"));
    }
    Ok(parsed)
}

async fn stripe_post_form(
    secret_key: &str,
    path: &str,
    pairs: &[(&str, &str)],
) -> Result<serde_json::Value> {
    let auth = format!("Bearer {secret_key}");
    let encoded = form_urlencode(pairs);
    let (status, body) = https_request(
        "POST",
        "api.stripe.com",
        path,
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/x-www-form-urlencoded"),
            ("Accept", "application/json"),
        ],
        Some(encoded.as_bytes()),
        STRIPE_API_TIMEOUT_SECS,
    )
    .await?;
    let parsed: serde_json::Value =
        serde_json::from_slice(&body).context("invalid JSON from Stripe API")?;
    if status < 200 || status >= 300 {
        let msg = parsed
            .pointer("/error/message")
            .and_then(|v| v.as_str())
            .unwrap_or("Stripe API error");
        return Err(anyhow!("Stripe POST {path} failed (HTTP {status}): {msg}"));
    }
    Ok(parsed)
}

async fn fetch_active_skymux_plans(secret_key: &str) -> Result<Vec<StripePlanPrice>> {
    let products_val = stripe_get_json(secret_key, "/v1/products?active=true&limit=20").await?;
    let prices_val = stripe_get_json(secret_key, "/v1/prices?active=true&limit=50").await?;

    let mut products_by_id: HashMap<String, &serde_json::Value> = HashMap::new();
    if let Some(arr) = products_val.get("data").and_then(|v| v.as_array()) {
        for p in arr {
            if let Some(id) = p.get("id").and_then(|v| v.as_str()) {
                products_by_id.insert(id.to_string(), p);
            }
        }
    }

    let mut out = Vec::new();
    if let Some(arr) = prices_val.get("data").and_then(|v| v.as_array()) {
        for pr in arr {
            let Some(price_id) = pr.get("id").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(prod_id) = pr.get("product").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(prod) = products_by_id.get(prod_id) else {
                continue;
            };
            let Some(plan_tier) = prod.pointer("/metadata/plan_tier").and_then(|v| v.as_str())
            else {
                continue;
            };
            let unit_amount = pr.get("unit_amount").and_then(|v| v.as_i64()).unwrap_or(0);
            let currency = pr
                .get("currency")
                .and_then(|v| v.as_str())
                .unwrap_or("usd")
                .to_string();
            let interval = pr
                .pointer("/recurring/interval")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let is_recurring = interval.is_some();
            let duration_hours: u64 = prod
                .pointer("/metadata/duration_hours")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse().ok())
                .unwrap_or(if is_recurring { 744 } else { 24 });

            out.push(StripePlanPrice {
                price_id: price_id.to_string(),
                product_id: prod_id.to_string(),
                name: prod
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("SkyMux Plan")
                    .to_string(),
                description: prod
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                unit_amount,
                currency,
                is_recurring,
                interval,
                plan_tier: plan_tier.to_string(),
                duration_hours,
            });
        }
    }
    Ok(out)
}

/// Returns `true` if the HTTP path belongs to SkyMux's pure-Rust landing & anonymous billing routes.
pub fn is_billing_path(path: &str) -> bool {
    matches!(
        path,
        "/landing"
            | "/pricing"
            | "/checkout/success"
            | "/checkout/cancel"
            | "/api/billing/plans"
            | "/api/billing/anon-account"
            | "/api/billing/checkout"
            | "/api/billing/claim-session"
            | "/api/billing/status"
            | "/api/stripe/webhook"
    )
}

/// Validates that a user-supplied anonymous account code matches the `SKYMUX-...` format
/// accepted by `/mux` relay auth so a user can never pay for an unusable code.
pub fn is_valid_anon_code_format(raw_code: &str) -> bool {
    let trimmed = raw_code.trim();
    trimmed.len() >= 16
        && trimmed.len() <= 64
        && trimmed.to_ascii_uppercase().starts_with("SKYMUX-")
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Handles any billing HTTP request and returns `(status_line, content_type, body_bytes)`.
pub async fn handle_billing_request(
    billing: &BillingService,
    peer_ip: std::net::IpAddr,
    method: &str,
    path: &str,
    query: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> (&'static str, &'static str, Vec<u8>) {
    match (method, path) {
        ("HEAD", "/landing")
        | ("HEAD", "/pricing")
        | ("HEAD", "/checkout/cancel")
        | ("HEAD", "/checkout/success") => (
            "200 OK",
            "text/html; charset=utf-8",
            Vec::new(),
        ),
        ("GET", "/landing") => (
            "200 OK",
            "text/html; charset=utf-8",
            LANDING_HTML.as_bytes().to_vec(),
        ),
        ("GET", "/pricing") | ("GET", "/checkout/cancel") => (
            "200 OK",
            "text/html; charset=utf-8",
            PRICING_HTML.as_bytes().to_vec(),
        ),
        ("GET", "/checkout/success") => (
            "200 OK",
            "text/html; charset=utf-8",
            CHECKOUT_SUCCESS_HTML.as_bytes().to_vec(),
        ),
        ("GET", "/api/billing/plans") => match billing.list_or_seed_plans(false).await {
            Ok(plans) => {
                let list: Vec<serde_json::Value> = plans.iter().map(|p| p.to_json()).collect();
                let payload = serde_json::json!({
                    "ok": true,
                    "zero_pii": true,
                    "plans": list,
                })
                .to_string();
                ("200 OK", "application/json", format!("{payload}\n").into_bytes())
            }
            Err(e) => {
                warn!(error = %e, "failed to list Stripe plans");
                let payload = serde_json::json!({
                    "ok": false,
                    "error": e.to_string(),
                })
                .to_string();
                (
                    "502 Bad Gateway",
                    "application/json",
                    format!("{payload}\n").into_bytes(),
                )
            }
        },
        ("POST", "/api/billing/anon-account") => {
            if !billing.check_write_rate_limit(peer_ip).await {
                return (
                    "429 Too Many Requests",
                    "application/json",
                    b"{\"ok\":false,\"error\":\"Too many billing requests; retry shortly\"}\n"
                        .to_vec(),
                );
            }
            match billing.generate_anon_code() {
            Ok((code, hash)) => {
                if let Err(e) = billing.create_or_touch_anon_account(&hash).await {
                    warn!(error = %e, "failed to persist anon account hash");
                    return (
                        "503 Service Unavailable",
                        "application/json",
                        b"{\"ok\":false,\"error\":\"Temporary storage error; please retry\"}\n"
                            .to_vec(),
                    );
                }
                let payload = serde_json::json!({
                    "ok": true,
                    "account_code": code,
                    "anon_id_prefix": &hash[..12],
                    "zero_pii": true,
                    "warning": "Save this code on your device. SkyMux stores only its SHA-256 hash and cannot recover lost codes."
                })
                .to_string();
                ("200 OK", "application/json", format!("{payload}\n").into_bytes())
            }
            Err(e) => (
                "500 Internal Server Error",
                "application/json",
                serde_json::json!({ "ok": false, "error": e.to_string() })
                    .to_string()
                    .into_bytes(),
            ),
            }
        }
        ("POST", "/api/billing/checkout") => {
            if !billing.check_write_rate_limit(peer_ip).await {
                return (
                    "429 Too Many Requests",
                    "application/json",
                    b"{\"ok\":false,\"error\":\"Too many billing requests; retry shortly\"}\n"
                        .to_vec(),
                );
            }
            let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(body) else {
                return (
                    "400 Bad Request",
                    "application/json",
                    b"{\"ok\":false,\"error\":\"Invalid JSON body\"}\n".to_vec(),
                );
            };
            let Some(price_id) = parsed.get("price_id").and_then(|v| v.as_str()) else {
                return (
                    "400 Bad Request",
                    "application/json",
                    b"{\"ok\":false,\"error\":\"price_id is required\"}\n".to_vec(),
                );
            };
            let (raw_code, newly_generated) = match parsed
                .get("account_code")
                .and_then(|v| v.as_str())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
            {
                Some(existing) => {
                    if !is_valid_anon_code_format(existing) {
                        return (
                            "400 Bad Request",
                            "application/json",
                            b"{\"ok\":false,\"error\":\"Invalid account_code format (expected SKYMUX-...)\"}\n"
                                .to_vec(),
                        );
                    }
                    (existing.to_string(), false)
                }
                None => match billing.generate_anon_code() {
                    Ok((c, _)) => (c, true),
                    Err(e) => {
                        return (
                            "500 Internal Server Error",
                            "application/json",
                            serde_json::json!({ "ok": false, "error": e.to_string() })
                                .to_string()
                                .into_bytes(),
                        );
                    }
                },
            };
            let anon_id_hash = hash_anon_code(&raw_code);
            let origin = infer_public_origin(headers);

            match billing
                .create_anonymous_checkout(&anon_id_hash, price_id, &origin)
                .await
            {
                Ok((url, session_id)) => {
                    let mut resp = serde_json::json!({
                        "ok": true,
                        "url": url,
                        "session_id": session_id,
                        "anon_id_prefix": &anon_id_hash[..12],
                        "zero_pii": true,
                    });
                    if newly_generated {
                        resp["account_code"] = serde_json::Value::String(raw_code);
                    }
                    (
                        "200 OK",
                        "application/json",
                        format!("{}\n", resp).into_bytes(),
                    )
                }
                Err(e) => {
                    warn!(error = %e, "checkout creation failed");
                    (
                        "502 Bad Gateway",
                        "application/json",
                        serde_json::json!({ "ok": false, "error": e.to_string() })
                            .to_string()
                            .into_bytes(),
                    )
                }
            }
        }
        ("POST", "/api/billing/claim-session") => {
            let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(body) else {
                return (
                    "400 Bad Request",
                    "application/json",
                    b"{\"ok\":false,\"error\":\"Invalid JSON body\"}\n".to_vec(),
                );
            };
            let Some(session_id) = parsed.get("session_id").and_then(|v| v.as_str()) else {
                return (
                    "400 Bad Request",
                    "application/json",
                    b"{\"ok\":false,\"error\":\"session_id is required\"}\n".to_vec(),
                );
            };
            match billing.verify_and_activate_session(session_id).await {
                Ok(rec) => {
                    let payload = serde_json::json!({
                        "ok": true,
                        "activated": true,
                        "plan_tier": rec.plan_tier,
                        "active_until_unix": rec.active_until_unix,
                        "anon_id_prefix": &rec.anon_id_hash[..12],
                        "zero_pii": true,
                    })
                    .to_string();
                    ("200 OK", "application/json", format!("{payload}\n").into_bytes())
                }
                Err(e) => (
                    "402 Payment Required",
                    "application/json",
                    serde_json::json!({ "ok": false, "error": e.to_string() })
                        .to_string()
                        .into_bytes(),
                ),
            }
        }
        ("GET", "/api/billing/status") => {
            let code = headers
                .iter()
                .find(|(k, _)| k == "x-skymux-account")
                .map(|(_, v)| v.as_str())
                .or_else(|| query_param(query, "code"));
            let Some(raw_code) = code.map(|s| s.trim()).filter(|s| !s.is_empty()) else {
                return (
                    "400 Bad Request",
                    "application/json",
                    b"{\"ok\":false,\"error\":\"Provide X-SkyMux-Account header or ?code=\"}\n"
                        .to_vec(),
                );
            };
            let anon_id_hash = hash_anon_code(raw_code);
            match billing.get_anon_account(&anon_id_hash).await {
                Ok(Some(rec)) => {
                    let now = now_unix_secs() as i64;
                    let active = rec.active_until_unix.map(|u| u > now).unwrap_or(false);
                    let payload = serde_json::json!({
                        "ok": true,
                        "active": active,
                        "plan_tier": if active { rec.plan_tier } else { "free".to_string() },
                        "active_until_unix": rec.active_until_unix,
                        "anon_id_prefix": &anon_id_hash[..12],
                        "zero_pii": true,
                    })
                    .to_string();
                    ("200 OK", "application/json", format!("{payload}\n").into_bytes())
                }
                Ok(None) => {
                    let payload = serde_json::json!({
                        "ok": true,
                        "active": false,
                        "plan_tier": "free",
                        "active_until_unix": serde_json::Value::Null,
                        "anon_id_prefix": &anon_id_hash[..12],
                        "zero_pii": true,
                    })
                    .to_string();
                    ("200 OK", "application/json", format!("{payload}\n").into_bytes())
                }
                Err(e) => (
                    "500 Internal Server Error",
                    "application/json",
                    serde_json::json!({ "ok": false, "error": e.to_string() })
                        .to_string()
                        .into_bytes(),
                ),
            }
        }
        ("POST", "/api/stripe/webhook") => {
            let sig = headers
                .iter()
                .find(|(k, _)| k == "stripe-signature")
                .map(|(_, v)| v.as_str())
                .unwrap_or("");
            if sig.is_empty() {
                return (
                    "400 Bad Request",
                    "application/json",
                    b"{\"ok\":false,\"error\":\"Missing Stripe-Signature\"}\n".to_vec(),
                );
            }
            match billing.handle_stripe_webhook(body, sig).await {
                Ok(()) => (
                    "200 OK",
                    "application/json",
                    b"{\"received\":true}\n".to_vec(),
                ),
                Err(e) => {
                    warn!(error = %e, "Stripe webhook verification failed");
                    (
                        "400 Bad Request",
                        "application/json",
                        b"{\"ok\":false,\"error\":\"Webhook verification failed\"}\n".to_vec(),
                    )
                }
            }
        }
        _ => (
            "404 Not Found",
            "application/json",
            b"{\"ok\":false,\"error\":\"Not found\"}\n".to_vec(),
        ),
    }
}

fn sanitize_host_header(raw: &str) -> Option<String> {
    let candidate = raw.split(',').next().unwrap_or(raw).trim();
    if candidate.is_empty() || candidate.len() > 253 {
        return None;
    }
    if candidate
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'))
    {
        Some(candidate.to_string())
    } else {
        None
    }
}

fn infer_public_origin(headers: &[(String, String)]) -> String {
    let host = headers
        .iter()
        .find(|(k, _)| k == "x-forwarded-host")
        .and_then(|(_, v)| sanitize_host_header(v))
        .or_else(|| {
            headers
                .iter()
                .find(|(k, _)| k == "host")
                .and_then(|(_, v)| sanitize_host_header(v))
        })
        .or_else(|| {
            std::env::var("REPLIT_DOMAINS")
                .ok()
                .and_then(|d| d.split(',').next().and_then(sanitize_host_header))
        })
        .unwrap_or_else(|| "skymux.replit.app".to_string());
    let proto = headers
        .iter()
        .find(|(k, _)| k == "x-forwarded-proto")
        .map(|(_, v)| v.split(',').next().unwrap_or(v).trim())
        .filter(|p| matches!(*p, "http" | "https"))
        .unwrap_or(if host.starts_with("127.0.0.1") || host.starts_with("localhost") {
            "http"
        } else {
            "https"
        });
    format!("{proto}://{host}")
}

fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                return Some(v);
            }
        }
    }
    None
}

const LANDING_HTML: &str = include_str!("landing.html");

const PRICING_HTML: &str = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8"/>
<meta name="viewport" content="width=device-width,initial-scale=1"/>
<title>SkyMux — Zero-PII Anonymous Plans</title>
<style>
  :root{--bg:#090D16;--card:#111827;--card2:#0D1424;--border:#1F2A44;--text:#F8FAFC;--muted:#94A3B8;--blue:#3B82F6;--green:#34D399;--purple:#A78BFA}
  *{box-sizing:border-box}
  body{margin:0;font-family:system-ui,-apple-system,Segoe UI,Roboto,sans-serif;background:radial-gradient(ellipse at top,#111D38 0%,var(--bg) 55%);color:var(--text);line-height:1.5;padding:24px 16px 64px;min-height:100vh}
  .wrap{max-width:960px;margin:0 auto}
  .top{display:flex;justify-content:space-between;align-items:center;margin-bottom:20px;flex-wrap:wrap;gap:12px}
  .brand{display:flex;align-items:center;gap:10px;font-size:21px;font-weight:800;letter-spacing:-0.02em}
  .badge{display:inline-flex;align-items:center;gap:6px;background:rgba(59,130,246,0.12);border:1px solid rgba(59,130,246,0.3);color:#93C5FD;padding:4px 11px;border-radius:999px;font-size:12px;font-weight:600}
  h1{font-size:clamp(28px,4.5vw,38px);margin:4px 0 8px;letter-spacing:-0.03em;line-height:1.15}
  .sub{color:var(--muted);margin:0 0 18px;max-width:680px;font-size:15px}
  .steps{display:flex;gap:10px;flex-wrap:wrap;margin-bottom:22px}
  .step{display:inline-flex;align-items:center;gap:8px;background:rgba(17,24,39,0.85);border:1px solid var(--border);border-radius:999px;padding:6px 13px;font-size:12.5px;color:#CBD5E1;font-weight:600}
  .step-num{display:inline-flex;align-items:center;justify-content:center;width:18px;height:18px;border-radius:999px;background:#1E3A5F;color:#93C5FD;font-size:11px;font-weight:800}
  .grid{display:grid;grid-template-columns:repeat(auto-fit,minmax(270px,1fr));gap:16px;margin-top:8px}
  .plan{background:var(--card);border:1px solid var(--border);border-radius:18px;padding:22px;display:flex;flex-direction:column;justify-content:space-between;transition:border-color .15s,transform .15s}
  .plan:hover{border-color:#334155}
  .plan.featured{border-color:#2563EB;background:linear-gradient(180deg,rgba(37,99,235,0.10) 0%,var(--card) 42%);box-shadow:0 8px 32px rgba(37,99,235,0.16)}
  .eyebrow{font-size:11.5px;font-weight:700;text-transform:uppercase;letter-spacing:.07em;margin-bottom:6px}
  .price{font-size:34px;font-weight:800;margin:8px 0 6px;letter-spacing:-0.03em}
  .price span{font-size:14px;color:var(--muted);font-weight:500}
  .desc{color:var(--muted);font-size:13.5px;margin-bottom:14px}
  .feats{font-size:13px;color:#CBD5E1;line-height:1.85;margin-bottom:18px}
  .card{background:var(--card);border:1px solid var(--border);border-radius:16px;padding:20px;margin-top:18px}
  .drawer{display:none;background:var(--card2);border:1px solid #243656;border-radius:14px;padding:18px;margin-top:16px}
  .drawer.open{display:block}
  pre{background:#060A12;border:1px solid #1E293B;border-radius:10px;padding:12px;overflow-x:auto;font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:12.5px;color:#93C5FD;margin:10px 0 0}
  .code-row{display:flex;gap:8px;flex-wrap:wrap;align-items:center;margin-top:10px}
  input.code{flex:1;min-width:230px;background:#090D16;border:1px solid #2A3A5C;color:#E2E8F0;font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:13px;padding:11px 12px;border-radius:10px}
  button{cursor:pointer;border:0;border-radius:11px;padding:12px 16px;font-weight:700;font-size:13.5px;transition:opacity .12s,background .12s}
  button:disabled{opacity:.6;cursor:wait}
  .btn-primary{background:var(--blue);color:#fff;width:100%}
  .btn-primary:hover{background:#2563EB}
  .btn-secondary{background:#1E293B;color:#E2E8F0;border:1px solid #334155}
  .btn-secondary:hover{background:#273549}
  .btn-full{width:100%}
  .status-pill{display:inline-block;padding:3px 10px;border-radius:999px;font-size:11.5px;font-weight:700;margin-left:8px}
  .status-active{background:rgba(52,211,153,0.14);color:var(--green);border:1px solid rgba(52,211,153,0.35)}
  .status-free{background:rgba(148,163,184,0.12);color:var(--muted);border:1px solid rgba(148,163,184,0.25)}
  .note{font-size:12.5px;color:var(--muted);margin-top:8px}
  a{color:#60A5FA;text-decoration:none}
  .active-banner{display:none;background:rgba(16,185,129,0.10);border:1px solid rgba(52,211,153,0.35);border-radius:14px;padding:14px 18px;margin-bottom:18px;align-items:center;justify-content:space-between;flex-wrap:wrap;gap:12px}
  .active-banner.show{display:flex}
</style>
</head>
<body>
<div class="wrap">
  <div class="top">
    <div class="brand">SkyMux <span class="badge">Zero-PII · Pure Rust</span></div>
    <a id="topNavLink" href="https://github.com/Kodylow/skymux/releases" target="_blank" rel="noopener">Android &amp; Desktop Releases →</a>
  </div>
  <h1>8× Faster Cabin Wi-Fi. Zero Account Required.</h1>
  <p class="sub">No email, no password, no user database. Pick a managed relay pass or self-host for free forever — SkyMux stores only a <strong>SHA-256 hash</strong> of your anonymous pass code.</p>

  <div class="steps">
    <div class="step"><span class="step-num">1</span> Pick a pass (or self-host free)</div>
    <div class="step"><span class="step-num">2</span> Pay anonymously via Stripe</div>
    <div class="step"><span class="step-num">3</span> One-tap connect in SkyMux</div>
  </div>

  <div id="activeBanner" class="active-banner">
    <div>
      <strong style="color:#34D399">● Anonymous Pass Active</strong>
      <div id="activeBannerDetail" class="note" style="margin-top:2px;color:#CBD5E1"></div>
    </div>
    <div style="display:flex;gap:8px;flex-wrap:wrap">
      <a id="bannerOpenApp" href="#" style="background:#059669;color:#fff;padding:9px 14px;border-radius:10px;font-weight:700;font-size:13px">Open in SkyMux Android →</a>
      <button class="btn-secondary" style="padding:9px 13px" onclick="copyCode()">Copy Code</button>
    </div>
  </div>

  <div id="plansGrid" class="grid">
    <div class="card" style="margin-top:0">Loading plans...</div>
  </div>

  <div id="selfHostDrawer" class="drawer">
    <div style="display:flex;justify-content:space-between;align-items:center;gap:12px;flex-wrap:wrap">
      <strong>Self-Host Your Own Relay in 60 Seconds (Free Forever)</strong>
      <button class="btn-secondary" style="padding:6px 11px;font-size:12px" onclick="toggleSelfHost()">Close</button>
    </div>
    <div class="note">Run on any VPS, Replit, or home server with Rust installed. Zero paid pass needed:</div>
    <pre>SKYMUX_AUTH_TOKEN="$(openssl rand -hex 32)" skymux relay-ws --listen 0.0.0.0:8080 --zero-knowledge
# Then generate a 6-digit one-time pairing code for your phone:
skymux pair-code --relay https://your-relay.example.com</pre>
  </div>

  <div class="card">
    <div style="display:flex;justify-content:space-between;align-items:center;flex-wrap:wrap;gap:8px">
      <div><strong>Your Anonymous Device Code</strong> <span id="statusPill" class="status-pill status-free">Ready</span></div>
      <div style="display:flex;gap:8px;flex-wrap:wrap">
        <button class="btn-secondary" style="padding:8px 12px;font-size:12.5px" onclick="copyCode()">Copy</button>
        <button class="btn-secondary" style="padding:8px 12px;font-size:12.5px" onclick="downloadBackup()">Backup (.txt)</button>
        <button class="btn-secondary" style="padding:8px 12px;font-size:12.5px" onclick="generateNewCode()">New Code</button>
      </div>
    </div>
    <div class="code-row">
      <input id="codeInput" class="code" placeholder="Auto-generated on checkout, or paste an existing SKYMUX-... code" onchange="saveAndCheck()"/>
      <button class="btn-secondary" onclick="saveAndCheck()">Check Status</button>
    </div>
    <div id="statusDetail" class="note">Stored locally in your browser. Lost codes cannot be recovered because SkyMux never stores emails or raw codes.</div>
  </div>

  <div class="card">
    <strong>Zero-PII Privacy Guarantee</strong>
    <p class="note" style="margin-top:6px">
      • <strong>What SkyMux stores:</strong> Only <code>(sha256(code), plan_tier, active_until)</code> in PostgreSQL.<br/>
      • <strong>What SkyMux never sees or stores:</strong> Email, name, billing address, IP address, or raw pass codes. Stripe processes payment (Cards, Apple Pay, Google Pay, Link, USDC where enabled).
    </p>
  </div>
</div>
<script>
const STORAGE_KEY = 'skymux_anon_code_v1';
function safeGet(k) { try { return localStorage.getItem(k) || ''; } catch (_) { return ''; } }
function safeSet(k, v) { try { localStorage.setItem(k, v); } catch (_) {} }
const codeInput = document.getElementById('codeInput');
const statusPill = document.getElementById('statusPill');
const statusDetail = document.getElementById('statusDetail');
const plansGrid = document.getElementById('plansGrid');
const activeBanner = document.getElementById('activeBanner');
const activeBannerDetail = document.getElementById('activeBannerDetail');
const bannerOpenApp = document.getElementById('bannerOpenApp');

if (location.hostname === '127.0.0.1' || location.hostname === 'localhost') {
  const nav = document.getElementById('topNavLink');
  if (nav) { nav.href = '/'; nav.removeAttribute('target'); nav.textContent = '← Back to Flight Deck'; }
}

function toggleSelfHost() {
  document.getElementById('selfHostDrawer').classList.toggle('open');
}

async function generateNewCode() {
  const res = await fetch('/api/billing/anon-account', { method: 'POST' });
  const data = await res.json();
  if (data.ok && data.account_code) {
    codeInput.value = data.account_code;
    safeSet(STORAGE_KEY, data.account_code);
    await checkStatus();
  }
}

function copyCode() {
  const code = codeInput.value.trim();
  if (!code) return;
  navigator.clipboard?.writeText(code);
  statusDetail.textContent = 'Copied anonymous code to clipboard.';
}

function downloadBackup() {
  const code = codeInput.value.trim();
  if (!code) return;
  const blob = new Blob([
    'SkyMux Zero-PII Anonymous Pass Code\n',
    'Keep this private. SkyMux cannot recover lost codes.\n\n',
    'CODE: ' + code + '\n',
    'RELAY: wss://' + window.location.host + '/mux\n',
    'ANDROID DEEP LINK: skymux://activate?code=' + encodeURIComponent(code) + '\n'
  ], { type: 'text/plain' });
  const a = document.createElement('a');
  a.href = URL.createObjectURL(blob);
  a.download = 'skymux-anonymous-pass.txt';
  a.click();
  URL.revokeObjectURL(a.href);
}

async function saveAndCheck() {
  const v = codeInput.value.trim();
  if (v) safeSet(STORAGE_KEY, v);
  await checkStatus();
}

async function checkStatus() {
  const code = codeInput.value.trim();
  if (!code) return;
  const res = await fetch('/api/billing/status', { headers: { 'X-SkyMux-Account': code } });
  const data = await res.json();
  if (data.ok && data.active) {
    statusPill.className = 'status-pill status-active';
    statusPill.textContent = (data.plan_tier || 'PRO').toUpperCase() + ' ACTIVE';
    const exp = data.active_until_unix ? new Date(data.active_until_unix * 1000).toLocaleString() : 'Active';
    statusDetail.textContent = 'Hash ' + data.anon_id_prefix + '… · Active until ' + exp + ' (zero PII stored).';
    activeBannerDetail.textContent = (data.plan_tier || 'PASS').toUpperCase() + ' · Active until ' + exp;
    bannerOpenApp.href = 'skymux://activate?code=' + encodeURIComponent(code);
    activeBanner.classList.add('show');
  } else {
    statusPill.className = 'status-pill status-free';
    statusPill.textContent = 'FREE TIER';
    statusDetail.textContent = 'Hash ' + (data.anon_id_prefix || '') + '… · Pick a pass above to activate managed default relay.';
    activeBanner.classList.remove('show');
  }
}

async function startCheckout(priceId, btn) {
  const prevLabel = btn ? btn.textContent : '';
  if (btn) { btn.disabled = true; btn.textContent = 'Preparing anonymous checkout...'; }
  try {
    let code = codeInput.value.trim();
    if (!code) {
      await generateNewCode();
      code = codeInput.value.trim();
    }
    const res = await fetch('/api/billing/checkout', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ account_code: code, price_id: priceId })
    });
    const data = await res.json();
    if (data.ok && data.url) {
      if (data.account_code) {
        codeInput.value = data.account_code;
        safeSet(STORAGE_KEY, data.account_code);
      }
      window.location.href = data.url;
      return;
    }
    alert('Checkout error: ' + (data.error || 'Unknown error'));
  } finally {
    if (btn) { btn.disabled = false; btn.textContent = prevLabel || 'Pay Anonymously with Stripe →'; }
  }
}

async function loadPlans() {
  const res = await fetch('/api/billing/plans');
  const data = await res.json();
  const byoCard = `
    <div class="plan">
      <div>
        <div class="eyebrow" style="color:var(--green)">Self-Hosted · Free Forever</div>
        <div style="font-size:19px;font-weight:800">Bring Your Own Relay</div>
        <div class="price">$0 <span>forever</span></div>
        <div class="desc">Run <code>skymux relay-ws</code> on your own VPS, Replit, or home server and pair free via 6-digit code.</div>
        <div class="feats">
          ✓ Full 8-carrier satellite multiplexing<br/>
          ✓ Zero-knowledge blind relay mode<br/>
          ✓ 6-digit pairing &amp; Direct Mode<br/>
          — Managed default relay hosting
        </div>
      </div>
      <button class="btn-secondary btn-full" onclick="toggleSelfHost()">Self-Host in 60s (Free) ↓</button>
    </div>
  `;
  if (!data.ok || !data.plans || !data.plans.length) {
    plansGrid.innerHTML = byoCard + '<div class="card" style="margin-top:0">Unable to load Stripe plans: ' + (data.error || 'none found') + '</div>';
    return;
  }
  const paidCards = data.plans.map(p => {
    const dollars = (p.unit_amount / 100).toFixed(2);
    const cadence = p.is_recurring ? '/' + (p.interval || 'mo') : 'one-time · ' + p.duration_hours + 'h';
    const isPopular = p.plan_tier === 'flight_pass';
    const featured = isPopular ? ' featured' : '';
    const cta = isPopular
      ? 'Get 24h Flight Pass — $' + dollars + ' →'
      : 'Start Pro Relay — $' + dollars + '/mo →';
    const tag = isPopular
      ? '<div class="eyebrow" style="color:#60A5FA">Most Popular · Default Relay</div>'
      : '<div class="eyebrow" style="color:var(--purple)">Frequent Flyer · Default Relay</div>';
    return `
      <div class="plan${featured}">
        <div>
          ${tag}
          <div style="font-size:19px;font-weight:800">${p.name}</div>
          <div class="price">$${dollars} <span>${cadence}</span></div>
          <div class="desc">${p.description}</div>
          <div class="feats">
            ✓ Instant default relay (<code>skymux.replit.app</code>)<br/>
            ✓ Beats 600 ms GEO blackholes &amp; stalls<br/>
            ✓ Zero email / zero PII stored<br/>
            ✓ One-tap Android &amp; Desktop CLI connect
          </div>
        </div>
        <button class="btn-primary" onclick="startCheckout('${p.price_id}', this)">${cta}</button>
      </div>
    `;
  }).join('');
  plansGrid.innerHTML = byoCard + paidCards;
}

(async function init() {
  // Support zero-PII URL fragment handoff from SkyMux Android (#code=SKYMUX-...)
  let hashCode = '';
  if (window.location.hash && window.location.hash.includes('code=')) {
    const hp = new URLSearchParams(window.location.hash.slice(1));
    const cand = (hp.get('code') || '').trim();
    if (cand.toUpperCase().startsWith('SKYMUX-') && cand.length >= 16) {
      hashCode = cand;
      safeSet(STORAGE_KEY, cand);
      try { history.replaceState(null, '', window.location.pathname + window.location.search); } catch (_) {}
    }
  }
  const saved = hashCode || safeGet(STORAGE_KEY);
  if (saved) {
    codeInput.value = saved;
    checkStatus().catch(() => {});
  } else {
    generateNewCode().catch(() => {});
  }
  await loadPlans();
})();
</script>
</body>
</html>
"##;

const CHECKOUT_SUCCESS_HTML: &str = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8"/>
<meta name="viewport" content="width=device-width,initial-scale=1"/>
<title>SkyMux — Pass Activated</title>
<style>
  body{margin:0;font-family:system-ui,-apple-system,sans-serif;background:radial-gradient(ellipse at top,#0E2438 0%,#090D16 60%);color:#F8FAFC;display:flex;min-height:100vh;align-items:center;justify-content:center;padding:20px}
  .card{max-width:540px;width:100%;background:#111827;border:1px solid #1F2A44;border-radius:18px;padding:28px}
  h1{margin:0 0 8px;font-size:25px;color:#34D399;letter-spacing:-0.02em}
  p{color:#94A3B8;font-size:14px;line-height:1.6;margin:0 0 16px}
  .code-box{background:#090D16;border:1px solid #2A3A5C;border-radius:12px;padding:14px;font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:13px;color:#E2E8F0;word-break:break-all;margin-bottom:14px}
  .actions{display:flex;flex-direction:column;gap:10px;margin-top:14px}
  .row{display:flex;gap:10px;flex-wrap:wrap}
  a.btn,button.btn{display:block;text-align:center;text-decoration:none;border:0;border-radius:11px;padding:12px 16px;font-weight:700;font-size:14px;cursor:pointer}
  .primary{background:#059669;color:#fff}
  .secondary{background:#1E293B;color:#E2E8F0;border:1px solid #334155;flex:1}
  pre{background:#060A12;border:1px solid #1E293B;border-radius:10px;padding:11px;overflow-x:auto;font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:12px;color:#93C5FD;margin:10px 0 0}
  .muted{font-size:12px;color:#64748B;margin-top:14px;text-align:center}
</style>
</head>
<body>
<div class="card">
  <h1 id="title">Verifying Anonymous Pass...</h1>
  <p id="msg">Confirming your payment with Stripe and activating your SHA-256 anonymous token (zero PII stored).</p>
  <div id="handoff" style="display:none">
    <div style="font-size:12px;font-weight:700;color:#94A3B8;text-transform:uppercase;letter-spacing:.06em;margin-bottom:6px">Your Anonymous Pass Code (Save This!)</div>
    <div id="codeBox" class="code-box"></div>
    <div class="actions">
      <a id="openAndroid" class="btn primary" href="#">⚡ Open in SkyMux Android App (1-Tap Connect) →</a>
      <div class="row">
        <button class="btn secondary" onclick="copyCode()">Copy Code</button>
        <button class="btn secondary" onclick="downloadBackup()">Download Backup (.txt)</button>
      </div>
    </div>
    <div style="margin-top:16px">
      <div style="font-size:12px;font-weight:700;color:#94A3B8;text-transform:uppercase;letter-spacing:.06em">Desktop CLI Command</div>
      <pre id="cliCmd"></pre>
    </div>
  </div>
  <div id="fallbackNote" style="display:none;background:#0F1E36;border:1px solid #1E3A5F;border-radius:12px;padding:14px;font-size:13px;color:#CBD5E1;line-height:1.6">
    <strong>Switched browsers or using private mode?</strong><br/>
    Your anonymous pass is active! If you opened checkout from <strong>SkyMux Android</strong>, just switch back to the SkyMux app — it automatically detects your active pass and connects.
  </div>
  <div class="muted"><a href="/pricing" style="color:#60A5FA;text-decoration:none">← Back to Plans</a></div>
</div>
<script>
const STORAGE_KEY = 'skymux_anon_code_v1';
let activeCode = '';
try { activeCode = localStorage.getItem(STORAGE_KEY) || ''; } catch (_) {}

function copyCode() {
  if (!activeCode) return;
  navigator.clipboard?.writeText(activeCode);
  document.getElementById('msg').textContent = 'Anonymous code copied! Paste it in SkyMux or tap Open in SkyMux Android.';
}

function downloadBackup() {
  if (!activeCode) return;
  const blob = new Blob([
    'SkyMux Zero-PII Anonymous Pass Code\n',
    'CODE: ' + activeCode + '\n',
    'RELAY: wss://' + window.location.host + '/mux\n'
  ], { type: 'text/plain' });
  const a = document.createElement('a');
  a.href = URL.createObjectURL(blob);
  a.download = 'skymux-anonymous-pass.txt';
  a.click();
  URL.revokeObjectURL(a.href);
}

(async function(){
  const params = new URLSearchParams(window.location.search);
  const sid = params.get('session_id');
  if (!sid) {
    document.getElementById('title').textContent = 'Missing session_id';
    return;
  }
  const res = await fetch('/api/billing/claim-session', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ session_id: sid })
  });
  const data = await res.json();
  if (data.ok && data.activated) {
    const exp = data.active_until_unix ? new Date(data.active_until_unix * 1000).toLocaleString() : 'Active';
    document.getElementById('title').textContent = '✓ Anonymous Pass Activated';
    document.getElementById('msg').textContent =
      'Plan: ' + (data.plan_tier || '').toUpperCase() +
      ' · Active until ' + exp + ' · Zero personal data stored.';
    if (activeCode) {
      document.getElementById('handoff').style.display = 'block';
      document.getElementById('codeBox').textContent = activeCode;
      document.getElementById('openAndroid').href = 'skymux://activate?code=' + encodeURIComponent(activeCode);
      document.getElementById('cliCmd').textContent =
        'skymux connect --relay wss://' + window.location.host + '/mux --auth-token "' + activeCode + '"';
    } else {
      document.getElementById('fallbackNote').style.display = 'block';
    }
  } else {
    document.getElementById('title').textContent = 'Verification Pending';
    document.getElementById('msg').textContent = data.error || 'Please refresh in a moment.';
  }
})();
</script>
</body>
</html>
"##;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anon_code_hashing_normalizes_and_is_deterministic() {
        let h1 = hash_anon_code("SKYMUX-ABCD-1234");
        let h2 = hash_anon_code(" skymuxabcd1234 ");
        assert_eq!(h1, h2);
        assert!(is_valid_sha256_hex(&h1));
        assert_ne!(h1, hash_anon_code("SKYMUX-ABCD-1235"));
    }

    #[test]
    fn stripe_webhook_signature_verifies_valid_and_rejects_tampered() {
        let secret = "whsec_test_secret_123";
        let payload = br#"{"id":"evt_1","type":"checkout.session.completed"}"#;
        let ts = now_unix_secs() as i64;
        let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
        let mut ctx = hmac::Context::with_key(&key);
        ctx.update(ts.to_string().as_bytes());
        ctx.update(b".");
        ctx.update(payload);
        let sig_hex: String = ctx
            .sign()
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let header = format!("t={ts},v1={sig_hex}");

        assert!(verify_stripe_signature(payload, &header, secret).is_ok());
        assert!(verify_stripe_signature(b"tampered", &header, secret).is_err());
        assert!(verify_stripe_signature(payload, &header, "wrong_secret").is_err());
    }

    #[test]
    fn sanitize_host_header_blocks_injection_and_accepts_valid_hosts() {
        assert_eq!(
            sanitize_host_header("skymux.replit.app"),
            Some("skymux.replit.app".to_string())
        );
        assert_eq!(
            sanitize_host_header("127.0.0.1:5000"),
            Some("127.0.0.1:5000".to_string())
        );
        assert_eq!(sanitize_host_header("evil.com/path"), None);
        assert_eq!(sanitize_host_header("evil.com\r\nX-Inject: 1"), None);
        assert_eq!(sanitize_host_header("user@evil.com"), None);
    }

    #[tokio::test]
    async fn apply_checkout_rejects_unpaid_complete_and_is_replay_safe() {
        let svc = Arc::new(BillingService {
            rng: SystemRandom::new(),
            db_url: None,
            mem_fallback: Mutex::new(HashMap::new()),
            plans_cache: Mutex::new(CachedPlans::default()),
            seed_lock: Mutex::new(()),
            active_token_cache: Mutex::new(HashMap::new()),
            write_rate_limit: Mutex::new(HashMap::new()),
        });
        let (code, hash) = svc.generate_anon_code().unwrap();
        assert!(is_valid_anon_code_format(&code));
        assert!(!is_valid_anon_code_format("short"));
        assert!(!is_valid_anon_code_format("NOTSKYMUX-1234-5678-9012"));

        // Unpaid session even with status="complete" must be rejected
        let unpaid = serde_json::json!({
            "id": "cs_test_unpaid",
            "status": "complete",
            "payment_status": "unpaid",
            "metadata": { "anon_id_hash": hash, "plan_tier": "flight_pass", "duration_hours": "24" }
        });
        assert!(svc.apply_checkout_session_object(&unpaid).await.is_err());
        assert!(!svc.is_active_anon_token(&code).await);

        // Paid session anchors expiry to immutable `created` timestamp (replay-safe)
        let created_ts = (now_unix_secs() as i64) - 600;
        let paid = serde_json::json!({
            "id": "cs_test_paid",
            "status": "complete",
            "payment_status": "paid",
            "created": created_ts,
            "metadata": { "anon_id_hash": hash, "plan_tier": "flight_pass", "duration_hours": "24" }
        });
        let rec1 = svc.apply_checkout_session_object(&paid).await.unwrap();
        assert_eq!(rec1.active_until_unix, Some(created_ts + 24 * 3600));
        assert!(svc.is_active_anon_token(&code).await);

        // Replaying the same session yields the exact same expiry (no free extension)
        let rec2 = svc.apply_checkout_session_object(&paid).await.unwrap();
        assert_eq!(rec2.active_until_unix, rec1.active_until_unix);

        // Revoking invalidates both DB/mem and the 30s active-token cache
        svc.revoke_anon_plan(&hash).await.unwrap();
        assert!(!svc.is_active_anon_token(&code).await);
    }
}
