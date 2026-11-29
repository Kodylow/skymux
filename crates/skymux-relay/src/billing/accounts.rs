use super::stripe_client::build_rustls_client_config;
use super::{now_unix_secs, BillingService};
use anyhow::{Context, Result};
use ring::digest::{digest, SHA256};
use tokio_postgres::NoTls;
use tracing::warn;

const ACTIVE_TOKEN_CACHE_TTL_SECS: u64 = 30;

#[derive(Debug, Clone)]
pub struct AnonAccountRecord {
    pub anon_id_hash: String,
    pub plan_tier: String,
    pub active_until_unix: Option<i64>,
    pub stripe_session_id: Option<String>,
    pub stripe_subscription_id: Option<String>,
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

impl BillingService {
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

    pub async fn create_or_touch_anon_account(
        &self,
        anon_id_hash: &str,
    ) -> Result<AnonAccountRecord> {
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::billing::is_valid_sha256_hex;

    #[test]
    fn anon_code_hashing_normalizes_and_is_deterministic() {
        let h1 = hash_anon_code("SKYMUX-ABCD-1234");
        let h2 = hash_anon_code(" skymuxabcd1234 ");
        assert_eq!(h1, h2);
        assert!(is_valid_sha256_hex(&h1));
        assert_ne!(h1, hash_anon_code("SKYMUX-ABCD-1235"));
    }
}
