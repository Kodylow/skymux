//! Purchase attempts through the checkout HTTP endpoint.

use super::{Shop, ATTEMPT};
use serde_json::json;

#[tokio::test]
async fn checkout_retries_share_one_session_but_new_purchases_do_not() {
    let shop = Shop::open();
    let path = "/api/billing/checkout";
    let mut buy = json!({
        "account_code": shop.code(), "plan_tier": "flight_pass",
        "attempt_id": ATTEMPT
    });
    let (first, retry) = tokio::join!(shop.post(path, buy.clone()), shop.post(path, buy.clone()));
    assert_eq!(first.0, "200");
    assert_eq!(retry, first);
    buy["attempt_id"] = json!("1123456789abcdef0123456789abcdef");
    let (status, next) = shop.post(path, buy.clone()).await;
    assert_eq!(status, "200");
    assert_ne!(next["session_id"], first.1["session_id"]);
    buy["account_code"] = json!(shop.code());
    let (status, other) = shop.post(path, buy).await;
    assert_eq!(status, "200");
    assert_ne!(other["session_id"], next["session_id"]);
}

#[tokio::test]
async fn checkout_finds_plans_past_the_first_page_and_rejects_bad_requests() {
    let shop = Shop::open();
    let code = shop.code();
    let (status, body) = shop
        .post(
            "/api/billing/checkout",
            json!({ "account_code": code, "attempt_id": ATTEMPT, "plan_tier": "flight_pass" }),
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
        (json!({ "account_code": code, "plan_tier": "pro" }), "400"),
        (json!({ "attempt_id": ATTEMPT, "plan_tier": "pro" }), "400"),
        (
            json!({ "account_code": code, "attempt_id": "bad", "plan_tier": "pro" }),
            "400",
        ),
        (
            json!({ "account_code": code, "attempt_id": ATTEMPT, "plan_tier": "price_1c" }),
            "400",
        ),
        (
            json!({ "account_code": "SKYMUX-MYVACATION", "attempt_id": ATTEMPT, "plan_tier": "flight_pass" }),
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
