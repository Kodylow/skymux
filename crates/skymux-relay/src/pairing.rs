use anyhow::{anyhow, Result};
use skymux_proto::security::constant_time_eq;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

pub(crate) const PAIR_CODE_TTL_SECS: u64 = 300;
const PAIR_CODE_MAX_ACTIVE: usize = 16;
/// Wrong guesses, from anyone, before a code is cancelled. This bounds guessing spread over many
/// addresses to a 1 in 50,000 chance per code. It is also more than one address gets through in a
/// code's lifetime under the relay's default backoff (15), so one person can't cancel a stranger's code.
const PAIR_CODE_MAX_FAILED_ATTEMPTS: u32 = 20;
/// How long a finished code is remembered, so its owner hears what happened to it.
const ENDED_CODE_MEMORY: Duration = Duration::from_secs(900);
const ENDED_CODES_MAX: usize = 64;

/// Why a code was not accepted. Telling these apart gives a guesser nothing: a finished code
/// never works again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClaimError {
    Unknown,
    Expired,
    Used,
    Cancelled,
}

impl ClaimError {
    /// Stable name for apps to act on.
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Expired => "expired",
            Self::Used => "used",
            Self::Cancelled => "cancelled",
        }
    }

    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::Unknown => "This relay has no such pairing code; check the digits and the relay",
            Self::Expired => "This pairing code has expired; get a new one",
            Self::Used => "This pairing code was already used; get a new one",
            Self::Cancelled => "This pairing code was cancelled; get a new one",
        }
    }
}

#[derive(Debug, Clone)]
struct IssuedPairCode {
    raw_digits: String,
    expires_at: Instant,
    /// Wrong guesses made while this code was live. Counted per code, so issuing another
    /// code never refreshes the guess budget of the ones already out.
    failed_attempts: u32,
}

#[derive(Debug)]
struct EndedPairCode {
    raw_digits: String,
    ended_at: Instant,
    why: ClaimError,
}

#[derive(Debug, Default)]
struct Codes {
    live: Vec<IssuedPairCode>,
    ended: Vec<EndedPairCode>,
}

impl Codes {
    fn expire(&mut self, now: Instant) {
        self.ended
            .retain(|c| now.saturating_duration_since(c.ended_at) < ENDED_CODE_MEMORY);
        self.end_where(now, ClaimError::Expired, |c| c.expires_at <= now);
    }

    fn end_where(
        &mut self,
        now: Instant,
        why: ClaimError,
        is_over: impl Fn(&IssuedPairCode) -> bool,
    ) {
        let (over, live) = std::mem::take(&mut self.live)
            .into_iter()
            .partition(is_over);
        self.live = live;
        let over: Vec<IssuedPairCode> = over;
        self.ended.extend(over.into_iter().map(|c| EndedPairCode {
            raw_digits: c.raw_digits,
            ended_at: now,
            why,
        }));
        let excess = self.ended.len().saturating_sub(ENDED_CODES_MAX);
        self.ended.drain(..excess);
    }
}

#[derive(Debug)]
pub(crate) struct PairingCodeStore {
    rng: ring::rand::SystemRandom,
    codes: Mutex<Codes>,
}

