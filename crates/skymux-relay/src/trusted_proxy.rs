//! Which address to hold accountable when a proxy sits in front of the relay.
//!
//! Behind an HTTPS front end every socket comes from the proxy, so limits keyed by the socket
//! address would be shared by every user. `X-Forwarded-For` names the real client, but anyone
//! can send that header. It is therefore ignored unless the operator has listed the proxy.

use anyhow::{anyhow, Result};
use skymux_proto::security::normalize_peer_ip;
use std::net::IpAddr;
use std::str::FromStr;

const ENV: &str = "SKYMUX_TRUSTED_PROXIES";
const MAX_HOPS: usize = 8;

/// What the `private` keyword stands for: a proxy on the same host or private network.
const PRIVATE_RANGES: [&str; 8] = [
    "127.0.0.0/8",
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "169.254.0.0/16",
    "100.64.0.0/10",
    "::1/128",
    "fc00::/7",
];

/// Proxies whose `X-Forwarded-For` header is believed. Trusts nobody by default.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum TrustedProxies {
    #[default]
    Nobody,
    /// Proxies known by address.
    Networks(Vec<Network>),
    /// This many proxies, whatever their addresses. For hosts such as Replit, whose front end
    /// uses changing public addresses but is the only way to reach the relay.
    Hops(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Network {
    base: IpAddr,
    prefix: u32,
}

impl TrustedProxies {
    /// Read `SKYMUX_TRUSTED_PROXIES`. A malformed value is an error rather than being ignored,
    /// because a typo would silently put every user back under one shared limit.
    pub fn from_env() -> Result<Self> {
        match std::env::var(ENV) {
            Ok(list) => list.parse(),
            Err(std::env::VarError::NotPresent) => Ok(Self::default()),
            Err(e) => Err(anyhow!("{ENV}: {e}")),
        }
    }

    /// Whether `ip` may name the client it connects for.
    pub(crate) fn trusts(&self, ip: IpAddr) -> bool {
        let ip = normalize_peer_ip(ip);
        match self {
            Self::Nobody => false,
            Self::Networks(networks) => networks.iter().any(|network| network.contains(ip)),
            Self::Hops(_) => true,
        }
    }

    /// The client behind `peer`.
    ///
    /// Entries are read from the right because proxies append: anything a client puts in the
    /// header itself ends up further left. With a list, the client is the first entry that is
    /// not a trusted proxy. With a count, each proxy added one entry, so the client is that many
    /// entries from the right. If the header names none, the socket address is all there is.
    pub(crate) fn client_ip(&self, peer: IpAddr, forwarded_for: &str) -> IpAddr {
        let mut entries = forwarded_for
            .rsplit(',')
            .map_while(|entry| entry.trim().parse::<IpAddr>().ok());
        let client = match self {
            Self::Hops(count) => entries.nth(count.saturating_sub(1)),
            _ if self.trusts(peer) => entries.find(|ip| !self.trusts(*ip)),
            _ => None,
        };
        client.unwrap_or(peer)
    }

    /// Show an operator how their own request arrived, so they can fill in the setting.
    ///
    /// The suggestion assumes the caller sent no `X-Forwarded-For` of their own. The first entry
    /// is then the caller, and the later entries and the socket peer are the proxies between.
    pub(crate) fn explain(&self, peer: IpAddr, forwarded_for: &str) -> serde_json::Value {
        let peer = normalize_peer_ip(peer);
        let entries: Vec<&str> = forwarded_for
            .split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .collect();
        serde_json::json!({
            "ok": true,
            "connected_from": peer.to_string(),
            "x_forwarded_for": entries,
            "limits_apply_to": normalize_peer_ip(self.client_ip(peer, forwarded_for)).to_string(),
            "suggested_trusted_proxies": suggest(peer, &entries),
        })
    }
}

/// A value for the setting, or `None` when the header doesn't settle it.
///
/// A public `peer` gets no suggestion: the relay is then reachable from the internet, so only
/// its proxy's own published addresses are safe to trust.
fn suggest(peer: IpAddr, entries: &[&str]) -> Option<String> {
    let addresses = entries
        .iter()
        .map(|entry| entry.parse::<IpAddr>().ok())
        .collect::<Option<Vec<_>>>()?;
    let (_caller, hops) = addresses.split_first()?;
    let private: TrustedProxies = "private".parse().ok()?;
    if !private.trusts(peer) {
        return None;
    }
    if hops.iter().all(|hop| private.trusts(*hop)) {
        return Some("private".to_string());
    }
    Some(format!("hops:{}", addresses.len()))
}

/// Comma-separated addresses, CIDR ranges and the word `private`, or `hops:N` alone.
impl FromStr for TrustedProxies {
    type Err = anyhow::Error;

    fn from_str(list: &str) -> Result<Self> {
        if let Some(count) = list.trim().strip_prefix("hops:") {
            return match count.trim().parse() {
                Ok(count @ 1..=MAX_HOPS) => Ok(Self::Hops(count)),
                _ => Err(anyhow!("{ENV}: hops: needs a number from 1 to {MAX_HOPS}")),
            };
        }
        let mut networks = Vec::new();
        for entry in list.split(',').map(str::trim).filter(|e| !e.is_empty()) {
            if entry.eq_ignore_ascii_case("private") {
                for range in PRIVATE_RANGES {
                    networks.push(range.parse()?);
                }
            } else {
                networks.push(entry.parse()?);
            }
        }
        if networks.is_empty() {
            return Ok(Self::Nobody);
        }
        Ok(Self::Networks(networks))
    }
}

impl Network {
    fn contains(&self, ip: IpAddr) -> bool {
        match (self.base, ip) {
            (IpAddr::V4(base), IpAddr::V4(ip)) => {
                let shift = 32 - self.prefix;
                u32::from(base).checked_shr(shift) == u32::from(ip).checked_shr(shift)
            }
            (IpAddr::V6(base), IpAddr::V6(ip)) => {
                let shift = 128 - self.prefix;
                u128::from(base).checked_shr(shift) == u128::from(ip).checked_shr(shift)
            }
            _ => false,
        }
    }
}

impl FromStr for Network {
    type Err = anyhow::Error;

    fn from_str(entry: &str) -> Result<Self> {
        let invalid = || {
            anyhow!(
                "{ENV}: {entry:?} is not an IP address, a CIDR range, \"private\" or \"hops:N\""
            )
        };
        let (address, prefix) = match entry.split_once('/') {
            Some((address, prefix)) => (address, Some(prefix)),
            None => (entry, None),
        };
        let base: IpAddr = address.trim().parse().map_err(|_| invalid())?;
        let widest = if base.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            Some(p) => p.trim().parse().map_err(|_| invalid())?,
            None => widest,
        };
        if prefix > widest {
            return Err(invalid());
        }
        Ok(Self { base, prefix })
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn proxies(list: &str) -> TrustedProxies {
        list.parse().unwrap()
    }

    #[test]
    fn forwarded_header_is_ignored_unless_the_operator_trusts_the_peer() {
        for peer in ["127.0.0.1", "10.0.0.2", "203.0.113.9"] {
            let nobody = TrustedProxies::default();
            assert_eq!(nobody.client_ip(ip(peer), "198.51.100.1"), ip(peer));
        }
        let edge = proxies("192.0.2.0/24");
        assert_eq!(
            edge.client_ip(ip("192.0.2.77"), "198.51.100.1"),
            ip("198.51.100.1")
        );
        assert_eq!(
            edge.client_ip(ip("192.0.3.1"), "198.51.100.1"),
            ip("192.0.3.1")
        );
    }

    #[test]
    fn takes_the_entry_nearest_the_trusted_proxies() {
        let trusted = proxies("private, 192.0.2.0/24");
        // The entry the proxy appended wins over one the client supplied.
        assert_eq!(
            trusted.client_ip(ip("127.0.0.1"), "1.2.3.4, 198.51.100.7"),
            ip("198.51.100.7")
        );
        // Trusted hops between the edge and the relay are skipped.
        assert_eq!(
            trusted.client_ip(ip("::ffff:10.0.0.2"), "198.51.100.7, 192.0.2.8, 10.1.2.3"),
            ip("198.51.100.7")
        );
        for unusable in ["", "unknown", "198.51.100.7, garbage", "10.1.2.3"] {
            assert_eq!(trusted.client_ip(ip("10.0.0.2"), unusable), ip("10.0.0.2"));
        }
    }

    #[test]
    fn suggested_setting_picks_out_the_caller() {
        let caller = "198.51.100.7";
        for (peer, header, expected) in [
            ("127.0.0.1", "198.51.100.7", "private"),
            ("10.0.0.2", "198.51.100.7, 10.1.2.3", "private"),
            // A public front end, whose address may change, ahead of a private proxy.
            ("::ffff:127.0.0.1", "198.51.100.7, 192.0.2.8", "hops:2"),
        ] {
            let shown = TrustedProxies::default().explain(ip(peer), header);
            assert_eq!(shown["suggested_trusted_proxies"], expected, "{header}");
            assert_ne!(shown["limits_apply_to"], caller);

            // Once applied, an address the caller makes up lands further left, changing nothing.
            for sent in [header.to_string(), format!("203.0.113.99, {header}")] {
                let shown = proxies(expected).explain(ip(peer), &sent);
                assert_eq!(shown["limits_apply_to"], caller, "{sent}");
            }
        }
        let public_peer = TrustedProxies::default().explain(ip("192.0.2.9"), caller);
        assert!(public_peer["suggested_trusted_proxies"].is_null());
        for unusable in ["", "unknown", "198.51.100.7, garbage"] {
            let shown = TrustedProxies::default().explain(ip("10.0.0.2"), unusable);
            assert!(shown["suggested_trusted_proxies"].is_null(), "{unusable}");
        }
    }

    #[test]
    fn counting_hops_falls_back_to_the_socket_when_entries_are_missing() {
        let two = proxies("hops:2");
        let peer = ip("127.0.0.1");
        for header in ["", "198.51.100.7", "198.51.100.7, unknown"] {
            assert_eq!(two.client_ip(peer, header), peer, "{header}");
        }
    }

    #[test]
    fn parses_ranges_and_refuses_typos() {
        assert!(proxies("0.0.0.0/0").trusts(ip("203.0.113.1")));
        assert!(!proxies("0.0.0.0/0").trusts(ip("2001:db8::1")));
        assert!(proxies("2001:db8::/32").trusts(ip("2001:db8:1::5")));
        assert!(!proxies("192.0.2.1").trusts(ip("192.0.2.2")));
        assert_eq!(proxies(" , "), TrustedProxies::default());
        for typo in [
            "proxy.example",
            "hops:0",
            "hops:two",
            "private,hops:2",
            "10.0.0.0/33",
            "10.0.0.0/x",
            "10.0.0/8",
        ] {
            assert!(typo.parse::<TrustedProxies>().is_err(), "accepted {typo}");
        }
    }

    #[test]
    fn forwarded_for_joins_repeats_and_ignores_the_body() {
        let head = "POST /pair/claim HTTP/1.1\r\nX-Forwarded-For: 1.1.1.1\r\n\
                    x-forwarded-for: 2.2.2.2\r\n\r\nX-Forwarded-For: 3.3.3.3\r\n";
        assert_eq!(forwarded_for(head), "1.1.1.1,2.2.2.2");
    }
}
