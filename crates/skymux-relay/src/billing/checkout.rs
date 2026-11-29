use super::accounts::AnonAccountRecord;
use super::stripe_client::{
    fetch_active_skymux_plans, fetch_stripe_credentials, stripe_get_json, stripe_post_form,
    verify_stripe_signature, StripePlanPrice,
};
use super::{is_valid_sha256_hex, now_unix_secs, BillingService};
use anyhow::{anyhow, Context, Result};
use tracing::info;

const PLANS_CACHE_TTL_SECS: u64 = 120;

#[derive(Debug, Default)]
pub(crate) struct CachedPlans {
    pub(crate) fetched_at_unix: u64,
    pub(crate) plans: Vec<StripePlanPrice>,
}

impl BillingService {
    /// List active SkyMux plans directly from Stripe (idempotently seeding Flight Pass & Pro Relay if absent).
    pub async fn list_or_seed_plans(&self, force_refresh: bool) -> Result<Vec<StripePlanPrice>> {
        let now = now_unix_secs();
        if !force_refresh {
            let cache = self.plans_cache.lock().await;
            if !cache.plans.is_empty()
                && now.saturating_sub(cache.fetched_at_unix) < PLANS_CACHE_TTL_SECS
            {
                return Ok(cache.plans.clone());
            }
        }

        // Singleflight lock so concurrent cold-start requests never seed duplicate Stripe products.
        let _seed_guard = self.seed_lock.lock().await;
        if !force_refresh {
            let cache = self.plans_cache.lock().await;
            if !cache.plans.is_empty()
                && now.saturating_sub(cache.fetched_at_unix) < PLANS_CACHE_TTL_SECS
            {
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

        let event: serde_json::Value =
            serde_json::from_slice(raw_body).context("invalid JSON in Stripe webhook payload")?;
        let event_type = event.get("type").and_then(|v| v.as_str()).unwrap_or("");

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::billing::is_valid_anon_code_format;
    use std::sync::Arc;

    #[tokio::test]
    async fn apply_checkout_rejects_unpaid_complete_and_is_replay_safe() {
        let svc = Arc::new(BillingService::new_with_db_url(None));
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
