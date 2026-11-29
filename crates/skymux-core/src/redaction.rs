use std::net::{IpAddr, Ipv6Addr, SocketAddr};

use crate::metrics::AbProbeModeStats;

fn starts_with_url_scheme(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    [
        "http://",
        "https://",
        "ws://",
        "wss://",
        "socks5://",
        "socks5h://",
        "tcp://",
        "tls://",
    ]
    .iter()
    .any(|scheme| lower.starts_with(scheme))
}

/// Scrub hostnames, IP addresses, socket endpoints, and URLs from free-form diagnostic
/// strings (`DiagnosticEvent::detail`, `AbProbeModeStats::last_error`, etc.) so operational
/// errors do not leak internal host or relay endpoint identifiers.
pub fn scrub_endpoint_identifiers(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut token_start: Option<usize> = None;

    for (idx, ch) in input.char_indices() {
        let in_url = token_start.is_some_and(|start| starts_with_url_scheme(&input[start..idx]));
        let is_delim = ch.is_whitespace()
            || matches!(
                ch,
                '(' | ')' | '\'' | '"' | ',' | ';' | '<' | '>' | '{' | '}'
            )
            || (ch == '=' && !in_url);
        if is_delim {
            if let Some(start) = token_start.take() {
                out.push_str(&scrub_token(&input[start..idx]));
            }
            out.push(ch);
        } else if token_start.is_none() {
            token_start = Some(idx);
        }
    }
    if let Some(start) = token_start {
        out.push_str(&scrub_token(&input[start..]));
    }
    out
}

fn scrub_token(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }

    // Peel trailing sentence punctuation without disturbing bare IPv6 addresses like "::1".
    let mut end = raw.len();
    while end > 0 {
        let slice = &raw[..end];
        let last = slice.as_bytes()[end - 1];
        if matches!(last, b'.' | b'!' | b'?')
            || (last == b':' && !slice.ends_with("::") && slice.parse::<IpAddr>().is_err())
        {
            end -= 1;
        } else {
            break;
        }
    }
    let core = &raw[..end];
    let suffix = &raw[end..];
    if core.is_empty() {
        return raw.to_string();
    }

    let lower = core.to_ascii_lowercase();
    for scheme in [
        "http://",
        "https://",
        "ws://",
        "wss://",
        "socks5://",
        "socks5h://",
        "tcp://",
        "tls://",
    ] {
        if lower.starts_with(scheme) {
            return format!("<redacted-url>{suffix}");
        }
    }

    if is_bracketed_ipv6(core) || core.parse::<SocketAddr>().is_ok() {
        return format!("<redacted-endpoint>{suffix}");
    }

    if core.parse::<IpAddr>().is_ok() {
        return format!("<redacted-ip>{suffix}");
    }

    if let Some((host, port_str)) = core.rsplit_once(':') {
        if !host.is_empty()
            && port_str.parse::<u16>().is_ok()
            && (host.eq_ignore_ascii_case("localhost")
                || host.parse::<IpAddr>().is_ok()
                || is_hostname(host))
        {
            return format!("<redacted-endpoint>{suffix}");
        }
    }

    if core.eq_ignore_ascii_case("localhost") || is_hostname(core) {
        return format!("<redacted-host>{suffix}");
    }

    raw.to_string()
}

fn is_bracketed_ipv6(s: &str) -> bool {
    let Some(rest) = s.strip_prefix('[') else {
        return false;
    };
    let Some((inside, after)) = rest.split_once(']') else {
        return false;
    };
    let addr_part = inside.split('%').next().unwrap_or(inside);
    if addr_part.parse::<Ipv6Addr>().is_err() {
        return false;
    }
    if after.is_empty() {
        return true;
    }
    after
        .strip_prefix(':')
        .is_some_and(|p| p.parse::<u16>().is_ok())
}

fn is_hostname(s: &str) -> bool {
    if !s.contains('.') || s.len() > 253 {
        return false;
    }
    let labels: Vec<&str> = s.split('.').collect();
    if labels.len() < 2 {
        return false;
    }
    let Some(tld) = labels.last() else {
        return false;
    };
    if tld.len() < 2 || !tld.bytes().all(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    labels.iter().all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

pub(crate) fn scrub_probe_mode_stats(mut stats: AbProbeModeStats) -> AbProbeModeStats {
    stats.last_error = stats.last_error.map(|err| scrub_endpoint_identifiers(&err));
    stats
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrub_endpoint_identifiers_redacts_hosts_ips_and_urls() {
        assert_eq!(
            scrub_endpoint_identifiers("failed to connect to 127.0.0.1:8444: connection refused"),
            "failed to connect to <redacted-endpoint>: connection refused"
        );
        assert_eq!(
            scrub_endpoint_identifiers("tls error for relay.prod.example.com:8443 (10.0.0.5)"),
            "tls error for <redacted-endpoint> (<redacted-ip>)"
        );
        assert_eq!(
            scrub_endpoint_identifiers("websocket failed at wss://relay.example.com:8443/ws?a=1"),
            "websocket failed at <redacted-url>"
        );
        assert_eq!(
            scrub_endpoint_identifiers("reset by peer [::ffff:192.168.1.10]:443 on 2001:db8::1"),
            "reset by peer <redacted-endpoint> on <redacted-ip>"
        );
        assert_eq!(
            scrub_endpoint_identifiers("lookup failed for localhost:19840 and localhost"),
            "lookup failed for <redacted-endpoint> and <redacted-host>"
        );
        // Preserves benign operational metrics and messages.
        assert_eq!(
            scrub_endpoint_identifiers("direct=12.5ms socks=4.2ms edge=0.0ms"),
            "direct=12.5ms socks=4.2ms edge=0.0ms"
        );
        assert_eq!(
            scrub_endpoint_identifiers("watchdog evicted stalled carrier"),
            "watchdog evicted stalled carrier"
        );
    }
}
