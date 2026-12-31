use super::code::is_valid_sha256_hex;
use super::ledger::{AnonAccountRecord, Grant, Term};
use super::state::BillingService;
use super::stripe_client::{
    fetch_active_skymux_plans, is_replit_deployment, StripeCredentials, StripePlanPrice,
};
use crate::clock::now_unix_secs;
use anyhow::{anyhow, Result};
use serde_json::Value;
use tracing::{info, warn};

const PLANS_CACHE_TTL_SECS: u64 = 120;
/// Keeps a subscriber connected while Stripe's renewal webhook is on its way.
const RENEWAL_SLACK_SECS: i64 = 3600;
/// How long a subscriber keeps access while Stripe retries a failed renewal payment.
const PAST_DUE_GRACE_SECS: i64 = 3 * 86_400;

/// Why a checkout was not started. The buyer has not been charged in any of these cases.
#[derive(Debug)]
pub(crate) enum CheckoutError {
    UnknownPlan,
    /// This code already has a subscription, so a second purchase would buy nothing.
    AlreadySubscribed,
    /// The relay could take the money but could not reliably deliver the pass.
    NotReady(&'static str),
    Failed(anyhow::Error),
}

impl From<anyhow::Error> for CheckoutError {
    fn from(e: anyhow::Error) -> Self {
        Self::Failed(e)
    }
}

/// What a paid-looking Checkout Session turned out to be.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SessionOutcome {
    Granted(AnonAccountRecord),
    NotPaidYet,
    /// Another product on the same Stripe account.
    NotSkyMux,
}

/// Products created on first run if the Stripe account has none for that tier.
struct SeedPlan {
    tier: &'static str,
    name: &'static str,
    description: &'static str,
    duration_hours: &'static str,
    unit_amount: &'static str,
    recurring: bool,
}

const SEED_PLANS: [SeedPlan; 2] = [
    SeedPlan {
        tier: "flight_pass",
        name: "SkyMux Flight Pass",
        description:
            "24 hours of Boost on your phone and Mac. Starts when you pay. Does not renew.",
        duration_hours: "24",
        unit_amount: "499",
        recurring: false,
    },
    SeedPlan {
        tier: "pro",
        name: "SkyMux Monthly",
        description: "Boost on your phone and Mac. Renews every month until you cancel.",
        duration_hours: "744",
        unit_amount: "1499",
        recurring: true,
    },
];

/// Live sales need somewhere durable to keep the pass and a way to hear about payments.
fn check_ready_to_sell(
    creds: &StripeCredentials,
    durable: bool,
    public: bool,
) -> Result<(), &'static str> {
    if creds.is_test_mode() {
        let allowed = std::env::var("SKYMUX_ALLOW_TEST_PAYMENTS").is_ok_and(|v| v == "1");
        if public && !allowed {
            // Anyone can pay with Stripe's published test cards.
            return Err("a public deployment is using a Stripe test key");
        }
        return Ok(());
    }
    if !durable {
        return Err("DATABASE_URL is not set, so passes would be lost on restart");
    }
    if creds.webhook_secret.is_none() {
        return Err("STRIPE_WEBHOOK_SECRET is not set, so payments and refunds could be missed");
    }
    Ok(())
}

