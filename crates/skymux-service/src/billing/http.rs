use super::checkout::{is_checkout_session_id, CheckoutError, SessionOutcome};
use super::code::{hash_anon_code, is_valid_anon_code_format};
use super::ledger::AnonAccountRecord;
use super::state::BillingService;
use super::webhook::WebhookError;
use serde_json::{json, Value};
use std::sync::Arc;
use tracing::warn;

const LANDING_HTML: &str = include_str!("../landing.html");
const RACE_HTML: &str = include_str!("../race.html");
const PRICING_HTML: &str = include_str!("assets/pricing.html");
const CHECKOUT_SUCCESS_HTML: &str = include_str!("assets/checkout_success.html");
const PRIVACY_HTML: &str = include_str!("assets/privacy.html");

/// Contact address on `/privacy` and for Flight Pass refunds. The policy, every link to it and the
/// refund offer stay hidden until this is set, so none is ever published without a contact.
const SUPPORT_EMAIL_ENV: &str = "SKYMUX_SUPPORT_EMAIL";
const PRIVACY_LINK_SLOT: &str = "<!--privacy-link-->";
const REFUND_SLOT: &str = "<!--refund-->";

/// Returns `true` if the HTTP path belongs to SkyMux's pure-Rust landing & anonymous billing routes.
pub fn is_billing_path(path: &str) -> bool {
    matches!(
        path,
        "/landing"
            | "/race"
            | "/pricing"
            | "/privacy"
            | "/checkout/success"
            | "/checkout/cancel"
            | "/api/billing/plans"
            | "/api/billing/anon-account"
            | "/api/billing/checkout"
            | "/api/billing/claim-session"
            | "/api/billing/cancel"
            | "/api/billing/status"
            | "/api/stripe/webhook"
    )
}

/// Handles any billing HTTP request and returns `(status_line, content_type, body_bytes)`.
pub async fn handle_billing_request(
    billing: &Arc<BillingService>,
    peer_ip: std::net::IpAddr,
    method: &str,
    path: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> (&'static str, &'static str, Vec<u8>) {
    match (method, path) {
        ("HEAD", "/landing")
        | ("HEAD", "/race")
        | ("HEAD", "/pricing")
        | ("HEAD", "/checkout/cancel")
        | ("HEAD", "/checkout/success") => ("200 OK", "text/html; charset=utf-8", Vec::new()),
        ("GET", "/landing") => (
            "200 OK",
            "text/html; charset=utf-8",
            with_contact(LANDING_HTML, support_email().as_deref()),
        ),
        ("GET", "/race") => (
            "200 OK",
            "text/html; charset=utf-8",
            with_contact(RACE_HTML, support_email().as_deref()),
        ),
        ("GET" | "HEAD", "/privacy") => match support_email() {
            Some(_) if method == "HEAD" => ("200 OK", "text/html; charset=utf-8", Vec::new()),
            Some(email) => (
                "200 OK",
                "text/html; charset=utf-8",
                privacy_page(&email).into_bytes(),
            ),
            None => json_response(error("404 Not Found", "Not found")),
        },
        ("GET", "/pricing") | ("GET", "/checkout/cancel") => (
            "200 OK",
            "text/html; charset=utf-8",
            with_contact(PRICING_HTML, support_email().as_deref()),
        ),
        ("GET", "/checkout/success") => (
            "200 OK",
            "text/html; charset=utf-8",
            CHECKOUT_SUCCESS_HTML.as_bytes().to_vec(),
        ),
        ("GET", "/api/billing/plans") => json_response(plans(billing).await),
        ("POST", "/api/stripe/webhook") => json_response(webhook(billing, headers, body).await),
        ("GET", "/api/billing/status") => {
            let allowed = billing.read_rate_limit.check_and_record(peer_ip).is_ok();
            json_response(if allowed {
                status(billing, headers).await
            } else {
                too_many_requests()
            })
        }
        ("POST", "/api/billing/anon-account") => json_response(anon_account(billing)),
        (
            "POST",
            "/api/billing/checkout" | "/api/billing/claim-session" | "/api/billing/cancel",
        ) => {
            if billing.write_rate_limit.check_and_record(peer_ip).is_err() {
                return json_response(too_many_requests());
            }
            let Ok(request) = serde_json::from_slice::<Value>(body) else {
                return json_response(error("400 Bad Request", "Invalid JSON body"));
            };
            json_response(match path {
                "/api/billing/checkout" => checkout(billing, headers, &request).await,
                "/api/billing/cancel" => cancel(billing, &request).await,
                _ => claim_session(billing, &request).await,
            })
        }
        _ => json_response(error("404 Not Found", "Not found")),
    }
}

fn support_email() -> Option<String> {
    parse_support_email(&std::env::var(SUPPORT_EMAIL_ENV).ok()?)
}

/// Accepts plain addresses only. The value goes into HTML, so anything unusual is refused.
fn parse_support_email(raw: &str) -> Option<String> {
    let email = raw.trim();
    let (local, domain) = email.split_once('@')?;
    let plain = |s: &str, extra: &[u8]| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
    };
    (plain(local, b"._+-") && plain(domain, b".-") && domain.contains('.'))
        .then(|| email.to_string())
}

