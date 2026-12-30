//! In-memory Stripe stand-in and end-to-end payment stories driven through the HTTP handler.

use super::stripe_client::{StripeApi, StripeCredentials};
use super::{handle_billing_request, hash_anon_code, BillingService};
use crate::clock::now_unix_secs;
use anyhow::{anyhow, Result};
use ring::hmac;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const WEBHOOK_SECRET: &str = "whsec_fake";
const DAY: i64 = 86_400;

/// Path and form fields of one POST.
type Posted = (String, Vec<(String, String)>);

pub(crate) struct FakeStripe {
    pub(crate) credentials: StripeCredentials,
    credential_fetches: Arc<AtomicUsize>,
    /// Responses to GET, by path. A missing path fails like an unreachable Stripe.
    objects: Arc<Mutex<HashMap<String, Value>>>,
    posts: Arc<Mutex<Vec<Posted>>>,
}

impl FakeStripe {
    pub(crate) fn credentials(&self) -> StripeCredentials {
        self.credential_fetches.fetch_add(1, Ordering::Relaxed);
        self.credentials.clone()
    }
    pub(crate) fn get(&self, path: &str) -> Result<Value> {
        self.objects
            .lock()
            .unwrap()
            .get(path)
            .cloned()
            .ok_or_else(|| anyhow!("Stripe unreachable: secret detail"))
    }

    pub(crate) fn post(&self, path: &str, form: &[(&str, &str)]) -> Result<Value> {
        let owned = form
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        self.posts.lock().unwrap().push((path.to_string(), owned));
        Ok(json!({ "id": "cs_test_new", "url": "https://checkout.stripe.com/c/pay/cs_test_new" }))
    }
}

struct Shop {
    svc: Arc<BillingService>,
    credential_fetches: Arc<AtomicUsize>,
    objects: Arc<Mutex<HashMap<String, Value>>>,
    posts: Arc<Mutex<Vec<Posted>>>,
}

impl Shop {
    fn open() -> Self {
        let credential_fetches: Arc<AtomicUsize> = Arc::default();
        let objects: Arc<Mutex<HashMap<String, Value>>> = Arc::default();
        let posts: Arc<Mutex<Vec<_>>> = Arc::default();
        let mut svc = BillingService::new_with_db_url(None);
        svc.stripe = StripeApi::Fake(FakeStripe {
            credentials: StripeCredentials {
                secret_key: "sk_test_fake".to_string(),
                webhook_secret: Some(WEBHOOK_SECRET.to_string()),
            },
            credential_fetches: credential_fetches.clone(),
            objects: objects.clone(),
            posts: posts.clone(),
        });
        let shop = Self {
            svc: Arc::new(svc),
            credential_fetches,
            objects,
            posts,
        };
        // Two pages of products: the plans are behind someone else's product.
        shop.put(
            "/v1/products?active=true&limit=100",
            json!({ "has_more": true, "data": [{ "id": "prod_other", "metadata": {} }] }),
        );
        shop.put(
            "/v1/products?active=true&limit=100&starting_after=prod_other",
            json!({ "has_more": false, "data": [
                { "id": "prod_f", "name": "Pass", "metadata": { "plan_tier": "flight_pass", "duration_hours": "24" } },
                { "id": "prod_p", "name": "Pro", "metadata": { "plan_tier": "pro", "duration_hours": "744" } }
            ]}),
        );
        shop.put(
            "/v1/prices?active=true&limit=100",
            json!({ "has_more": false, "data": [
                { "id": "price_f", "product": "prod_f", "unit_amount": 499, "currency": "usd" },
                { "id": "price_p", "product": "prod_p", "unit_amount": 1499, "currency": "usd",
                  "recurring": { "interval": "month" } }
            ]}),
        );
        shop
    }

    fn put(&self, path: &str, value: Value) {
        self.objects.lock().unwrap().insert(path.to_string(), value);
    }

