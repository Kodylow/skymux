use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv6Addr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Default maximum number of distinct peer IPs tracked concurrently by [`PerIpRateLimiter`].
pub const DEFAULT_MAX_TRACKED_IPS: usize = 4_096;

/// Constant-time byte-slice comparison for secrets, tokens, and HMAC digests.
///
/// Returns `true` if and only if `a` and `b` have identical lengths and identical bytes,
/// accumulating all byte differences without short-circuiting on the first mismatch.
#[inline]
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

/// Normalize IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) to their canonical IPv4 form
/// so dual-stack listeners apply per-IP limits consistently.
#[inline]
pub fn normalize_peer_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        IpAddr::V4(v4) => IpAddr::V4(v4),
    }
}

/// Key under which a peer is rate limited.
///
/// IPv4 peers are keyed by address. IPv6 peers are keyed by their /64, because a single
/// subscriber controls at least that many addresses and could otherwise take a fresh one
/// for every attempt.
#[inline]
pub fn rate_limit_key(ip: IpAddr) -> IpAddr {
    match normalize_peer_ip(ip) {
        IpAddr::V6(v6) => {
            let s = v6.segments();
            IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
        v4 => v4,
    }
}

/// Bounded, thread-safe per-IP sliding-window rate limiter.
///
/// Tracks per-IP request timestamps over a configurable sliding window and enforces both
/// a per-IP request limit and a maximum number of concurrently tracked IPs. When the IP
/// table reaches capacity, expired entries are evicted first; if the table remains full
/// with active entries, new unseen IPs fail closed until capacity frees up.
pub struct PerIpRateLimiter {
    max_requests: usize,
    window: Duration,
    max_tracked_ips: usize,
    buckets: Mutex<HashMap<IpAddr, VecDeque<Instant>>>,
}

impl PerIpRateLimiter {
    /// Create a rate limiter with explicit per-IP limit, sliding window, and tracked-IP cap.
    ///
    /// Zero values are clamped to safe minimums (`1` request, `1s` window, `1` tracked IP).
    pub fn new(max_requests: usize, window: Duration, max_tracked_ips: usize) -> Self {
        Self {
            max_requests: max_requests.max(1),
            window: if window.is_zero() {
                Duration::from_secs(1)
            } else {
                window
            },
            max_tracked_ips: max_tracked_ips.max(1),
            buckets: Mutex::new(HashMap::new()),
        }
    }

    /// Create a rate limiter using [`DEFAULT_MAX_TRACKED_IPS`].
    pub fn with_default_cap(max_requests: usize, window: Duration) -> Self {
        Self::new(max_requests, window, DEFAULT_MAX_TRACKED_IPS)
    }

    pub fn max_requests(&self) -> usize {
        self.max_requests
    }

    pub fn window(&self) -> Duration {
        self.window
    }

    pub fn max_tracked_ips(&self) -> usize {
        self.max_tracked_ips
    }

    /// Return the number of currently tracked peer IP buckets.
    pub fn tracked_ip_count(&self) -> usize {
        let map = match self.buckets.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        map.len()
    }

    /// Check whether `peer_ip` is currently over its rate limit without recording a request.
    pub fn is_currently_limited(&self, peer_ip: IpAddr) -> bool {
        self.is_currently_limited_at(peer_ip, Instant::now())
    }

    /// Record a request from `peer_ip`, returning `Ok(())` if allowed or
    /// `Err(retry_after_secs)` (at least 1 second) if rate-limited.
    pub fn check_and_record(&self, peer_ip: IpAddr) -> Result<(), u64> {
        self.check_and_record_at(peer_ip, Instant::now())
    }

    pub(crate) fn is_currently_limited_at(&self, peer_ip: IpAddr, now: Instant) -> bool {
        let key = rate_limit_key(peer_ip);
        let map = match self.buckets.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let Some(timestamps) = map.get(&key) else {
            return false;
        };
        let active = timestamps
            .iter()
            .filter(|&&ts| now.saturating_duration_since(ts) < self.window)
            .count();
        active >= self.max_requests
    }

    pub(crate) fn check_and_record_at(&self, peer_ip: IpAddr, now: Instant) -> Result<(), u64> {
        let key = rate_limit_key(peer_ip);
        let mut map = match self.buckets.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };

        if map.len() >= self.max_tracked_ips && !map.contains_key(&key) {
            map.retain(|_, timestamps| {
                prune_expired(timestamps, now, self.window);
                !timestamps.is_empty()
            });
            if map.len() >= self.max_tracked_ips {
                return Err(self.window.as_secs().max(1));
            }
        }

        let timestamps = map.entry(key).or_default();
        prune_expired(timestamps, now, self.window);

        if timestamps.len() >= self.max_requests {
            let remaining = timestamps
                .front()
                .map(|&oldest| {
                    self.window
                        .saturating_sub(now.saturating_duration_since(oldest))
                })
                .unwrap_or(self.window);
            return Err(remaining.as_secs().max(1));
        }

        timestamps.push_back(now);
        Ok(())
    }
}

