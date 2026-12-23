use super::now_unix_secs;
use anyhow::{anyhow, Context, Result};
use ring::hmac;
use rustls_pki_types::ServerName;
use skymux_proto::security::constant_time_eq;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

const CONNECTOR_TIMEOUT_SECS: u64 = 12;
const STRIPE_API_TIMEOUT_SECS: u64 = 15;
const MAX_LIST_PAGES: usize = 20;
const WEBHOOK_TOLERANCE_SECS: u64 = 300;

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

// No Debug: these must never reach a log line.
#[derive(Clone)]
pub(crate) struct StripeCredentials {
    pub(crate) secret_key: String,
    pub(crate) webhook_secret: Option<String>,
}

impl StripeCredentials {
    pub(crate) fn is_test_mode(&self) -> bool {
        self.secret_key.starts_with("sk_test_") || self.secret_key.starts_with("rk_test_")
    }
}

/// Where Stripe calls go. Tests use an in-memory stand-in, so they never touch the network.
pub(crate) enum StripeApi {
    Live,
    #[cfg(test)]
    Fake(super::fake_stripe::FakeStripe),
}

impl StripeApi {
    pub(crate) async fn credentials(&self) -> Result<StripeCredentials> {
        match self {
            Self::Live => fetch_stripe_credentials().await,
            #[cfg(test)]
            Self::Fake(fake) => Ok(fake.credentials.clone()),
        }
    }

    pub(crate) async fn get(&self, secret_key: &str, path: &str) -> Result<serde_json::Value> {
        match self {
            Self::Live => stripe_request("GET", secret_key, path, &[], None).await,
            #[cfg(test)]
            Self::Fake(fake) => fake.get(path),
        }
    }

    /// `idempotency_key` makes Stripe return the first result when the same call is repeated.
    pub(crate) async fn post(
        &self,
        secret_key: &str,
        path: &str,
        form: &[(&str, &str)],
        idempotency_key: Option<&str>,
    ) -> Result<serde_json::Value> {
        match self {
            Self::Live => stripe_request("POST", secret_key, path, form, idempotency_key).await,
            #[cfg(test)]
            Self::Fake(fake) => fake.post(path, form),
        }
    }

    /// Reads every page of a list endpoint. `query` must not be empty.
    async fn list_all(&self, secret_key: &str, query: &str) -> Result<Vec<serde_json::Value>> {
        let mut items: Vec<serde_json::Value> = Vec::new();
        for _ in 0..MAX_LIST_PAGES {
            let path = match items
                .last()
                .and_then(|i| i.get("id"))
                .and_then(|v| v.as_str())
            {
                Some(last) => format!("{query}&starting_after={last}"),
                None => query.to_string(),
            };
            let page = self.get(secret_key, &path).await?;
            let data = page.get("data").and_then(|v| v.as_array());
            items.extend(data.into_iter().flatten().cloned());
            let has_more = page.get("has_more").and_then(|v| v.as_bool());
            if has_more != Some(true) || data.is_none_or(|d| d.is_empty()) {
                return Ok(items);
            }
        }
        Err(anyhow!(
            "Stripe list did not end after {MAX_LIST_PAGES} pages"
        ))
    }

    /// Every active Stripe product that carries a `plan_tier`, with or without a price.
    pub(crate) async fn plan_products(&self, secret_key: &str) -> Result<Vec<serde_json::Value>> {
        let mut products = self
            .list_all(secret_key, "/v1/products?active=true&limit=100")
            .await?;
        products.retain(|p| p.pointer("/metadata/plan_tier").is_some());
        Ok(products)
    }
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
    if now.abs_diff(ts) > WEBHOOK_TOLERANCE_SECS {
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
        .any(|cand| constant_time_eq(cand.as_bytes(), expected_hex.as_bytes()));
    if !matched {
        return Err(anyhow!("Stripe webhook signature verification failed"));
    }
    Ok(())
}

pub(crate) fn build_rustls_client_config() -> rustls::ClientConfig {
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
    .map_err(|_| anyhow!("HTTPS request to {host} timed out"))?
}

fn decode_chunked_body(mut input: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    while let Some(pos) = input.windows(2).position(|w| w == b"\r\n") {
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

pub(crate) fn is_replit_deployment() -> bool {
    std::env::var("REPLIT_DEPLOYMENT").is_ok_and(|v| v == "1")
}

fn webhook_secret_from_env() -> Option<String> {
    std::env::var("STRIPE_WEBHOOK_SECRET")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Fetch Stripe credentials dynamically from the Replit Connector API (never cached).
pub(crate) async fn fetch_stripe_credentials() -> Result<StripeCredentials> {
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
            &format!(
                "/api/v2/connection?include_secrets=true&connector_names=stripe&environment={}",
                if is_replit_deployment() {
                    "production"
                } else {
                    "development"
                }
            ),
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
                        .filter(|s| !s.is_empty())
                        .or_else(webhook_secret_from_env);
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
                webhook_secret: webhook_secret_from_env(),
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

async fn stripe_request(
    method: &str,
    secret_key: &str,
    path: &str,
    form: &[(&str, &str)],
    idempotency_key: Option<&str>,
) -> Result<serde_json::Value> {
    let auth = format!("Bearer {secret_key}");
    let mut headers = vec![
        ("Authorization", auth.as_str()),
        ("Accept", "application/json"),
    ];
    let encoded = form_urlencode(form);
    let mut body = None;
    if method == "POST" {
        headers.push(("Content-Type", "application/x-www-form-urlencoded"));
        body = Some(encoded.as_bytes());
    }
    if let Some(key) = idempotency_key {
        headers.push(("Idempotency-Key", key));
    }
    let (status, body) = https_request(
        method,
        "api.stripe.com",
        path,
        &headers,
        body,
        STRIPE_API_TIMEOUT_SECS,
    )
    .await?;
    let parsed: serde_json::Value =
        serde_json::from_slice(&body).context("invalid JSON from Stripe API")?;
    if !(200..300).contains(&status) {
        // Stripe's message can quote session IDs and parts of the key, so log only its codes.
        let field = |name: &str| {
            parsed
                .pointer(&format!("/error/{name}"))
                .and_then(|v| v.as_str())
                .unwrap_or("none")
        };
        return Err(anyhow!(
            "Stripe {method} failed (HTTP {status}, type={}, code={}, param={})",
            field("type"),
            field("code"),
            field("param")
        ));
    }
    Ok(parsed)
}

pub(crate) async fn fetch_active_skymux_plans(
    stripe: &StripeApi,
    secret_key: &str,
) -> Result<Vec<StripePlanPrice>> {
    let products = stripe.plan_products(secret_key).await?;
    let prices = stripe
        .list_all(secret_key, "/v1/prices?active=true&limit=100")
        .await?;
    let products_by_id: HashMap<&str, &serde_json::Value> = products
        .iter()
        .filter_map(|p| Some((p.get("id")?.as_str()?, p)))
        .collect();

    let mut out = Vec::new();
    for pr in &prices {
        let Some(price_id) = pr.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(prod_id) = pr.get("product").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(prod) = products_by_id.get(prod_id) else {
            continue;
        };
        let Some(plan_tier) = prod.pointer("/metadata/plan_tier").and_then(|v| v.as_str()) else {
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
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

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
