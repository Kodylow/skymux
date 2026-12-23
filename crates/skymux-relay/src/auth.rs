use crate::config::RelayConfig;
use skymux_proto::security::{normalize_peer_ip, rate_limit_key};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

/// Whether `ip` can only belong to infrastructure in front of the relay (a TLS-terminating
/// proxy on the same host or private network), never to a client on the public internet.
pub(crate) fn is_front_proxy_addr(ip: IpAddr) -> bool {
    match normalize_peer_ip(ip) {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || (o[0] == 100 && (o[1] & 0xc0) == 64)
        }
        IpAddr::V6(v6) => v6.is_loopback() || is_private_v6(v6),
    }
}

fn is_private_v6(v6: Ipv6Addr) -> bool {
    let first = v6.segments()[0];
    (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
}

/// Address to hold accountable for a request.
///
/// `relay-ws` normally sits behind a TLS proxy, so every socket comes from the proxy's own
/// address. Rate limiting that address would let one stranger's bad guesses lock out every
/// user. When the socket peer is such a proxy, use the nearest public address it reports in
/// `X-Forwarded-For`. Entries are read from the right because proxies append: anything a
/// client puts in the header itself ends up further left. A directly connected public peer
/// never gets to name its own address.
pub(crate) fn client_ip(peer: IpAddr, forwarded_for: &str) -> IpAddr {
    if !is_front_proxy_addr(peer) {
        return peer;
    }
    forwarded_for
        .rsplit(',')
        .map_while(|entry| entry.trim().parse::<IpAddr>().ok())
        .find(|ip| !is_front_proxy_addr(*ip))
        .unwrap_or(peer)
}

/// Value of `X-Forwarded-For` in a raw HTTP request head. Repeated headers are joined in
/// order, which is what RFC 9110 defines them to mean.
pub(crate) fn forwarded_for(head: &str) -> String {
    head.split("\r\n")
        .skip(1)
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.split_once(':'))
        .filter(|(name, _)| name.trim().eq_ignore_ascii_case("x-forwarded-for"))
        .map(|(_, value)| value.trim())
        .collect::<Vec<_>>()
        .join(",")
}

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

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn client_ip_trusts_forwarded_header_only_from_a_front_proxy() {
        // Direct public peers cannot rename themselves.
        assert_eq!(
            client_ip(ip("203.0.113.9"), "198.51.100.1"),
            ip("203.0.113.9")
        );
        // Behind a proxy, the entry the proxy appended wins over one the client supplied.
        assert_eq!(
            client_ip(ip("127.0.0.1"), "1.2.3.4, 198.51.100.7"),
            ip("198.51.100.7")
        );
        // Internal hops between the edge and the relay are skipped.
        assert_eq!(
            client_ip(ip("10.0.0.2"), "198.51.100.7, 10.1.2.3"),
            ip("198.51.100.7")
        );
        // Without a usable header the proxy itself is the only address known.
        for unusable in ["", "unknown", "198.51.100.7, garbage", "10.1.2.3"] {
            assert_eq!(client_ip(ip("10.0.0.2"), unusable), ip("10.0.0.2"));
        }
    }

    #[test]
    fn forwarded_for_joins_repeats_and_ignores_the_body() {
        let head = "POST /pair/claim HTTP/1.1\r\nX-Forwarded-For: 1.1.1.1\r\n\
                    x-forwarded-for: 2.2.2.2\r\n\r\nX-Forwarded-For: 3.3.3.3\r\n";
        assert_eq!(forwarded_for(head), "1.1.1.1,2.2.2.2");
    }
}