fn privacy_page(email: &str) -> String {
    PRIVACY_HTML.replace("{{SUPPORT_EMAIL}}", email)
}

/// Fills in what a page may only say when people have an address to write to.
fn with_contact(page: &str, email: Option<&str>) -> Vec<u8> {
    let (link, refund) = match email {
        Some(email) => (
            r#"<a href="/privacy">Privacy</a>"#,
            format!(
                "<p><b>Full refund within 7 days if it does not help on your flight.</b> Email \
                 <a href=\"mailto:{email}?subject=Flight%20Pass%20refund\">{email}</a> from the \
                 address you used at checkout.</p>"
            ),
        ),
        None => ("", String::new()),
    };
    page.replace(PRIVACY_LINK_SLOT, link)
        .replace(REFUND_SLOT, &refund)
        .into_bytes()
}

type ApiResponse = (&'static str, Value);

const INVALID_CODE: &str = "That code is incomplete. Paste the full SKYMUX-... code.";
const TRY_AGAIN: &str = "Something went wrong on our side. Please try again in a moment.";

fn json_response((status, body): ApiResponse) -> (&'static str, &'static str, Vec<u8>) {
    (status, "application/json", format!("{body}\n").into_bytes())
}

/// `message` is shown to buyers. Internal details belong in the log, never here.
fn error(status: &'static str, message: &str) -> ApiResponse {
    (status, json!({ "ok": false, "error": message }))
}

fn too_many_requests() -> ApiResponse {
    error(
        "429 Too Many Requests",
        "Too many billing requests; retry shortly",
    )
}

async fn plans(billing: &BillingService) -> ApiResponse {
    match billing.list_or_seed_plans(false).await {
        Ok(plans) => {
            let list: Vec<Value> = plans.iter().map(|p| p.to_json()).collect();
            (
                "200 OK",
                json!({ "ok": true, "zero_pii": true, "plans": list }),
            )
        }
        Err(e) => {
            warn!(error = %e, "failed to list Stripe plans");
            error(
                "502 Bad Gateway",
                "Plans are unavailable right now. Please try again in a moment.",
            )
        }
    }
}

/// Creates a code without storing anything. It gets a database row once it is paid for.
fn anon_account(billing: &BillingService) -> ApiResponse {
    match billing.generate_anon_code() {
        Ok((code, hash)) => (
            "200 OK",
            json!({
                "ok": true,
                "account_code": code,
                "anon_id_prefix": &hash[..12],
                "zero_pii": true,
                "warning": "Save this code on your device. SkyMux stores only its SHA-256 hash and cannot recover lost codes."
            }),
        ),
        Err(e) => {
            warn!(error = %e, "could not generate an account code");
            error("500 Internal Server Error", TRY_AGAIN)
        }
    }
}

async fn checkout(
    billing: &BillingService,
    headers: &[(String, String)],
    request: &Value,
) -> ApiResponse {
    let Some(plan_tier) = request.get("plan_tier").and_then(Value::as_str) else {
        return error("400 Bad Request", "plan_tier is required");
    };
    let existing = request
        .get("account_code")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (raw_code, newly_generated) = match existing {
        Some(code) if is_valid_anon_code_format(code) => (code.to_string(), false),
        Some(_) => return error("400 Bad Request", INVALID_CODE),
        None => match billing.generate_anon_code() {
            Ok((code, _)) => (code, true),
            Err(e) => {
                warn!(error = %e, "could not generate an account code");
                return error("500 Internal Server Error", TRY_AGAIN);
            }
        },
    };
    let anon_id_hash = hash_anon_code(&raw_code);
    let origin = public_origin(headers);
    match billing
        .create_anonymous_checkout(&anon_id_hash, plan_tier, &origin)
        .await
    {
        Ok((url, session_id)) => {
            let mut body = json!({
                "ok": true,
                "url": url,
                "session_id": session_id,
                "anon_id_prefix": &anon_id_hash[..12],
                "zero_pii": true,
            });
            if newly_generated {
                body["account_code"] = Value::String(raw_code);
            }
            ("200 OK", body)
        }
        Err(CheckoutError::UnknownPlan) => error(
            "400 Bad Request",
            "That plan is no longer available. Reload the page and pick again.",
        ),
        Err(CheckoutError::AlreadySubscribed) => error(
            "409 Conflict",
            "This code already has an active subscription, so there is nothing more to buy.",
        ),
        Err(CheckoutError::NotReady(reason)) => {
            warn!(reason, "checkout is closed until payment setup is complete");
            error(
                "503 Service Unavailable",
                "Passes are not on sale right now. You have not been charged.",
            )
        }
        Err(CheckoutError::Failed(e)) => {
            warn!(error = %e, "checkout creation failed");
            error(
                "502 Bad Gateway",
                "Checkout could not be opened. You have not been charged. Please try again.",
            )
        }
    }
}

async fn claim_session(billing: &BillingService, request: &Value) -> ApiResponse {
    let Some(session_id) = request
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|id| is_checkout_session_id(id))
    else {
        return error("400 Bad Request", "A valid session_id is required");
    };
    match billing.claim_session(session_id).await {
        Ok(SessionOutcome::Granted(record)) if record.is_active() => (
            "200 OK",
            json!({
                "ok": true,
                "activated": true,
                "plan_tier": record.plan_tier,
                "active_until_unix": record.active_until_unix,
                "anon_id_prefix": &record.anon_id_hash[..12],
                "zero_pii": true,
            }),
        ),
        Ok(SessionOutcome::Granted(_)) => error(
            "402 Payment Required",
            "This pass has ended or was refunded.",
        ),
        Ok(SessionOutcome::NotPaidYet) => pending(
            "402 Payment Required",
            "Your payment is still processing. The pass starts as soon as it clears.",
        ),
        Ok(SessionOutcome::NotSkyMux) => {
            error("404 Not Found", "That payment is not for a SkyMux pass.")
        }
        Err(e) => {
            warn!(error = %e, "could not confirm a checkout session");
            pending(
                "503 Service Unavailable",
                "We could not confirm your payment yet. If you paid, your pass will still start.",
            )
        }
    }
}

