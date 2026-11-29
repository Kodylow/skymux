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
        })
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
        match self.get_anon_account(&hash).await {
            Ok(Some(rec)) => {
                let now = now_unix_secs() as i64;
                rec.active_until_unix.map(|u| u > now).unwrap_or(false)
            }
            _ => false,
        }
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
        let paid = session
            .get("payment_status")
            .and_then(|v| v.as_str())
            .map(|s| s == "paid")
            .unwrap_or(false)
            || session
                .get("status")
                .and_then(|v| v.as_str())
                .map(|s| s == "complete")
                .unwrap_or(false);
        if !paid {
            return Err(anyhow!("Payment not completed yet"));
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
        let mut active_until = now.saturating_add((duration_hours as i64).saturating_mul(3600));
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
            "checkout.session.completed" => {
                if let Some(obj) = event.pointer("/data/object") {
                    let _ = self.apply_checkout_session_object(obj).await;
                }
            }
            "customer.subscription.updated" | "customer.subscription.created" => {
                if let Some(obj) = event.pointer("/data/object") {
                    let status = obj.get("status").and_then(|v| v.as_str()).unwrap_or("");
                    if matches!(status, "active" | "trialing") {
                        if let Some(anon_hash) = obj
                            .pointer("/metadata/anon_id_hash")
                            .and_then(|v| v.as_str())
                        {
                            if is_valid_sha256_hex(anon_hash) {
                                let plan_tier = obj
                                    .pointer("/metadata/plan_tier")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("pro");
                                if let Some(end) =
                                    obj.get("current_period_end").and_then(|v| v.as_i64())
                                {
                                    let sub_id = obj.get("id").and_then(|v| v.as_str());
                                    let _ = self
                                        .activate_anon_plan(
                                            anon_hash,
                                            plan_tier,
                                            end,
                                            None,
                                            sub_id,
                                        )
                                        .await;
                                }
                            }
                        }
                    }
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

/// Returns `true` if the HTTP path belongs to SkyMux's pure-Rust anonymous billing routes.
pub fn is_billing_path(path: &str) -> bool {
    matches!(
        path,
        "/pricing"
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

/// Handles any billing HTTP request and returns `(status_line, content_type, body_bytes)`.
pub async fn handle_billing_request(
    billing: &BillingService,
    method: &str,
    path: &str,
    query: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> (&'static str, &'static str, Vec<u8>) {
    match (method, path) {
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
        ("POST", "/api/billing/anon-account") => match billing.generate_anon_code() {
            Ok((code, hash)) => {
                if let Err(e) = billing.create_or_touch_anon_account(&hash).await {
                    warn!(error = %e, "failed to persist anon account hash");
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
        },
        ("POST", "/api/billing/checkout") => {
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
                Some(existing) => (existing.to_string(), false),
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

fn infer_public_origin(headers: &[(String, String)]) -> String {
    let host = headers
        .iter()
        .find(|(k, _)| k == "x-forwarded-host")
        .or_else(|| headers.iter().find(|(k, _)| k == "host"))
        .map(|(_, v)| v.split(',').next().unwrap_or(v).trim().to_string())
        .or_else(|| {
            std::env::var("REPLIT_DOMAINS")
                .ok()
                .and_then(|d| d.split(',').next().map(|s| s.trim().to_string()))
        })
        .unwrap_or_else(|| "skymux.replit.app".to_string());
    let proto = headers
        .iter()
        .find(|(k, _)| k == "x-forwarded-proto")
        .map(|(_, v)| v.split(',').next().unwrap_or(v).trim())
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

const PRICING_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8"/>
<meta name="viewport" content="width=device-width,initial-scale=1"/>
<title>SkyMux — Zero-PII Anonymous Plans</title>
<style>
  :root{--bg:#090D16;--card:#111827;--border:#1F2A44;--text:#F8FAFC;--muted:#94A3B8;--blue:#3B82F6;--green:#34D399;--amber:#F59E0B}
  *{box-sizing:border-box}
  body{margin:0;font-family:system-ui,-apple-system,Segoe UI,Roboto,sans-serif;background:var(--bg);color:var(--text);line-height:1.5;padding:24px 16px 56px}
  .wrap{max-width:860px;margin:0 auto}
  .top{display:flex;justify-content:space-between;align-items:center;margin-bottom:24px;flex-wrap:wrap;gap:12px}
  .brand{font-size:22px;font-weight:800;letter-spacing:-0.02em}
  .badge{display:inline-flex;align-items:center;gap:6px;background:#0F1E36;border:1px solid #1E3A5F;color:#93C5FD;padding:5px 12px;border-radius:999px;font-size:12px;font-weight:600}
  h1{font-size:32px;margin:8px 0 8px;letter-spacing:-0.03em}
  .sub{color:var(--muted);margin:0 0 24px;max-width:660px}
  .card{background:var(--card);border:1px solid var(--border);border-radius:16px;padding:20px;margin-bottom:18px}
  .code-row{display:flex;gap:10px;flex-wrap:wrap;align-items:center;margin-top:10px}
  input.code{flex:1;min-width:240px;background:#090D16;border:1px solid #2A3A5C;color:#E2E8F0;font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:13px;padding:11px 12px;border-radius:10px}
  button{cursor:pointer;border:0;border-radius:10px;padding:11px 16px;font-weight:700;font-size:13px}
  .btn-primary{background:var(--blue);color:#fff}
  .btn-primary:hover{background:#2563EB}
  .btn-secondary{background:#1E293B;color:#E2E8F0;border:1px solid #334155}
  .grid{display:grid;grid-template-columns:repeat(auto-fit,minmax(260px,1fr));gap:16px;margin-top:16px}
  .plan{background:var(--card);border:1px solid var(--border);border-radius:16px;padding:22px;display:flex;flex-direction:column;justify-content:space-between}
  .plan.featured{border-color:#2563EB;box-shadow:0 0 0 1px rgba(59,130,246,0.25)}
  .price{font-size:30px;font-weight:800;margin:10px 0 6px}
  .price span{font-size:14px;color:var(--muted);font-weight:500}
  .desc{color:var(--muted);font-size:14px;margin-bottom:18px}
  .status-pill{display:inline-block;padding:4px 10px;border-radius:999px;font-size:12px;font-weight:700;margin-left:8px}
  .status-active{background:rgba(52,211,153,0.14);color:var(--green);border:1px solid rgba(52,211,153,0.35)}
  .status-free{background:rgba(148,163,184,0.12);color:var(--muted);border:1px solid rgba(148,163,184,0.25)}
  .note{font-size:12.5px;color:var(--muted);margin-top:10px}
  a{color:#60A5FA;text-decoration:none}
</style>
</head>
<body>
<div class="wrap">
  <div class="top">
    <div class="brand">SkyMux <span class="badge">Zero-PII Anonymous Billing · Pure Rust</span></div>
    <a href="/">← Back to Flight Deck</a>
  </div>
  <h1>Pay for SkyMux without an account.</h1>
  <p class="sub">No email, no name, no password, no user database. Your device generates a random anonymous code; SkyMux stores only its <strong>SHA-256 hash</strong> and plan expiry.</p>

  <div class="card">
    <div style="display:flex;justify-content:space-between;align-items:center;flex-wrap:wrap;gap:8px">
      <strong>Your Anonymous Device Code <span id="statusPill" class="status-pill status-free">Checking...</span></strong>
      <div style="display:flex;gap:8px">
        <button class="btn-secondary" onclick="generateNewCode()">Generate New Code</button>
        <button class="btn-secondary" onclick="copyCode()">Copy</button>
      </div>
    </div>
    <div class="code-row">
      <input id="codeInput" class="code" placeholder="SKYMUX-XXXX-XXXX-XXXX-XXXX..." onchange="saveAndCheck()"/>
      <button class="btn-secondary" onclick="saveAndCheck()">Check Status</button>
    </div>
    <div id="statusDetail" class="note">Saved only in your browser/device. Lost codes cannot be recovered because SkyMux never stores the raw code or any personal info.</div>
  </div>

  <div id="plansGrid" class="grid">
    <div class="card">Loading Stripe plans...</div>
  </div>

  <div class="card" style="margin-top:20px">
    <strong>Privacy &amp; Payment Methods</strong>
    <p class="note" style="margin-top:6px">
      • <strong>Zero PII stored by SkyMux:</strong> Stripe handles payment processing (Cards, Apple Pay, Google Pay, Link, USDC where enabled). SkyMux discards all customer info and records only <code>(sha256(code), plan_tier, active_until)</code>.<br/>
      • <strong>Bitcoin / Lightning:</strong> Native BTC Lightning invoices require a dedicated Lightning processor (e.g., BTCPay Server / Strike / LNbits) alongside Stripe and can credit the exact same anonymous SHA-256 hash.
    </p>
  </div>
</div>
<script>
const STORAGE_KEY = 'skymux_anon_code_v1';
const codeInput = document.getElementById('codeInput');
const statusPill = document.getElementById('statusPill');
const statusDetail = document.getElementById('statusDetail');
const plansGrid = document.getElementById('plansGrid');

async function generateNewCode() {
  const res = await fetch('/api/billing/anon-account', { method: 'POST' });
  const data = await res.json();
  if (data.ok && data.account_code) {
    codeInput.value = data.account_code;
    localStorage.setItem(STORAGE_KEY, data.account_code);
    await checkStatus();
  }
}

function copyCode() {
  if (!codeInput.value) return;
  navigator.clipboard?.writeText(codeInput.value);
  statusDetail.textContent = 'Copied anonymous code to clipboard.';
}

async function saveAndCheck() {
  const v = codeInput.value.trim();
  if (v) localStorage.setItem(STORAGE_KEY, v);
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
    statusDetail.textContent = 'Anonymous hash ' + data.anon_id_prefix + '… · Active until ' + exp + ' (zero PII stored).';
  } else {
    statusPill.className = 'status-pill status-free';
    statusPill.textContent = 'FREE TIER';
    statusDetail.textContent = 'Anonymous hash ' + (data.anon_id_prefix || '') + '… · Choose a plan below to activate.';
  }
}

async function startCheckout(priceId) {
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
    window.location.href = data.url;
  } else {
    alert('Checkout error: ' + (data.error || 'Unknown error'));
  }
}

async function loadPlans() {
  const res = await fetch('/api/billing/plans');
  const data = await res.json();
  const byoCard = `
    <div class="plan">
      <div>
        <div style="font-size:12px;font-weight:700;color:#34D399;text-transform:uppercase;letter-spacing:.06em;margin-bottom:4px">Self-Hosted</div>
        <div style="font-size:18px;font-weight:800">Bring Your Own Relay</div>
        <div class="price">$0 <span>forever</span></div>
        <div class="desc">Run <code>skymux relay-ws</code> on your own VPS, Replit, or home server and pair free via 6-digit code.</div>
        <div class="note" style="margin:0 0 16px;color:#CBD5E1;line-height:1.8">
          ✓ Full 8-carrier satellite multiplexing<br/>
          ✓ Zero-knowledge blind relay mode<br/>
          ✓ 6-digit one-time pairing &amp; Direct Mode<br/>
          — Managed default relay hosting
        </div>
      </div>
      <a href="https://github.com/Kodylow/skymux#readme" target="_blank" rel="noopener" style="display:block;text-align:center;background:#1E293B;color:#E2E8F0;border:1px solid #334155;border-radius:10px;padding:11px 16px;font-weight:700;font-size:13px">Self-Host Guide (Free) →</a>
    </div>
  `;
  if (!data.ok || !data.plans || !data.plans.length) {
    plansGrid.innerHTML = byoCard + '<div class="card">Unable to load Stripe plans: ' + (data.error || 'none found') + '</div>';
    return;
  }
  const paidCards = data.plans.map(p => {
    const dollars = (p.unit_amount / 100).toFixed(2);
    const cadence = p.is_recurring ? '/' + (p.interval || 'mo') : 'one-time · ' + p.duration_hours + 'h';
    const isPopular = p.plan_tier === 'flight_pass';
    const featured = isPopular ? ' featured' : '';
    const tag = isPopular
      ? '<div style="font-size:12px;font-weight:700;color:#60A5FA;text-transform:uppercase;letter-spacing:.06em;margin-bottom:4px">Most Popular · Default Relay</div>'
      : '<div style="font-size:12px;font-weight:700;color:#A78BFA;text-transform:uppercase;letter-spacing:.06em;margin-bottom:4px">Frequent Flyer · Default Relay</div>';
    return `
      <div class="plan${featured}">
        <div>
          ${tag}
          <div style="font-size:18px;font-weight:800">${p.name}</div>
          <div class="price">$${dollars} <span>${cadence}</span></div>
          <div class="desc">${p.description}</div>
          <div class="note" style="margin:0 0 16px;color:#CBD5E1;line-height:1.8">
            ✓ Instant default relay (<code>skymux.replit.app</code>)<br/>
            ✓ Zero email / zero PII stored<br/>
            ✓ Activates via SHA-256 device code<br/>
            ✓ Works on Android &amp; Desktop CLI
          </div>
        </div>
        <button class="btn-primary" onclick="startCheckout('${p.price_id}')">Pay Anonymously with Stripe →</button>
      </div>
    `;
  }).join('');
  plansGrid.innerHTML = byoCard + paidCards;
}

(async function init() {
  const saved = localStorage.getItem(STORAGE_KEY);
  if (saved) {
    codeInput.value = saved;
    await checkStatus();
  } else {
    await generateNewCode();
  }
  await loadPlans();
})();
</script>
</body>
</html>
"#;

const CHECKOUT_SUCCESS_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8"/>
<meta name="viewport" content="width=device-width,initial-scale=1"/>
<title>SkyMux — Payment Confirmed</title>
<style>
  body{margin:0;font-family:system-ui,-apple-system,sans-serif;background:#090D16;color:#F8FAFC;display:flex;min-height:100vh;align-items:center;justify-content:center;padding:20px}
  .card{max-width:480px;width:100%;background:#111827;border:1px solid #1F2A44;border-radius:16px;padding:28px;text-align:center}
  h1{margin:0 0 10px;font-size:24px;color:#34D399}
  p{color:#94A3B8;font-size:14px;line-height:1.6}
  a{display:inline-block;margin-top:16px;background:#3B82F6;color:#fff;text-decoration:none;padding:11px 20px;border-radius:10px;font-weight:700;font-size:14px}
</style>
</head>
<body>
<div class="card">
  <h1 id="title">Verifying Anonymous Pass...</h1>
  <p id="msg">Confirming your payment with Stripe and activating your SHA-256 anonymous token (zero PII stored).</p>
  <a href="/pricing">Return to Anonymous Plans</a>
</div>
<script>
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
    document.getElementById('title').textContent = 'Anonymous Pass Activated';
    document.getElementById('msg').textContent =
      'Plan: ' + (data.plan_tier || '').toUpperCase() +
      ' · Hash: ' + data.anon_id_prefix + '… · Active until ' + exp +
      '. Zero personal data was stored.';
  } else {
    document.getElementById('title').textContent = 'Verification Pending';
    document.getElementById('msg').textContent = data.error || 'Please refresh in a moment.';
  }
})();
</script>
</body>
</html>
"#;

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
}
