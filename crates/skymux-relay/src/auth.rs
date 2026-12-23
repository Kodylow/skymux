use crate::config::RelayConfig;
use skymux_net::rate_limit_key;
use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::{Arc, Mutex as SyncMutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify};

struct FailureRecord {
    failures: u32,
    last_failure: Instant,
    blocked_until: Option<Instant>,
}

pub(crate) struct IpAuthRateLimiter {
    failure_threshold: u32,
    backoff_base_ms: u64,
    backoff_max_ms: u64,
    window: Duration,
    max_entries: usize,
    entries: Mutex<HashMap<IpAddr, FailureRecord>>,
}

impl IpAuthRateLimiter {
    pub(crate) fn from_config(config: &RelayConfig) -> Self {
        Self {
            failure_threshold: config.auth_failure_threshold.max(1),
            backoff_base_ms: config.auth_backoff_base_ms.max(1),
            backoff_max_ms: config
                .auth_backoff_max_ms
                .max(config.auth_backoff_base_ms.max(1)),
            window: Duration::from_secs(config.auth_rate_limit_window_secs.max(1)),
            max_entries: config.auth_rate_limit_max_entries.max(1),
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) async fn check(&self, ip: IpAddr) -> std::result::Result<(), Duration> {
        let key = rate_limit_key(ip);
        let now = Instant::now();
        let map = self.entries.lock().await;
        if let Some(rec) = map.get(&key) {
            if let Some(until) = rec.blocked_until {
                if now < until {
                    return Err(until.saturating_duration_since(now));
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn record_failure(&self, ip: IpAddr) -> Option<Duration> {
        let key = rate_limit_key(ip);
        let now = Instant::now();
        let mut map = self.entries.lock().await;
        if !map.contains_key(&key) && map.len() >= self.max_entries {
            map.retain(|_, rec| {
                now.duration_since(rec.last_failure) <= self.window
                    || rec.blocked_until.is_some_and(|u| u > now)
            });
            while map.len() >= self.max_entries {
                if let Some(oldest_ip) = map
                    .iter()
                    .min_by_key(|(_, rec)| rec.last_failure)
                    .map(|(k, _)| *k)
                {
                    map.remove(&oldest_ip);
                } else {
                    break;
                }
            }
        }
        let rec = map.entry(key).or_insert(FailureRecord {
            failures: 0,
            last_failure: now,
            blocked_until: None,
        });
        if now.duration_since(rec.last_failure) > self.window {
            rec.failures = 0;
            rec.blocked_until = None;
        }
        rec.failures = rec.failures.saturating_add(1);
        rec.last_failure = now;
        if rec.failures >= self.failure_threshold {
            let shift = (rec.failures - self.failure_threshold).min(10);
            let backoff_ms = self
                .backoff_base_ms
                .saturating_mul(1u64 << shift)
                .min(self.backoff_max_ms);
            let dur = Duration::from_millis(backoff_ms.max(1));
            rec.blocked_until = Some(now + dur);
            Some(dur)
        } else {
            None
        }
    }

    pub(crate) async fn record_success(&self, ip: IpAddr) {
        let key = rate_limit_key(ip);
        self.entries.lock().await.remove(&key);
    }
}

/// Unfinished TLS handshakes one address may have at a time.
pub(crate) const MAX_HANDSHAKES_PER_ADDRESS: usize = 32;

/// The TLS handshakes in progress at each address, oldest first.
///
/// A certificate cannot be guessed, so failed handshakes need no waiting time, which would also
/// lock out everyone else on the same cabin Wi-Fi. What a stranger can do is leave handshakes
/// unfinished. Over the limit, the oldest one ends, because a real one takes a few round trips.
#[derive(Default)]
pub(crate) struct Handshakes(SyncMutex<HashMap<IpAddr, VecDeque<Arc<Notify>>>>);

impl Handshakes {
    fn lock(&self) -> MutexGuard<'_, HashMap<IpAddr, VecDeque<Arc<Notify>>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn begin(self: &Arc<Self>, ip: IpAddr) -> Handshake {
        let key = rate_limit_key(ip);
        let evicted = Arc::new(Notify::new());
        let mut all = self.lock();
        let here = all.entry(key).or_default();
        if here.len() >= MAX_HANDSHAKES_PER_ADDRESS {
            if let Some(oldest) = here.pop_front() {
                oldest.notify_one();
            }
        }
        here.push_back(evicted.clone());
        Handshake {
            all: self.clone(),
            key,
            evicted,
        }
    }
}

/// One handshake in progress. Drop it when the handshake ends.
pub(crate) struct Handshake {
    all: Arc<Handshakes>,
    key: IpAddr,
    evicted: Arc<Notify>,
}

impl Handshake {
    /// Returns when this handshake has to make room for a newer one.
    pub(crate) async fn evicted(&self) {
        self.evicted.notified().await;
    }
}

impl Drop for Handshake {
    fn drop(&mut self) {
        let mut all = self.all.lock();
        if let Some(here) = all.get_mut(&self.key) {
            here.retain(|other| !Arc::ptr_eq(other, &self.evicted));
            if here.is_empty() {
                all.remove(&self.key);
            }
        }
    }
}

pub(crate) struct WindowCounter {
    window_start: Instant,
    count: u32,
    limit: u32,
}

impl WindowCounter {
    pub(crate) fn new(limit: u32) -> Self {
        Self {
            window_start: Instant::now(),
            count: 0,
            limit,
        }
    }

    pub(crate) fn check_and_increment(&mut self) -> bool {
        if self.limit == 0 {
            return true;
        }
        let now = Instant::now();
        if now.duration_since(self.window_start) >= Duration::from_secs(1) {
            self.window_start = now;
            self.count = 0;
        }
        self.count = self.count.saturating_add(1);
        self.count <= self.limit
    }
}