    async fn call(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> (String, Value) {
        let headers: Vec<_> = headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let ip = "203.0.113.9".parse().unwrap();
        let (status, _, body) =
            handle_billing_request(&self.svc, ip, method, path, &headers, body).await;
        let text = String::from_utf8(body).unwrap();
        assert!(!text.contains("secret detail"), "leaked: {text}");
        (
            status[..3].to_string(),
            serde_json::from_str(&text).unwrap(),
        )
    }

    async fn post(&self, path: &str, body: Value) -> (String, Value) {
        self.call("POST", path, &[], body.to_string().as_bytes())
            .await
    }

    async fn event(&self, event_type: &str, object: Value) -> String {
        let body = json!({ "type": event_type, "data": { "object": object } }).to_string();
        let ts = now_unix_secs();
        let key = hmac::Key::new(hmac::HMAC_SHA256, WEBHOOK_SECRET.as_bytes());
        let mac = hmac::sign(&key, format!("{ts}.{body}").as_bytes());
        let hex: String = mac.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        let sig = format!("t={ts},v1={hex}");
        self.call(
            "POST",
            "/api/stripe/webhook",
            &[("stripe-signature", &sig)],
            body.as_bytes(),
        )
        .await
        .0
    }

    /// Seconds of access left on a code, as the apps see it.
    async fn seconds_left(&self, code: &str) -> i64 {
        let (status, body) = self
            .call(
                "GET",
                "/api/billing/status",
                &[("x-skymux-account", code)],
                b"",
            )
            .await;
        assert_eq!(status, "200");
        if body["active"] == json!(false) {
            return 0;
        }
        body["active_until_unix"].as_i64().unwrap() - now_unix_secs() as i64
    }

    fn code(&self) -> String {
        self.svc.generate_anon_code().unwrap().0
    }
}

fn session(id: &str, code: &str, payment_status: &str) -> Value {
    json!({
        "id": format!("cs_test_{id}"),
        "payment_status": payment_status,
        "payment_intent": format!("pi_{id}"),
        // Opened 23 hours before paying: the buyer must still get a full day.
        "created": now_unix_secs() as i64 - 23 * 3600,
        "customer_details": { "email": "buyer@example.com" },
        "metadata": {
            "anon_id_hash": hash_anon_code(code), "plan_tier": "flight_pass", "duration_hours": "24"
        }
    })
}

fn subscription(code: &str, status: &str, end: i64) -> Value {
    json!({
        "id": "sub_1", "status": status,
        "items": { "data": [{ "current_period_start": end - 30 * DAY, "current_period_end": end }] },
        "metadata": { "anon_id_hash": hash_anon_code(code), "plan_tier": "pro" }
    })
}

fn about(actual: i64, expected: i64) {
    assert!((actual - expected).abs() <= 5, "{actual} is not {expected}");
}

#[tokio::test]
async fn repeated_deliveries_grant_one_full_day_and_second_purchase_adds_another() {
    let shop = Shop::open();
    let code = shop.code();
    let first = session("one", &code, "paid");
    for _ in 0..3 {
        assert_eq!(
            shop.event("checkout.session.completed", first.clone())
                .await,
            "200"
        );
    }
    shop.put("/v1/checkout/sessions/cs_test_one", first);
    let (status, body) = shop
        .post(
            "/api/billing/claim-session",
            json!({ "session_id": "cs_test_one" }),
        )
        .await;
    assert_eq!((status.as_str(), &body["activated"]), ("200", &json!(true)));
    about(shop.seconds_left(&code).await, DAY);

    shop.event("checkout.session.completed", session("two", &code, "paid"))
        .await;
    about(shop.seconds_left(&code).await, 2 * DAY);
}

#[tokio::test]
async fn refund_and_dispute_end_the_pass_and_reloading_does_not_restore_it() {
    for (event, object) in [
        (
            "charge.refunded",
            json!({ "refunded": true, "payment_intent": "pi_one" }),
        ),
        (
            "charge.dispute.created",
            json!({ "payment_intent": "pi_one" }),
        ),
    ] {
        let shop = Shop::open();
        let code = shop.code();
        let paid = session("one", &code, "paid");
        shop.event("checkout.session.completed", paid.clone()).await;
        shop.event(
            "charge.refunded",
            json!({ "refunded": false, "payment_intent": "pi_one" }),
        )
        .await;
        about(shop.seconds_left(&code).await, DAY);

        assert_eq!(shop.event(event, object).await, "200");
        assert_eq!(shop.seconds_left(&code).await, 0);
        assert!(shop.svc.admit(&code).await.is_err());

        // Stripe still reports a refunded session as paid.
        shop.put("/v1/checkout/sessions/cs_test_one", paid);
        let (status, body) = shop
            .post(
                "/api/billing/claim-session",
                json!({ "session_id": "cs_test_one" }),
            )
            .await;
        assert_eq!((status.as_str(), &body["ok"]), ("402", &json!(false)));
        assert_eq!(shop.seconds_left(&code).await, 0);
    }
}

#[tokio::test]
async fn unfinished_payment_and_stripe_outage_are_reported_differently() {
    let shop = Shop::open();
    let code = shop.code();
    let claim = json!({ "session_id": "cs_test_bank" });

    let (status, body) = shop.post("/api/billing/claim-session", claim.clone()).await;
    assert_eq!((status.as_str(), &body["pending"]), ("503", &json!(true)));

    let unpaid = session("bank", &code, "unpaid");
    assert_eq!(
        shop.event("checkout.session.completed", unpaid.clone())
            .await,
        "200"
    );
    shop.put("/v1/checkout/sessions/cs_test_bank", unpaid);
    let (status, body) = shop.post("/api/billing/claim-session", claim).await;
    assert_eq!((status.as_str(), &body["pending"]), ("402", &json!(true)));
    assert_eq!(shop.seconds_left(&code).await, 0);

    let cleared = session("bank", &code, "paid");
    shop.event("checkout.session.async_payment_succeeded", cleared)
        .await;
    about(shop.seconds_left(&code).await, DAY);
}

#[tokio::test]
async fn subscription_follows_stripe_and_ignores_stale_events() {
    let shop = Shop::open();
    let code = shop.code();
    let now = now_unix_secs() as i64;
    let path = "/v1/subscriptions/sub_1";
    let mut checkout = session("sub", &code, "paid");
    checkout["subscription"] = json!("sub_1");
    checkout["payment_intent"] = Value::Null;

    // Stripe cannot be read: ask it to resend rather than dropping the payment.
    assert_eq!(
        shop.event("checkout.session.completed", checkout.clone())
            .await,
        "500"
    );
    let active = subscription(&code, "active", now + 30 * DAY);
    shop.put(path, active.clone());
    shop.event("checkout.session.completed", checkout.clone())
        .await;
    about(shop.seconds_left(&code).await, 30 * DAY + 3600);

    // A second purchase on a subscribed code would buy nothing.
    let buy = json!({ "account_code": code, "plan_tier": "flight_pass" });
    assert_eq!(shop.post("/api/billing/checkout", buy).await.0, "409");

    let (status, _) = shop
        .post("/api/billing/cancel", json!({ "account_code": code }))
        .await;
    assert_eq!(status, "200");
    assert_eq!(
        shop.posts.lock().unwrap().last().unwrap(),
        &(
            path.to_string(),
            vec![("cancel_at_period_end".to_string(), "true".to_string())]
        )
    );

    // Renewal extends; a failed renewal keeps three days; cancellation ends it.
    shop.put(path, subscription(&code, "active", now + 60 * DAY));
    shop.event("customer.subscription.updated", active.clone())
        .await;
    about(shop.seconds_left(&code).await, 60 * DAY + 3600);
    shop.put(path, subscription(&code, "past_due", now + 30 * DAY));
    shop.event("customer.subscription.updated", active.clone())
        .await;
    about(shop.seconds_left(&code).await, 3 * DAY);
    shop.put(path, subscription(&code, "canceled", now + 30 * DAY));
    shop.event("customer.subscription.deleted", active.clone())
        .await;
    // Late "active" event and success page reload after the cancellation.
    shop.event("customer.subscription.updated", active).await;
    shop.event("checkout.session.completed", checkout).await;
    assert_eq!(shop.seconds_left(&code).await, 0);
}

#[tokio::test]
async fn other_products_on_the_account_are_accepted_and_ignored() {
    let shop = Shop::open();
    let foreign = json!({ "id": "cs_test_x", "payment_status": "paid", "metadata": {} });
    assert_eq!(
        shop.event("checkout.session.completed", foreign.clone())
            .await,
        "200"
    );
    let foreign_sub = json!({ "id": "sub_x", "status": "active", "metadata": {} });
    assert_eq!(
        shop.event("customer.subscription.updated", foreign_sub)
            .await,
        "200"
    );
    shop.put("/v1/checkout/sessions/cs_test_x", foreign);
    let claim = json!({ "session_id": "cs_test_x" });
    assert_eq!(
        shop.post("/api/billing/claim-session", claim).await.0,
        "404"
    );
}

#[tokio::test]
async fn checkout_finds_plans_past_the_first_page_and_rejects_bad_requests() {
    let shop = Shop::open();
    let code = shop.code();
    let (status, body) = shop
        .post(
            "/api/billing/checkout",
            json!({ "account_code": code, "plan_tier": "flight_pass" }),
        )
        .await;
    assert_eq!(status, "200", "{body}");
    let posts = shop.posts.lock().unwrap().clone();
    // One call: the plans were found, so no duplicate products were created.
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].0, "/v1/checkout/sessions");
    assert!(
        !format!("{posts:?}").contains(&code),
        "raw code sent to Stripe"
    );

    for (bad, expected) in [
        (
            json!({ "account_code": code, "plan_tier": "price_1c" }),
            "400",
        ),
        (
            json!({ "account_code": "SKYMUX-MYVACATION", "plan_tier": "flight_pass" }),
            "400",
        ),
    ] {
        assert_eq!(shop.post("/api/billing/checkout", bad).await.0, expected);
    }
    let (status, _) = shop
        .call(
            "POST",
            "/api/stripe/webhook",
            &[("stripe-signature", "t=-9223372036854775808,v1=00")],
            b"{}",
        )
        .await;
    assert_eq!(status, "400");
}

