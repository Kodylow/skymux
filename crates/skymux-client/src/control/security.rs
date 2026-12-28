use crate::config::is_loopback_ip;
use std::net::{Ipv4Addr, Ipv6Addr};

pub(crate) fn is_sensitive_control_path(path: &str) -> bool {
    matches!(
        path,
        "/status" | "/trouble" | "/metrics" | "/diagnostics/bundle"
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedAuthority {
    pub(crate) host: String,
    pub(crate) port: Option<u16>,
}

pub(crate) fn parse_authority(raw: &str) -> Option<ParsedAuthority> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return None;
    }
    if let Some(after_open) = trimmed.strip_prefix('[') {
        let close_idx = after_open.find(']')?;
        let ip_part = &after_open[..close_idx];
        let rest = &after_open[close_idx + 1..];
        let port = if rest.is_empty() {
            None
        } else {
            let port_str = rest.strip_prefix(':')?;
            let p = port_str.parse::<u16>().ok()?;
            if p == 0 {
                return None;
            }
            Some(p)
        };
        let v6 = ip_part.parse::<Ipv6Addr>().ok()?;
        return Some(ParsedAuthority {
            host: format!("[{v6}]"),
            port,
        });
    }

    // Reject bare IPv6 without brackets in Host/Origin (ambiguous with port).
    if trimmed.matches(':').count() > 1 {
        return None;
    }

    let (host_part, port) = match trimmed.rsplit_once(':') {
        Some((h, port_str)) => {
            let p = port_str.parse::<u16>().ok()?;
            if p == 0 {
                return None;
            }
            (h, Some(p))
        }
        None => (trimmed, None),
    };

    if let Ok(v4) = host_part.parse::<Ipv4Addr>() {
        return Some(ParsedAuthority {
            host: v4.to_string(),
            port,
        });
    }
    if is_valid_hostname(host_part) {
        return Some(ParsedAuthority {
            host: host_part.to_ascii_lowercase(),
            port,
        });
    }
    None
}

/// Only names of this device itself, so that a website can't point its own name here.
fn is_this_device(auth: &ParsedAuthority) -> bool {
    let bare = auth.host.trim_start_matches('[').trim_end_matches(']');
    bare == "localhost" || bare.parse().is_ok_and(is_loopback_ip)
}

pub(crate) fn validate_control_host(headers: &[(String, String)]) -> Option<ParsedAuthority> {
    let mut host_values = headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("host"))
        .map(|(_, v)| v.as_str());
    let raw_host = host_values.next()?;
    // Reject duplicate Host headers to prevent request-smuggling / DNS-rebinding ambiguity.
    if host_values.next().is_some() {
        return None;
    }
    parse_authority(raw_host).filter(is_this_device)
}

fn parse_origin_header(raw: &str) -> Option<(u16, ParsedAuthority)> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("null") {
        return None;
    }
    let (default_port, rest) = if let Some(r) = trimmed.strip_prefix("http://") {
        (80u16, r)
    } else {
        let r = trimmed.strip_prefix("https://")?;
        (443u16, r)
    };
    if rest.contains('/') || rest.contains('?') || rest.contains('#') || rest.contains('@') {
        return None;
    }
    let auth = parse_authority(rest)?;
    Some((default_port, auth))
}

fn origin_matches_host(raw_origin: &str, host: &ParsedAuthority) -> bool {
    let Some((default_port, origin_auth)) = parse_origin_header(raw_origin) else {
        return false;
    };
    if origin_auth.host != host.host {
        return false;
    }
    let origin_port = origin_auth.port.unwrap_or(default_port);
    match host.port {
        Some(req_port) => origin_port == req_port,
        None => origin_auth.port.is_none() || origin_port == default_port,
    }
}

pub(crate) fn is_control_csrf_safe(headers: &[(String, String)], host: &ParsedAuthority) -> bool {
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("sec-fetch-site") {
            let val = v.trim();
            if !val.eq_ignore_ascii_case("same-origin") && !val.eq_ignore_ascii_case("none") {
                return false;
            }
        }
    }
    let mut origin_seen = false;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("origin") {
            if origin_seen {
                return false;
            }
            origin_seen = true;
            if !origin_matches_host(v, host) {
                return false;
            }
        }
    }
    true
}

fn is_valid_hostname(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && label.as_bytes()[0].is_ascii_alphanumeric()
            && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_host_and_csrf_validators_reject_dns_rebinding_and_cross_site_origins() {
        // Trusted loopback hosts
        for h in [
            "127.0.0.1:19840",
            "127.0.0.1",
            "localhost:19840",
            "localhost",
            "[::1]:19840",
        ] {
            let hdrs = vec![("Host".to_string(), h.to_string())];
            assert!(
                validate_control_host(&hdrs).is_some(),
                "expected loopback Host {h:?} to be trusted"
            );
        }

        // Untrusted / DNS-rebinding hosts
        for h in [
            "evil.com",
            "evil.com:19840",
            "127.0.0.1.evil.com",
            "192.168.1.42:19840",
            "169.254.169.254",
            "0.0.0.0:19840",
            "localhost:0",
            "cabin.local:19840",
            "127.0.0.1:19840\"; alert(1); //",
            "",
        ] {
            let hdrs = vec![("Host".to_string(), h.to_string())];
            assert!(
                validate_control_host(&hdrs).is_none(),
                "expected Host {h:?} to be rejected"
            );
        }

        // Missing or duplicate Host rejected
        assert!(validate_control_host(&[]).is_none());
        assert!(validate_control_host(&[
            ("Host".to_string(), "127.0.0.1:19840".to_string()),
            ("Host".to_string(), "evil.com".to_string()),
        ])
        .is_none());

        // CSRF checks
        let host = parse_authority("127.0.0.1:19840").unwrap();
        assert!(is_control_csrf_safe(&[], &host));
        assert!(is_control_csrf_safe(
            &[
                ("Origin".to_string(), "http://127.0.0.1:19840".to_string()),
                ("Sec-Fetch-Site".to_string(), "same-origin".to_string()),
            ],
            &host
        ));
        assert!(is_control_csrf_safe(
            &[("Sec-Fetch-Site".to_string(), "none".to_string())],
            &host
        ));
        for bad in [
            vec![("Origin".to_string(), "https://evil.com".to_string())],
            vec![("Origin".to_string(), "null".to_string())],
            vec![("Origin".to_string(), "http://127.0.0.1:9999".to_string())],
            vec![("Sec-Fetch-Site".to_string(), "cross-site".to_string())],
            vec![("Sec-Fetch-Site".to_string(), "same-site".to_string())],
        ] {
            assert!(
                !is_control_csrf_safe(&bad, &host),
                "expected CSRF headers {bad:?} to be rejected"
            );
        }
    }
}