fn is_stripe_id(id: &str, prefix: &str) -> bool {
    id.len() <= 255
        && id.starts_with(prefix)
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Stripe sends related objects either as an ID or, when expanded, as the whole object.
pub(crate) fn id_of(value: Option<&Value>) -> Option<&str> {
    let value = value?;
    value.as_str().or_else(|| value.get("id")?.as_str())
}

/// Billing period of a subscription. API versions from 2025-03-31 moved it onto the items.
fn subscription_period(sub: &Value) -> Option<(i64, i64)> {
    let read = |v: &Value| {
        Some((
            v.get("current_period_start")?.as_i64()?,
            v.get("current_period_end")?.as_i64()?,
        ))
    };
    read(sub).or_else(|| {
        sub.pointer("/items/data")?
            .as_array()?
            .iter()
            .filter_map(read)
            .max_by_key(|&(_, end)| end)
    })
}

/// When a subscription's access ends, given its current Stripe state.
fn subscription_access_end(sub: &Value) -> Result<i64> {
    let period = || {
        subscription_period(sub).ok_or_else(|| anyhow!("Stripe subscription has no billing period"))
    };
    match sub.get("status").and_then(Value::as_str).unwrap_or("") {
        "active" | "trialing" => Ok(period()?.1.saturating_add(RENEWAL_SLACK_SECS)),
        "past_due" => {
            let (start, end) = period()?;
            Ok(end.min(start.saturating_add(PAST_DUE_GRACE_SECS)))
        }
        _ => Ok(0),
    }
}

impl BillingService {
    /// List active SkyMux plans directly from Stripe (idempotently seeding both plans if absent).
    pub async fn list_or_seed_plans(&self, force_refresh: bool) -> Result<Vec<StripePlanPrice>> {
        self.list_or_seed_plans_with(force_refresh, None).await
    }

    async fn list_or_seed_plans_with(
        &self,
        force_refresh: bool,
        creds: Option<&StripeCredentials>,
    ) -> Result<Vec<StripePlanPrice>> {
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

        let fetched_creds;
        let creds = match creds {
            Some(creds) => creds,
            None => {
                fetched_creds = self.stripe.credentials().await?;
                &fetched_creds
            }
        };
        let mut plans = fetch_active_skymux_plans(&self.stripe, &creds.secret_key).await?;
        let missing: Vec<&SeedPlan> = SEED_PLANS
            .iter()
            .filter(|seed| !plans.iter().any(|p| p.plan_tier == seed.tier))
            .collect();
        if !missing.is_empty() {
            let products = self.stripe.plan_products(&creds.secret_key).await?;
            for seed in missing {
                self.seed_plan(&creds.secret_key, seed, &products).await?;
            }
            plans = fetch_active_skymux_plans(&self.stripe, &creds.secret_key).await?;
        }

        plans.sort_by_key(|p| p.unit_amount);
        let mut cache = self.plans_cache.lock().await;
        cache.fetched_at_unix = now;
        cache.plans = plans.clone();
        Ok(plans)
    }

    /// Creates a plan's Stripe product and price, reusing a product left without a price.
    async fn seed_plan(&self, secret_key: &str, seed: &SeedPlan, products: &[Value]) -> Result<()> {
        info!(plan_tier = seed.tier, "creating Stripe product and price");
        let existing = products
            .iter()
            .find(|p| p.pointer("/metadata/plan_tier").and_then(Value::as_str) == Some(seed.tier));
        let created;
        let product = match existing {
            Some(product) => product,
            None => {
                created = self
                    .stripe
                    .post(
                        secret_key,
                        "/v1/products",
                        &[
                            ("name", seed.name),
                            ("description", seed.description),
                            ("metadata[plan_tier]", seed.tier),
                            ("metadata[duration_hours]", seed.duration_hours),
                        ],
                        Some(&format!("skymux-seed-product-{}", seed.tier)),
                    )
                    .await?;
                &created
            }
        };
        let product_id =
            id_of(Some(product)).ok_or_else(|| anyhow!("Stripe product response missing id"))?;
        let mut form = vec![
            ("product", product_id),
            ("unit_amount", seed.unit_amount),
            ("currency", "usd"),
        ];
        if seed.recurring {
            form.push(("recurring[interval]", "month"));
        }
        self.stripe
            .post(
                secret_key,
                "/v1/prices",
                &form,
                Some(&format!("skymux-seed-price-{product_id}")),
            )
            .await?;
        Ok(())
    }

    pub(crate) async fn create_anonymous_checkout(
        &self,
        anon_id_hash: &str,
        plan_tier: &str,
        origin: &str,
        attempt: &str,
    ) -> Result<(String, String), CheckoutError> {
        let creds = self.stripe.credentials().await?;
        check_ready_to_sell(&creds, self.ledger.is_durable(), is_replit_deployment())
            .map_err(CheckoutError::NotReady)?;
        // Also proves that the database answers before any money moves.
        if self
            .ledger
            .active_subscription(anon_id_hash)
            .await?
            .is_some()
        {
            return Err(CheckoutError::AlreadySubscribed);
        }

        let plans = self.list_or_seed_plans_with(false, Some(&creds)).await?;
        let plan = plans
            .iter()
            .find(|p| p.plan_tier == plan_tier)
            .ok_or(CheckoutError::UnknownPlan)?;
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
            ("line_items[0][price]", &plan.price_id),
            ("line_items[0][quantity]", "1"),
            ("client_reference_id", anon_id_hash),
            ("metadata[anon_id_hash]", anon_id_hash),
            ("metadata[plan_tier]", &plan.plan_tier),
            ("metadata[duration_hours]", &duration_str),
            ("success_url", &success_url),
            ("cancel_url", &cancel_url),
        ];
        if plan.is_recurring {
            form.push(("subscription_data[metadata][anon_id_hash]", anon_id_hash));
            form.push(("subscription_data[metadata][plan_tier]", &plan.plan_tier));
        } else {
            form.push(("customer_creation", "if_required"));
        }

        // Scope browser retries to this account. A fresh attempt can buy another
        // identical pass, even while the first one is still active.
        let key = format!("checkout:{anon_id_hash}:{attempt}");
        let session = self
            .stripe
            .post(
                &creds.secret_key,
                "/v1/checkout/sessions",
                &form,
                Some(&key),
            )
            .await?;
        let url = session
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("Stripe Checkout response missing url"))?;
        let session_id = id_of(Some(&session)).unwrap_or("");
        Ok((url.to_string(), session_id.to_string()))
    }

    /// Looks a Checkout Session up at Stripe and grants its pass if it was paid. The success page
    /// calls this, so a buyer gets access even when the webhook is late.
    pub(crate) async fn claim_session(&self, session_id: &str) -> Result<SessionOutcome> {
        let creds = self.stripe.credentials().await?;
        let path = format!("/v1/checkout/sessions/{session_id}");
        let session = self.stripe.get(&creds.secret_key, &path).await?;
        self.apply_checkout_session(&session, &creds).await
    }

    pub(crate) async fn apply_checkout_session(
        &self,
        session: &Value,
        creds: &StripeCredentials,
    ) -> Result<SessionOutcome> {
        let metadata = |key: &str| session.get("metadata")?.get(key)?.as_str();
        let (Some(anon_id_hash), Some(plan_tier)) = (
            metadata("anon_id_hash").filter(|h| is_valid_sha256_hex(h)),
            metadata("plan_tier"),
        ) else {
            return Ok(SessionOutcome::NotSkyMux);
        };
        let payment_status = session.get("payment_status").and_then(Value::as_str);
        if !matches!(payment_status, Some("paid" | "no_payment_required")) {
            return Ok(SessionOutcome::NotPaidYet);
        }
        if let Some(subscription_id) = id_of(session.get("subscription")) {
            return self.sync_subscription(subscription_id, creds).await;
        }

        let hours: i64 = metadata("duration_hours")
            .and_then(|s| s.parse().ok())
            .unwrap_or(24)
            .clamp(1, 24 * 366);
        let session_id = id_of(Some(session))
            .filter(|id| is_checkout_session_id(id))
            .ok_or_else(|| anyhow!("Stripe session has no usable id"))?;
        self.grant(Grant {
            grant_id: session_id.to_string(),
            anon_id_hash: anon_id_hash.to_string(),
            plan_tier: plan_tier.to_string(),
            payment_intent: id_of(session.get("payment_intent")).map(str::to_string),
            granted_at: now_unix_secs() as i64,
            term: Term::Duration { secs: hours * 3600 },
        })
        .await
    }

    /// Copies a subscription's current state from Stripe. Holding the per-subscription ledger lock
    /// across the Stripe read and ledger write keeps concurrent or out-of-order events from
    /// overwriting a newer Stripe state with an older response.
    pub(crate) async fn sync_subscription(
        &self,
        subscription_id: &str,
        creds: &StripeCredentials,
    ) -> Result<SessionOutcome> {
        if !is_stripe_id(subscription_id, "sub_") {
            return Err(anyhow!("invalid Stripe subscription id"));
        }
        let mut sub_lock = self.ledger.lock_subscription(subscription_id).await?;
        let path = format!("/v1/subscriptions/{subscription_id}");
        let sub = self.stripe.get(&creds.secret_key, &path).await?;
        let metadata = |key: &str| sub.get("metadata")?.get(key)?.as_str();
        let outcome = match metadata("anon_id_hash").filter(|h| is_valid_sha256_hex(h)) {
            Some(anon_id_hash) => {
                let record = self
                    .ledger
                    .record_grant_locked(
                        Grant {
                            grant_id: subscription_id.to_string(),
                            anon_id_hash: anon_id_hash.to_string(),
                            plan_tier: metadata("plan_tier").unwrap_or("pro").to_string(),
                            payment_intent: None,
                            granted_at: now_unix_secs() as i64,
                            term: Term::Until {
                                unix: subscription_access_end(&sub)?,
                            },
                        },
                        &mut sub_lock,
                    )
                    .await?;
                self.finish_grant(record)
            }
            None => SessionOutcome::NotSkyMux,
        };
        sub_lock.release().await;
        Ok(outcome)
    }

    async fn grant(&self, grant: Grant) -> Result<SessionOutcome> {
        let record = self.ledger.record_grant(grant).await?;
        Ok(self.finish_grant(record))
    }

    fn finish_grant(&self, record: AnonAccountRecord) -> SessionOutcome {
        self.forget_cached_access(&record.anon_id_hash);
        info!(plan_tier = %record.plan_tier, active = record.is_active(), "recorded a payment");
        SessionOutcome::Granted(record)
    }

    /// Stops a subscription from renewing. Access continues to the end of the paid period.
    /// Returns `false` if this account has no subscription.
    pub(crate) async fn cancel_subscription(&self, anon_id_hash: &str) -> Result<bool> {
        let Some(subscription_id) = self.ledger.active_subscription(anon_id_hash).await? else {
            return Ok(false);
        };
        let creds = self.stripe.credentials().await?;
        self.stripe
            .post(
                &creds.secret_key,
                &format!("/v1/subscriptions/{subscription_id}"),
                &[("cancel_at_period_end", "true")],
                None,
            )
            .await?;
        Ok(true)
    }

    /// Ends the pass bought with a refunded or disputed payment.
    pub(crate) async fn refund_payment(&self, payment_intent: &str) -> Result<()> {
        let changed = self.ledger.record_refund(payment_intent).await?;
        for anon_id_hash in &changed {
            self.forget_cached_access(anon_id_hash);
        }
        if changed.is_empty() {
            warn!("a refund or dispute matched no pass; refunded subscriptions must also be canceled in Stripe");
        }
        Ok(())
    }
}

