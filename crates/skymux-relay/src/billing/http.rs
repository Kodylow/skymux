use super::accounts::{hash_anon_code, is_valid_anon_code_format};
use super::{now_unix_secs, BillingService};
use tracing::warn;

const LANDING_HTML: &str = include_str!("../landing.html");
const PRICING_HTML: &str = include_str!("assets/pricing.html");
const CHECKOUT_SUCCESS_HTML: &str = include_str!("assets/checkout_success.html");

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
        | ("HEAD", "/checkout/success") => ("200 OK", "text/html; charset=utf-8", Vec::new()),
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
                (
                    "200 OK",
                    "application/json",
                    format!("{payload}\n").into_bytes(),
                )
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
                    (
                        "200 OK",
                        "application/json",
                        format!("{payload}\n").into_bytes(),
                    )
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
                        format!("{resp}\n").into_bytes(),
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
                    (
                        "200 OK",
                        "application/json",
                        format!("{payload}\n").into_bytes(),
                    )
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
                    (
                        "200 OK",
                        "application/json",
                        format!("{payload}\n").into_bytes(),
                    )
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
                    (
                        "200 OK",
                        "application/json",
                        format!("{payload}\n").into_bytes(),
                    )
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
        .unwrap_or(
            if host.starts_with("127.0.0.1") || host.starts_with("localhost") {
                "http"
            } else {
                "https"
            },
        );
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
}
