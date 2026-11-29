use bytes::Bytes;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

struct CachedResponse {
    raw_http: Bytes,
    fresh_until: Instant,
    stale_until: Instant,
}

pub(crate) struct EdgeCache {
    entries: RwLock<HashMap<String, CachedResponse>>,
    max_entries: usize,
}

impl EdgeCache {
    pub(crate) fn new(max_entries: usize) -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
            max_entries,
        }
    }

    pub(crate) async fn get(&self, key: &str) -> Option<(Bytes, bool)> {
        let now = Instant::now();
        let map = self.entries.read().await;
        let entry = map.get(key)?;
        if now <= entry.fresh_until {
            Some((entry.raw_http.clone(), false)) // fresh hit
        } else if now <= entry.stale_until {
            Some((entry.raw_http.clone(), true)) // stale-while-revalidate hit
        } else {
            None
        }
    }

    pub(crate) async fn insert(&self, key: String, raw_http: Bytes, max_age_secs: u64) {
        let now = Instant::now();
        let fresh = Duration::from_secs(max_age_secs);
        let stale = Duration::from_secs(max_age_secs.saturating_mul(2).max(30));
        let mut map = self.entries.write().await;
        if map.len() >= self.max_entries {
            map.retain(|_, v| now <= v.stale_until);
            if map.len() >= self.max_entries {
                if let Some(first_key) = map.keys().next().cloned() {
                    map.remove(&first_key);
                }
            }
        }
        map.insert(
            key,
            CachedResponse {
                raw_http,
                fresh_until: now + fresh,
                stale_until: now + stale,
            },
        );
    }
}

/// Parse RFC 9111 Cache-Control from raw HTTP/1.1 response bytes.
/// Returns Some(max_age_secs) only for cacheable 200 OK responses without no-store/private.
pub(crate) fn parse_cacheable_max_age(raw_http: &[u8]) -> Option<u64> {
    let header_end = raw_http
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(raw_http.len().min(4096));
    let head = std::str::from_utf8(&raw_http[..header_end]).ok()?;
    let mut lines = head.lines();
    let status_line = lines.next()?;
    if !status_line.contains(" 200 ") {
        return None;
    }
    let mut max_age: Option<u64> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("cache-control") {
                let lower = v.to_ascii_lowercase();
                if lower.contains("no-store")
                    || lower.contains("private")
                    || lower.contains("no-cache")
                {
                    return None;
                }
                for part in lower.split(',') {
                    let p = part.trim();
                    if let Some(secs_str) = p.strip_prefix("max-age=") {
                        if let Ok(secs) = secs_str.trim().parse::<u64>() {
                            if secs > 0 {
                                max_age = Some(secs.min(86400));
                            }
                        }
                    }
                }
            }
        }
    }
    max_age
}
