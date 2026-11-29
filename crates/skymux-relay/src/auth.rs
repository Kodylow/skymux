use crate::config::RelayConfig;
use skymux_proto::security::normalize_peer_ip;
use std::collections::HashMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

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
        let key = normalize_peer_ip(ip);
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
        let key = normalize_peer_ip(ip);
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
        let key = normalize_peer_ip(ip);
        self.entries.lock().await.remove(&key);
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
