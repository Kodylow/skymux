use anyhow::{anyhow, Result};
use skymux_proto::security::constant_time_eq;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

pub(crate) const PAIR_CODE_TTL_SECS: u64 = 300;
const PAIR_CODE_MAX_ACTIVE: usize = 16;
const PAIR_CODE_MAX_FAILED_ATTEMPTS: u32 = 5;

#[derive(Debug, Clone)]
struct IssuedPairCode {
    raw_digits: String,
    expires_at: Instant,
}

#[derive(Debug, Default)]
struct PairingCodeState {
    active: Vec<IssuedPairCode>,
    failed_attempts: u32,
}

#[derive(Debug)]
pub(crate) struct PairingCodeStore {
    rng: ring::rand::SystemRandom,
    codes: Mutex<PairingCodeState>,
}

impl PairingCodeStore {
    pub(crate) fn new() -> Self {
        Self {
            rng: ring::rand::SystemRandom::new(),
            codes: Mutex::new(PairingCodeState::default()),
        }
    }

    fn random_six_digits(&self) -> Result<String> {
        use ring::rand::SecureRandom;
        let mut buf = [0u8; 4];
        // Rejection-sample to eliminate modulo bias across 0..1_000_000.
        const LIMIT: u32 = 4_294_000_000;
        loop {
            self.rng
                .fill(&mut buf)
                .map_err(|_| anyhow!("CSPRNG failed while generating pairing code"))?;
            let val = u32::from_be_bytes(buf);
            if val < LIMIT {
                return Ok(format!("{:06}", val % 1_000_000));
            }
        }
    }

    pub(crate) async fn issue(&self) -> Result<(String, String, u64)> {
        let now = Instant::now();
        let raw = self.random_six_digits()?;
        let formatted = format!("{}-{}", &raw[..3], &raw[3..]);
        let mut state = self.codes.lock().await;
        state.active.retain(|c| c.expires_at > now);
        while state.active.len() >= PAIR_CODE_MAX_ACTIVE {
            state.active.remove(0);
        }
        state.failed_attempts = 0;
        state.active.push(IssuedPairCode {
            raw_digits: raw.clone(),
            expires_at: now + Duration::from_secs(PAIR_CODE_TTL_SECS),
        });
        Ok((raw, formatted, PAIR_CODE_TTL_SECS))
    }

    pub(crate) async fn claim(&self, candidate: &str) -> bool {
        let normalized: String = candidate
            .chars()
            .filter(|c| !c.is_ascii_whitespace() && *c != '-')
            .collect();
        if normalized.len() != 6 || !normalized.bytes().all(|b| b.is_ascii_digit()) {
            let mut state = self.codes.lock().await;
            state.failed_attempts = state.failed_attempts.saturating_add(1);
            if state.failed_attempts >= PAIR_CODE_MAX_FAILED_ATTEMPTS {
                state.active.clear();
            }
            return false;
        }

        let now = Instant::now();
        let mut state = self.codes.lock().await;
        state.active.retain(|c| c.expires_at > now);

        let mut matched_idx = None;
        for (idx, entry) in state.active.iter().enumerate() {
            if constant_time_eq(entry.raw_digits.as_bytes(), normalized.as_bytes()) {
                matched_idx = Some(idx);
            }
        }
        if let Some(idx) = matched_idx {
            state.active.remove(idx);
            state.failed_attempts = 0;
            true
        } else {
            state.failed_attempts = state.failed_attempts.saturating_add(1);
            if state.failed_attempts >= PAIR_CODE_MAX_FAILED_ATTEMPTS {
                state.active.clear();
            }
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pairing_code_store_enforces_one_time_use_and_attempt_cap() {
        let store = PairingCodeStore::new();
        let (raw, formatted, ttl) = store.issue().await.unwrap();
        assert_eq!(raw.len(), 6);
        assert_eq!(formatted.len(), 7);
        assert_eq!(ttl, PAIR_CODE_TTL_SECS);

        // Wrong code fails without consuming valid code (under cap).
        assert!(!store.claim("000000").await);
        // Valid formatted code succeeds once.
        assert!(store.claim(&formatted).await);
        // Second claim with same code is rejected (one-time use).
        assert!(!store.claim(&raw).await);

        // Exceeding max failed attempts invalidates active codes.
        let (raw2, _, _) = store.issue().await.unwrap();
        for _ in 0..PAIR_CODE_MAX_FAILED_ATTEMPTS {
            assert!(!store.claim("invalid").await);
        }
        assert!(!store.claim(&raw2).await);
    }
}
