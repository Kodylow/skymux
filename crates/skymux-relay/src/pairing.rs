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
    /// Wrong guesses made while this code was live. Counted per code, so issuing another
    /// code never refreshes the guess budget of the ones already out.
    failed_attempts: u32,
}

#[derive(Debug)]
pub(crate) struct PairingCodeStore {
    rng: ring::rand::SystemRandom,
    codes: Mutex<Vec<IssuedPairCode>>,
}

impl PairingCodeStore {
    pub(crate) fn new() -> Self {
        Self {
            rng: ring::rand::SystemRandom::new(),
            codes: Mutex::new(Vec::new()),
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
        let mut codes = self.codes.lock().await;
        codes.retain(|c| c.expires_at > now);
        while codes.len() >= PAIR_CODE_MAX_ACTIVE {
            codes.remove(0);
        }
        codes.push(IssuedPairCode {
            raw_digits: raw.clone(),
            expires_at: now + Duration::from_secs(PAIR_CODE_TTL_SECS),
            failed_attempts: 0,
        });
        Ok((raw, formatted, PAIR_CODE_TTL_SECS))
    }

    /// Redeem `candidate`, consuming the matching code.
    ///
    /// A malformed candidate cannot match anything, so it does not spend the guess budget;
    /// otherwise a few junk requests from anyone would cancel a code its owner is typing in.
    pub(crate) async fn claim(&self, candidate: &str) -> bool {
        let normalized: String = candidate
            .chars()
            .filter(|c| !c.is_ascii_whitespace() && *c != '-')
            .collect();
        if normalized.len() != 6 || !normalized.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }

        let now = Instant::now();
        let mut codes = self.codes.lock().await;
        codes.retain(|c| c.expires_at > now);

        let mut matched_idx = None;
        for (idx, entry) in codes.iter().enumerate() {
            if constant_time_eq(entry.raw_digits.as_bytes(), normalized.as_bytes()) {
                matched_idx = Some(idx);
            }
        }
        if let Some(idx) = matched_idx {
            codes.remove(idx);
            return true;
        }
        codes.retain_mut(|c| {
            c.failed_attempts += 1;
            c.failed_attempts < PAIR_CODE_MAX_FAILED_ATTEMPTS
        });
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A well-formed code that differs from every code in `live`.
    fn wrong_guess(live: &[&str]) -> String {
        (0..)
            .map(|n| format!("{n:06}"))
            .find(|guess| !live.contains(&guess.as_str()))
            .unwrap()
    }

    #[tokio::test]
    async fn codes_are_single_use_and_survive_a_wrong_guess() {
        let store = PairingCodeStore::new();
        let (raw, formatted, ttl) = store.issue().await.unwrap();
        assert_eq!(raw.len(), 6);
        assert_eq!(formatted.len(), 7);
        assert_eq!(ttl, PAIR_CODE_TTL_SECS);

        assert!(!store.claim(&wrong_guess(&[&raw])).await);
        assert!(store.claim(&formatted).await);
        assert!(!store.claim(&raw).await);
    }

    #[tokio::test]
    async fn wrong_guesses_exhaust_a_code_but_malformed_input_does_not() {
        let store = PairingCodeStore::new();
        let (raw, _, _) = store.issue().await.unwrap();
        for _ in 0..PAIR_CODE_MAX_FAILED_ATTEMPTS * 4 {
            assert!(!store.claim("invalid").await);
        }
        assert!(store.claim(&raw).await);

        let (raw, _, _) = store.issue().await.unwrap();
        let wrong = wrong_guess(&[&raw]);
        for _ in 0..PAIR_CODE_MAX_FAILED_ATTEMPTS {
            assert!(!store.claim(&wrong).await);
        }
        assert!(!store.claim(&raw).await);
    }

    #[tokio::test]
    async fn issuing_a_code_does_not_refresh_the_budget_of_older_codes() {
        let store = PairingCodeStore::new();
        let (old, _, _) = store.issue().await.unwrap();
        for _ in 0..PAIR_CODE_MAX_FAILED_ATTEMPTS - 1 {
            assert!(!store.claim(&wrong_guess(&[&old])).await);
        }
        let (new, _, _) = store.issue().await.unwrap();
        assert!(!store.claim(&wrong_guess(&[&old, &new])).await);
        assert!(!store.claim(&old).await);
        assert!(store.claim(&new).await);
    }
}