/// A failure that is worth asking about again in a few seconds.
fn pending(status: &'static str, message: &str) -> ApiResponse {
    (
        status,
        json!({ "ok": false, "pending": true, "error": message }),
    )
}

async fn cancel(billing: &BillingService, request: &Value) -> ApiResponse {
    let code = request.get("account_code").and_then(Value::as_str);
    let Some(code) = code.filter(|c| is_valid_anon_code_format(c)) else {
        return error("400 Bad Request", INVALID_CODE);
    };
    match billing.cancel_subscription(&hash_anon_code(code)).await {
        Ok(true) => ("200 OK", json!({ "ok": true, "canceled": true })),
        Ok(false) => error("404 Not Found", "This code has no active subscription."),
        Err(e) => {
            warn!(error = %e, "could not cancel a subscription");
            error(
                "502 Bad Gateway",
                "The subscription was not canceled. Please try again in a moment.",
            )
        }
    }
}

async fn status(billing: &Arc<BillingService>, headers: &[(String, String)]) -> ApiResponse {
    let code = header(headers, "x-skymux-account")
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let Some(code) = code else {
        return error("400 Bad Request", "Provide the X-SkyMux-Account header");
    };
    let anon_id_hash = hash_anon_code(code);
    let record = if is_valid_anon_code_format(code) {
        match billing.account(&anon_id_hash).await {
            Ok(record) => record,
            Err(e) => {
                warn!(error = %e, "could not read a pass");
                return error("503 Service Unavailable", TRY_AGAIN);
            }
        }
    } else {
        AnonAccountRecord::free(&anon_id_hash)
    };
    let active = record.is_active();
    (
        "200 OK",
        json!({
            "ok": true,
            "active": active,
            "plan_tier": if active { record.plan_tier.as_str() } else { "free" },
            "active_until_unix": record.active_until_unix,
            "anon_id_prefix": &anon_id_hash[..12],
            "zero_pii": true,
        }),
    )
}