pub(crate) fn is_checkout_session_id(id: &str) -> bool {
    is_stripe_id(id, "cs_")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn creds(key: &str, webhook: Option<&str>) -> StripeCredentials {
        StripeCredentials {
            secret_key: key.to_string(),
            webhook_secret: webhook.map(str::to_string),
        }
    }

    #[test]
    fn selling_requires_storage_webhooks_and_a_live_key_in_public() {
        let live = creds("sk_live_x", Some("whsec"));
        assert!(check_ready_to_sell(&live, true, true).is_ok());
        assert!(check_ready_to_sell(&live, false, true).is_err());
        assert!(check_ready_to_sell(&creds("sk_live_x", None), true, true).is_err());
        let test = creds("sk_test_x", None);
        assert!(check_ready_to_sell(&test, false, false).is_ok());
        assert!(check_ready_to_sell(&test, true, true).is_err());
    }

    #[test]
    fn subscription_period_is_read_from_old_and_new_stripe_versions() {
        let old = serde_json::json!({
            "status": "active", "current_period_start": 1_000, "current_period_end": 9_000_000
        });
        let new = serde_json::json!({
            "status": "active",
            "items": { "data": [{ "current_period_start": 1_000, "current_period_end": 9_000_000 }] }
        });
        let expected = 9_000_000 + RENEWAL_SLACK_SECS;
        assert_eq!(subscription_access_end(&old).unwrap(), expected);
        assert_eq!(subscription_access_end(&new).unwrap(), expected);

        let mut unpaid = new.clone();
        unpaid["status"] = "past_due".into();
        assert_eq!(
            subscription_access_end(&unpaid).unwrap(),
            1_000 + PAST_DUE_GRACE_SECS
        );
        unpaid["status"] = "canceled".into();
        assert_eq!(subscription_access_end(&unpaid).unwrap(), 0);
        assert!(subscription_access_end(&serde_json::json!({ "status": "active" })).is_err());
    }
}
