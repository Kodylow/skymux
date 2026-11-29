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
        self.get_at(key, Instant::now()).await
    }

    async fn get_at(&self, key: &str, now: Instant) -> Option<(Bytes, bool)> {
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
        self.insert_at(key, raw_http, max_age_secs, Instant::now())
            .await;
    }

    async fn insert_at(&self, key: String, raw_http: Bytes, max_age_secs: u64, now: Instant) {
        if self.max_entries == 0 {
            return;
        }
        let fresh = Duration::from_secs(max_age_secs);
        let stale = Duration::from_secs(max_age_secs.saturating_mul(2).max(30));
        let mut map = self.entries.write().await;
        if !map.contains_key(&key) && map.len() >= self.max_entries {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn edge_cache_fresh_stale_and_expired_lifecycle() {
        let cache = EdgeCache::new(8);
        let t0 = Instant::now();
        let body = Bytes::from_static(b"HTTP/1.1 200 OK\r\nCache-Control: max-age=60\r\n\r\nok");

        assert!(cache.get_at("https://example.com/a", t0).await.is_none());

        cache
            .insert_at("https://example.com/a".to_string(), body.clone(), 60, t0)
            .await;

        assert_eq!(
            cache.get_at("https://example.com/a", t0).await,
            Some((body.clone(), false))
        );
        assert_eq!(
            cache
                .get_at("https://example.com/a", t0 + Duration::from_secs(60))
                .await,
            Some((body.clone(), false))
        );
        assert_eq!(
            cache
                .get_at("https://example.com/a", t0 + Duration::from_secs(61))
                .await,
            Some((body.clone(), true))
        );
        assert_eq!(
            cache
                .get_at("https://example.com/a", t0 + Duration::from_secs(120))
                .await,
            Some((body, true))
        );
        assert!(cache
            .get_at("https://example.com/a", t0 + Duration::from_secs(121))
            .await
            .is_none());
    }

    #[tokio::test]
    async fn edge_cache_short_max_age_enforces_minimum_stale_window() {
        let cache = EdgeCache::new(4);
        let t0 = Instant::now();
        let body = Bytes::from_static(b"HTTP/1.1 200 OK\r\nCache-Control: max-age=5\r\n\r\nfast");

        cache
            .insert_at("https://example.com/short".to_string(), body.clone(), 5, t0)
            .await;

        assert_eq!(
            cache
                .get_at("https://example.com/short", t0 + Duration::from_secs(5))
                .await,
            Some((body.clone(), false))
        );
        assert_eq!(
            cache
                .get_at("https://example.com/short", t0 + Duration::from_secs(6))
                .await,
            Some((body.clone(), true))
        );
        assert_eq!(
            cache
                .get_at("https://example.com/short", t0 + Duration::from_secs(30))
                .await,
            Some((body, true))
        );
        assert!(cache
            .get_at("https://example.com/short", t0 + Duration::from_secs(31))
            .await
            .is_none());
    }

    #[tokio::test]
    async fn edge_cache_evicts_expired_entries_before_live_entries_at_capacity() {
        let cache = EdgeCache::new(2);
        let t0 = Instant::now();
        let body1 = Bytes::from_static(b"v1");
        let body2 = Bytes::from_static(b"v2");
        let body3 = Bytes::from_static(b"v3");

        // Expires completely at t0 + 30s (minimum stale window).
        cache
            .insert_at("https://example.com/1".to_string(), body1, 10, t0)
            .await;
        // Remains fresh until t0 + 85s, stale until t0 + 145s.
        cache
            .insert_at(
                "https://example.com/2".to_string(),
                body2.clone(),
                60,
                t0 + Duration::from_secs(25),
            )
            .await;

        let t_insert_3 = t0 + Duration::from_secs(31);
        cache
            .insert_at(
                "https://example.com/3".to_string(),
                body3.clone(),
                60,
                t_insert_3,
            )
            .await;

        assert_eq!(cache.entries.read().await.len(), 2);
        assert!(cache
            .get_at("https://example.com/1", t_insert_3)
            .await
            .is_none());
        assert_eq!(
            cache.get_at("https://example.com/2", t_insert_3).await,
            Some((body2, false))
        );
        assert_eq!(
            cache.get_at("https://example.com/3", t_insert_3).await,
            Some((body3, false))
        );
    }

    #[tokio::test]
    async fn edge_cache_caps_size_at_max_entries_and_preserves_updates() {
        let cache = EdgeCache::new(3);
        let t0 = Instant::now();

        for i in 0..10 {
            let key = format!("https://example.com/{i}");
            let body = Bytes::from(format!("resp-{i}"));
            cache.insert_at(key, body, 60, t0).await;
            assert!(
                cache.entries.read().await.len() <= 3,
                "cache exceeded max_entries on insert {i}"
            );
        }
        assert_eq!(cache.entries.read().await.len(), 3);

        // Updating an existing key while at capacity must not evict another live entry.
        let existing_keys: Vec<String> = cache.entries.read().await.keys().cloned().collect();
        let updated_key = existing_keys[0].clone();
        let updated_body = Bytes::from_static(b"updated");
        cache
            .insert_at(
                updated_key.clone(),
                updated_body.clone(),
                120,
                t0 + Duration::from_secs(10),
            )
            .await;

        assert_eq!(cache.entries.read().await.len(), 3);
        assert_eq!(
            cache
                .get_at(&updated_key, t0 + Duration::from_secs(10))
                .await,
            Some((updated_body, false))
        );
        for key in &existing_keys[1..] {
            assert!(
                cache
                    .get_at(key, t0 + Duration::from_secs(10))
                    .await
                    .is_some(),
                "updating an existing key should not evict {key}"
            );
        }

        // Zero-capacity cache must never retain entries.
        let zero_cache = EdgeCache::new(0);
        zero_cache
            .insert_at(
                "https://example.com/zero".to_string(),
                Bytes::from_static(b"nope"),
                60,
                t0,
            )
            .await;
        assert_eq!(zero_cache.entries.read().await.len(), 0);
        assert!(zero_cache
            .get_at("https://example.com/zero", t0)
            .await
            .is_none());
    }

    #[test]
    fn parse_cacheable_max_age_accepts_valid_200_responses_and_caps_ttl() {
        assert_eq!(
            parse_cacheable_max_age(
                b"HTTP/1.1 200 OK\r\nCache-Control: public, max-age=60\r\n\r\nhello"
            ),
            Some(60)
        );
        assert_eq!(
            parse_cacheable_max_age(
                b"HTTP/1.1 200 OK\r\ncache-control: PUBLIC, MAX-AGE=120\r\n\r\nhello"
            ),
            Some(120)
        );
        assert_eq!(
            parse_cacheable_max_age(
                b"HTTP/1.1 200 OK\r\nCache-Control: max-age=999999\r\n\r\nhello"
            ),
            Some(86_400)
        );

        // Non-UTF-8 binary body after header terminator must still be cacheable.
        let mut binary_resp =
            b"HTTP/1.1 200 OK\r\nCache-Control: public, max-age=45\r\n\r\n".to_vec();
        binary_resp.extend_from_slice(&[0xff, 0xfe, 0x00, 0x80]);
        assert_eq!(parse_cacheable_max_age(&binary_resp), Some(45));

        // Body content must not affect header parsing.
        assert_eq!(
            parse_cacheable_max_age(
                b"HTTP/1.1 200 OK\r\nCache-Control: max-age=30\r\n\r\nCache-Control: no-store"
            ),
            Some(30)
        );
        assert_eq!(
            parse_cacheable_max_age(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\nCache-Control: max-age=60"
            ),
            None
        );
    }

    #[test]
    fn parse_cacheable_max_age_rejects_uncacheable_directives() {
        let cases: &[&[u8]] = &[
            b"HTTP/1.1 200 OK\r\nCache-Control: no-store\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nCache-Control: max-age=60, no-store\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nCache-Control: No-Store, max-age=60\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nCache-Control: private\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nCache-Control: private, max-age=60\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nCache-Control: PRIVATE, max-age=60\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nCache-Control: no-cache\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nCache-Control: no-cache, max-age=60\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nCache-Control: No-Cache, max-age=60\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nCache-Control: max-age=60\r\nCache-Control: private\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nCache-Control: max-age=60\r\nCache-Control: no-store\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nCache-Control: max-age=60\r\nCache-Control: no-cache\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nCache-Control: max-age=0\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\nhello",
        ];

        for raw in cases {
            assert_eq!(
                parse_cacheable_max_age(raw),
                None,
                "expected None for {:?}",
                String::from_utf8_lossy(raw)
            );
        }
    }

    #[test]
    fn parse_cacheable_max_age_rejects_non_200_responses() {
        let statuses = [
            "HTTP/1.1 201 Created",
            "HTTP/1.1 204 No Content",
            "HTTP/1.1 301 Moved Permanently",
            "HTTP/1.1 304 Not Modified",
            "HTTP/1.1 404 Not Found",
            "HTTP/1.1 500 Internal Server Error",
        ];

        for status in statuses {
            let raw = format!("{status}\r\nCache-Control: public, max-age=60\r\n\r\n");
            assert_eq!(
                parse_cacheable_max_age(raw.as_bytes()),
                None,
                "expected None for status {status}"
            );
        }
    }

    #[test]
    fn parse_cacheable_max_age_handles_malformed_headers_without_panicking() {
        assert_eq!(parse_cacheable_max_age(b""), None);
        assert_eq!(parse_cacheable_max_age(&[0xff, 0xfe, 0xfd, 0xfc]), None);
        assert_eq!(
            parse_cacheable_max_age(b"HTTP/1.1 200 OK\r\nCache-Control: max-age=abc\r\n\r\n"),
            None
        );
        assert_eq!(
            parse_cacheable_max_age(b"HTTP/1.1 200 OK\r\nCache-Control: max-age=-10\r\n\r\n"),
            None
        );
        assert_eq!(
            parse_cacheable_max_age(b"HTTP/1.1 200 OK\r\nCache-Control: max-age=\r\n\r\n"),
            None
        );
        assert_eq!(
            parse_cacheable_max_age(b"HTTP/1.1 200 OK\r\nNotAValidHeaderLine\r\n\r\n"),
            None
        );
        assert_eq!(
            parse_cacheable_max_age(
                b"HTTP/1.1 200 OK\r\nNotAValidHeaderLine\r\nCache-Control: max-age=25\r\n\r\n"
            ),
            Some(25)
        );
        assert_eq!(
            parse_cacheable_max_age(b"HTTP/1.1 200 OK\r\nCache-Control: max-age=15"),
            Some(15)
        );
    }
}