async fn webhook(
    billing: &BillingService,
    headers: &[(String, String)],
    body: &[u8],
) -> ApiResponse {
    let Some(signature) = header(headers, "stripe-signature") else {
        return error("400 Bad Request", "Missing Stripe-Signature");
    };
    match billing.handle_stripe_webhook(body, signature).await {
        Ok(()) => ("200 OK", json!({ "received": true })),
        Err(WebhookError::Rejected(e)) => {
            warn!(error = %e, "rejected a Stripe webhook");
            error("400 Bad Request", "Webhook verification failed")
        }
        Err(WebhookError::Unprocessed(e)) => {
            warn!(error = %e, "could not process a Stripe webhook; Stripe will resend it");
            error(
                "500 Internal Server Error",
                "Webhook could not be processed",
            )
        }
    }
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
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

/// The site buyers return to after paying.
///
/// `SKYMUX_PUBLIC_ORIGIN` wins. On Replit only the app's own domains are accepted, so a forged
/// Host header cannot send a paid buyer's session to another site.
fn public_origin(headers: &[(String, String)]) -> String {
    let configured = std::env::var("SKYMUX_PUBLIC_ORIGIN").ok();
    if let Some(origin) = configured
        .as_deref()
        .map(|o| o.trim().trim_end_matches('/'))
        .filter(|o| o.starts_with("https://"))
    {
        return origin.to_string();
    }
    let own_domains = std::env::var("REPLIT_DOMAINS").unwrap_or_default();
    origin_for(headers, &own_domains)
}

fn origin_for(headers: &[(String, String)], own_domains: &str) -> String {
    let own: Vec<String> = own_domains
        .split(',')
        .filter_map(sanitize_host_header)
        .collect();
    let requested = ["x-forwarded-host", "host"]
        .iter()
        .find_map(|name| header(headers, name).and_then(sanitize_host_header));
    let host = match (requested, own.first()) {
        (Some(host), None) => host,
        (Some(host), Some(_)) if own.contains(&host) => host,
        (_, Some(first)) => first.clone(),
        (None, None) => "skymux.replit.app".to_string(),
    };
    let is_local = host.starts_with("127.0.0.1") || host.starts_with("localhost");
    let proto = header(headers, "x-forwarded-proto")
        .map(|v| v.split(',').next().unwrap_or(v).trim())
        .filter(|p| matches!(*p, "http" | "https"))
        .unwrap_or(if is_local { "http" } else { "https" });
    format!("{proto}://{host}")
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn headers(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn buyers_only_return_to_our_own_domains() {
        let forged = headers(&[("host", "evil.example")]);
        assert_eq!(
            origin_for(&forged, "skymux.replit.app,skymux.dev"),
            "https://skymux.replit.app"
        );
        let own = headers(&[("host", "skymux.dev")]);
        assert_eq!(
            origin_for(&own, "skymux.replit.app,skymux.dev"),
            "https://skymux.dev"
        );
        let local = headers(&[("host", "127.0.0.1:5000")]);
        assert_eq!(origin_for(&local, ""), "http://127.0.0.1:5000");
    }

    #[test]
    fn support_email_must_be_a_plain_address() {
        assert_eq!(
            parse_support_email(" help+wifi@skymux.example \n").as_deref(),
            Some("help+wifi@skymux.example")
        );
        for bad in [
            "",
            "help",
            "@a.b",
            "a@b",
            "a@b@c.d",
            "\"><b>@a.b",
            "a b@c.d",
        ] {
            assert_eq!(parse_support_email(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_policy_and_refund_offer_are_published_only_with_a_contact() {
        let policy = privacy_page("help@skymux.example");
        assert!(policy.contains("mailto:help@skymux.example"));
        assert!(!policy.contains("{{") && !policy.contains("[DATE]"));

        for page in [LANDING_HTML, RACE_HTML, PRICING_HTML] {
            let linked =
                String::from_utf8(with_contact(page, Some("help@skymux.example"))).unwrap();
            assert!(linked.contains("href=\"/privacy\""));
            let hidden = String::from_utf8(with_contact(page, None)).unwrap();
            assert!(!hidden.contains("/privacy") && !hidden.contains(PRIVACY_LINK_SLOT));
            assert!(!hidden.contains("refund") && !hidden.contains("mailto:"));
        }
        let pricing = with_contact(PRICING_HTML, Some("help@skymux.example"));
        let pricing = String::from_utf8(pricing).unwrap();
        assert!(pricing.contains("Full refund within 7 days"));
        // The same limit as in tests/integration/web_pages.rs, which may run without a contact.
        assert!(pricing.len() <= 14_000, "{} bytes", pricing.len());
        assert!(pricing.contains("mailto:help@skymux.example?"));
    }
}