impl PairingCodeStore {
    pub(crate) fn new() -> Self {
        Self {
            rng: ring::rand::SystemRandom::new(),
            codes: Mutex::new(Codes::default()),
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
        codes.expire(now);
        while codes.live.len() >= PAIR_CODE_MAX_ACTIVE {
            let oldest = codes.live[0].raw_digits.clone();
            codes.end_where(now, ClaimError::Cancelled, |c| c.raw_digits == oldest);
        }
        codes.live.push(IssuedPairCode {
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
    pub(crate) async fn claim(&self, candidate: &str) -> Result<(), ClaimError> {
        let normalized: String = candidate
            .chars()
            .filter(|c| !c.is_ascii_whitespace() && *c != '-')
            .collect();
        if normalized.len() != 6 || !normalized.bytes().all(|b| b.is_ascii_digit()) {
            return Err(ClaimError::Unknown);
        }

        let now = Instant::now();
        let mut codes = self.codes.lock().await;
        codes.expire(now);

        let is_match = |digits: &str| constant_time_eq(digits.as_bytes(), normalized.as_bytes());
        if codes.live.iter().any(|c| is_match(&c.raw_digits)) {
            codes.end_where(now, ClaimError::Used, |c| is_match(&c.raw_digits));
            return Ok(());
        }
        // Newest first, because digits can repeat over time.
        let ended = codes.ended.iter().rev().find(|c| is_match(&c.raw_digits));
        if let Some(why) = ended.map(|c| c.why) {
            // Someone retyping their own finished code is not guessing at the live ones.
            return Err(why);
        }
        for code in &mut codes.live {
            code.failed_attempts += 1;
        }
        codes.end_where(now, ClaimError::Cancelled, |c| {
            c.failed_attempts >= PAIR_CODE_MAX_FAILED_ATTEMPTS
        });
        Err(ClaimError::Unknown)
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

        let wrong = wrong_guess(&[&raw]);
        assert_eq!(store.claim(&wrong).await, Err(ClaimError::Unknown));
        assert_eq!(store.claim(&formatted).await, Ok(()));
        assert_eq!(store.claim(&raw).await, Err(ClaimError::Used));
    }

    #[tokio::test]
    async fn wrong_guesses_exhaust_a_code_but_malformed_input_does_not() {
        let store = PairingCodeStore::new();
        let (raw, _, _) = store.issue().await.unwrap();
        for _ in 0..PAIR_CODE_MAX_FAILED_ATTEMPTS * 4 {
            assert_eq!(store.claim("invalid").await, Err(ClaimError::Unknown));
        }
        assert_eq!(store.claim(&raw).await, Ok(()));

        let (next, _, _) = store.issue().await.unwrap();
        let wrong = wrong_guess(&[&raw, &next]);
        for _ in 0..PAIR_CODE_MAX_FAILED_ATTEMPTS {
            assert_eq!(store.claim(&wrong).await, Err(ClaimError::Unknown));
        }
        assert_eq!(store.claim(&next).await, Err(ClaimError::Cancelled));
    }

    #[tokio::test]
    async fn issuing_a_code_does_not_refresh_the_budget_of_older_codes() {
        let store = PairingCodeStore::new();
        let (old, _, _) = store.issue().await.unwrap();
        for _ in 0..PAIR_CODE_MAX_FAILED_ATTEMPTS - 1 {
            let _ = store.claim(&wrong_guess(&[&old])).await;
        }
        let (new, _, _) = store.issue().await.unwrap();
        let _ = store.claim(&wrong_guess(&[&old, &new])).await;
        assert_eq!(store.claim(&old).await, Err(ClaimError::Cancelled));
        assert_eq!(store.claim(&new).await, Ok(()));
    }

    #[tokio::test]
    async fn an_expired_code_says_so_and_retyping_it_spends_no_guesses() {
        let store = PairingCodeStore::new();
        let (old, _, _) = store.issue().await.unwrap();
        store.codes.lock().await.live[0].expires_at = Instant::now();
        let (new, _, _) = store.issue().await.unwrap();
        if old == new {
            return;
        }
        for _ in 0..PAIR_CODE_MAX_FAILED_ATTEMPTS {
            assert_eq!(store.claim(&old).await, Err(ClaimError::Expired));
        }
        assert_eq!(store.claim(&new).await, Ok(()));
    }

    /// The cap must stay above what one address can send while a code is live.
    #[tokio::test]
    async fn one_address_runs_out_of_attempts_before_it_can_cancel_a_code() {
        let config = crate::config::RelayConfig::default();
        let mut waited = Duration::ZERO;
        let mut guesses = 0;
        let limiter = crate::auth::IpAuthRateLimiter::from_config(&config);
        while waited < Duration::from_secs(PAIR_CODE_TTL_SECS) {
            guesses += 1;
            let backoff = limiter.record_failure([203, 0, 113, 7].into()).await;
            waited += backoff.unwrap_or_default();
        }
        assert!(guesses < PAIR_CODE_MAX_FAILED_ATTEMPTS, "{guesses} guesses");
    }
}