fn prune_expired(timestamps: &mut VecDeque<Instant>, now: Instant, window: Duration) {
    while timestamps
        .front()
        .is_some_and(|&ts| now.saturating_duration_since(ts) >= window)
    {
        timestamps.pop_front();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn constant_time_eq_handles_equal_unequal_empty_and_length_mismatch() {
        assert!(constant_time_eq(b"", b""));
        assert!(constant_time_eq(
            b"skymux-secret-token",
            b"skymux-secret-token"
        ));
        assert!(!constant_time_eq(
            b"skymux-secret-token",
            b"skymux-secret-tokeN"
        ));
        assert!(!constant_time_eq(
            b"Xkymux-secret-token",
            b"skymux-secret-token"
        ));
        assert!(!constant_time_eq(b"short", b"longer"));
        assert!(!constant_time_eq(b"longer", b"short"));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(!constant_time_eq(b"a", b""));
    }

    #[test]
    fn normalize_peer_ip_unwraps_ipv4_mapped_ipv6() {
        let v4 = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 5));
        let mapped = IpAddr::V6(Ipv4Addr::new(203, 0, 113, 5).to_ipv6_mapped());
        let pure_v6 = IpAddr::V6(Ipv6Addr::new(0x2606, 0x4700, 0, 0, 0, 0, 0, 1));
        assert_eq!(normalize_peer_ip(v4), v4);
        assert_eq!(normalize_peer_ip(mapped), v4);
        assert_eq!(normalize_peer_ip(pure_v6), pure_v6);
    }

    #[test]
    fn ipv6_peers_in_one_64_share_a_rate_limit() {
        let limiter = PerIpRateLimiter::new(1, Duration::from_secs(10), 16);
        let t0 = Instant::now();
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert!(limiter
            .check_and_record_at(ip("2606:4700:0:1::1"), t0)
            .is_ok());
        assert!(limiter
            .check_and_record_at(ip("2606:4700:0:1:dead:beef::2"), t0)
            .is_err());
        assert!(limiter
            .check_and_record_at(ip("2606:4700:0:2::1"), t0)
            .is_ok());
    }

    #[test]
    fn rate_limiter_enforces_sliding_window_and_expiration() {
        let limiter = PerIpRateLimiter::new(2, Duration::from_secs(10), 16);
        let ip = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 10));
        let mapped_ip = IpAddr::V6(Ipv4Addr::new(198, 51, 100, 10).to_ipv6_mapped());
        let t0 = Instant::now();

        assert!(!limiter.is_currently_limited_at(ip, t0));
        assert!(limiter.check_and_record_at(ip, t0).is_ok());
        assert!(!limiter.is_currently_limited_at(ip, t0 + Duration::from_secs(4)));

        // Second request at t0 + 4s via IPv4-mapped IPv6 shares the same bucket.
        assert!(limiter
            .check_and_record_at(mapped_ip, t0 + Duration::from_secs(4))
            .is_ok());
        assert!(limiter.is_currently_limited_at(ip, t0 + Duration::from_secs(5)));

        // Third request at t0 + 5s must be rejected with ~5s retry-after.
        let err = limiter
            .check_and_record_at(ip, t0 + Duration::from_secs(5))
            .unwrap_err();
        assert_eq!(err, 5);

        // At t0 + 10s, the first request (at t0) slides out while the t0+4s request remains.
        assert!(!limiter.is_currently_limited_at(ip, t0 + Duration::from_secs(10)));
        assert!(limiter
            .check_and_record_at(ip, t0 + Duration::from_secs(10))
            .is_ok());

        // Still at capacity (t0+4s and t0+10s are active) until t0 + 14s.
        let err = limiter
            .check_and_record_at(ip, t0 + Duration::from_secs(11))
            .unwrap_err();
        assert_eq!(err, 3);
        assert!(limiter
            .check_and_record_at(ip, t0 + Duration::from_secs(14))
            .is_ok());
    }

    #[test]
    fn rate_limiter_enforces_eviction_and_tracked_ip_cap() {
        let limiter = PerIpRateLimiter::new(2, Duration::from_secs(10), 2);
        let ip1 = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1));
        let ip2 = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 2));
        let ip3 = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 3));
        let t0 = Instant::now();

        assert!(limiter.check_and_record_at(ip1, t0).is_ok());
        assert!(limiter
            .check_and_record_at(ip2, t0 + Duration::from_secs(5))
            .is_ok());
        assert_eq!(limiter.tracked_ip_count(), 2);

        // While both ip1 and ip2 are active within the window, ip3 fails closed at cap.
        let err = limiter
            .check_and_record_at(ip3, t0 + Duration::from_secs(6))
            .unwrap_err();
        assert_eq!(err, 10);
        assert_eq!(limiter.tracked_ip_count(), 2);

        // Existing tracked IPs can still use their remaining quota while table is at cap.
        assert!(limiter
            .check_and_record_at(ip1, t0 + Duration::from_secs(6))
            .is_ok());

        // Once ip2's entry expires at t0 + 15s (and ip1's at t0 + 16s), eviction makes room for ip3.
        assert!(limiter
            .check_and_record_at(ip3, t0 + Duration::from_secs(16))
            .is_ok());
        assert_eq!(limiter.tracked_ip_count(), 1);
    }
}