#[tokio::test]
async fn each_billing_request_fetches_stripe_credentials_at_most_once() {
    let shop = Shop::open();
    let code = shop.code();
    let now = now_unix_secs() as i64;
    let fetches = || shop.credential_fetches.load(Ordering::Relaxed);

    // Cold-cache checkout loads plans and creates the session with one credentials fetch.
    let (status, _) = shop
        .post(
            "/api/billing/checkout",
            json!({ "account_code": code, "plan_tier": "flight_pass" }),
        )
        .await;
    assert_eq!(status, "200");
    assert_eq!(fetches(), 1);

    // Subscription webhook verifies the signature and syncs the subscription with one fetch.
    let mut checkout = session("sub", &code, "paid");
    checkout["subscription"] = json!("sub_1");
    checkout["payment_intent"] = Value::Null;
    shop.put(
        "/v1/subscriptions/sub_1",
        subscription(&code, "active", now + 30 * DAY),
    );
    shop.put("/v1/checkout/sessions/cs_test_sub", checkout.clone());
    assert_eq!(
        shop.event("checkout.session.completed", checkout).await,
        "200"
    );
    assert_eq!(fetches(), 2);

    // Claiming a subscription checkout session fetches credentials once too.
    let (status, _) = shop
        .post(
            "/api/billing/claim-session",
            json!({ "session_id": "cs_test_sub" }),
        )
        .await;
    assert_eq!(status, "200");
    assert_eq!(fetches(), 3);
}

#[tokio::test]
async fn billing_status_shares_cache_with_admission_and_skips_db_for_malformed_codes() {
    let shop = Shop::open();
    let code = shop.code();
    shop.event("checkout.session.completed", session("one", &code, "paid"))
        .await;
    assert_eq!(shop.svc.ledger.lookups(), 0);

    // Malformed codes never touch the database.
    let (status, body) = shop
        .call(
            "GET",
            "/api/billing/status",
            &[("x-skymux-account", "not-a-valid-code")],
            b"",
        )
        .await;
    assert_eq!((status.as_str(), &body["active"]), ("200", &json!(false)));
    assert_eq!(shop.svc.ledger.lookups(), 0);

    // Status polls and tunnel admissions share one cached lookup.
    about(shop.seconds_left(&code).await, DAY);
    about(shop.seconds_left(&code).await, DAY);
    let _lease = shop.svc.admit(&code).await.unwrap();
    assert_eq!(shop.svc.ledger.lookups(), 1);
}
