use crate::auth::ProxyAuth;
use crate::config::is_loopback_ip;
use skymux_net::constant_time_eq;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use zeroize::Zeroize;

pub(crate) fn is_control_authorized(
    headers: &[(String, String)],
    expected_token: Option<&str>,
) -> bool {
    let Some(expected) = expected_token else {
        return true;
    };
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("authorization") {
            if let Some((scheme, token)) = v.trim().split_once(' ') {
                if scheme.eq_ignore_ascii_case("bearer")
                    && constant_time_eq(token.trim().as_bytes(), expected.as_bytes())
                {
                    return true;
                }
            }
        } else if k.eq_ignore_ascii_case("x-skymux-token")
            && constant_time_eq(v.trim().as_bytes(), expected.as_bytes())
        {
            return true;
        }
    }
    false
}

pub(crate) fn is_sensitive_control_path(path: &str) -> bool {
    matches!(
        path,
        "/status"
            | "/metrics"
            | "/diagnostics/bundle"
            | "/diagnostics/probe"
            | "/lan-share/credentials"
    )
}

fn scrub_secret_str(
    input: &str,
    proxy_auth: Option<&ProxyAuth>,
    control_auth_token: Option<&str>,
) -> String {
    let mut out = input.to_string();
    if let Some(auth) = proxy_auth {
        let mut basic_header = auth.basic_auth_header_value();
        if let Some(b64_part) = basic_header.strip_prefix("Basic ") {
            out = out.replace(&basic_header, "Basic <redacted-proxy-auth>");
            out = out.replace(b64_part, "<redacted-proxy-auth>");
        }
        basic_header.zeroize();

        let mut pair = format!("{}:{}", auth.username, auth.password);
        out = out.replace(&pair, "<redacted-proxy-auth>");
        pair.zeroize();

        if !auth.password.is_empty() {
            out = out.replace(&auth.password, "<redacted-secret>");
        }
    }
    if let Some(tok) = control_auth_token {
        if !tok.is_empty() {
            out = out.replace(tok, "<redacted-token>");
        }
    }
    out
}

pub(crate) fn scrub_diagnostic_bundle(
    bundle: &mut skymux_core::DiagnosticBundle,
    proxy_auth: Option<&ProxyAuth>,
    control_auth_token: Option<&str>,
) {
    if proxy_auth.is_none() && control_auth_token.is_none() {
        return;
    }
    bundle.metrics.relay_addr =
        scrub_secret_str(&bundle.metrics.relay_addr, proxy_auth, control_auth_token);
    for ev in &mut bundle.events {
        ev.detail = scrub_secret_str(&ev.detail, proxy_auth, control_auth_token);
    }
    for probe in &mut bundle.ab_probes {
        probe.target_url = scrub_secret_str(&probe.target_url, proxy_auth, control_auth_token);
        if let Some(ref mut err) = probe.baseline_direct.last_error {
            *err = scrub_secret_str(err, proxy_auth, control_auth_token);
        }
        if let Some(ref mut err) = probe.skymux_socks_e2e.last_error {
            *err = scrub_secret_str(err, proxy_auth, control_auth_token);
        }
        if let Some(ref mut edge) = probe.skymux_edge_1rtt {
            if let Some(ref mut err) = edge.last_error {
                *err = scrub_secret_str(err, proxy_auth, control_auth_token);
            }
        }
    }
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

fn is_lan_or_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private(),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_lan_or_private_ip(IpAddr::V4(v4));
            }
            v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

fn is_trusted_control_authority(
    auth: &ParsedAuthority,
    bound_addr: SocketAddr,
    allow_lan_host: bool,
) -> bool {
    let bare = auth
        .host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(auth.host.as_str());

    if bare.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if let Ok(ip) = bare.parse::<IpAddr>() {
        if is_loopback_ip(ip) {
            return true;
        }
        if allow_lan_host || !is_loopback_ip(bound_addr.ip()) {
            if !bound_addr.ip().is_unspecified() && ip == bound_addr.ip() {
                return true;
            }
            if is_lan_or_private_ip(ip) {
                return true;
            }
        }
        return false;
    }
    if (allow_lan_host || !is_loopback_ip(bound_addr.ip())) && bare.ends_with(".local") {
        return true;
    }
    false
}

pub(crate) fn validate_control_host(
    headers: &[(String, String)],
    bound_addr: SocketAddr,
    allow_lan_host: bool,
) -> Option<ParsedAuthority> {
    let mut host_values = headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("host"))
        .map(|(_, v)| v.as_str());
    let raw_host = host_values.next()?;
    // Reject duplicate Host headers to prevent request-smuggling / DNS-rebinding ambiguity.
    if host_values.next().is_some() {
        return None;
    }
    let parsed = parse_authority(raw_host)?;
    if is_trusted_control_authority(&parsed, bound_addr, allow_lan_host) {
        Some(parsed)
    } else {
        None
    }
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

pub(crate) fn sanitize_pac_host(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return "127.0.0.1".to_string();
    }

    if let Some(after_open) = trimmed.strip_prefix('[') {
        let Some(close_idx) = after_open.find(']') else {
            return "127.0.0.1".to_string();
        };
        let ip_part = &after_open[..close_idx];
        let rest = &after_open[close_idx + 1..];
        if !rest.is_empty() {
            let Some(port_str) = rest.strip_prefix(':') else {
                return "127.0.0.1".to_string();
            };
            if port_str.parse::<u16>().ok().filter(|&p| p > 0).is_none() {
                return "127.0.0.1".to_string();
            }
        }
        return match ip_part.parse::<Ipv6Addr>() {
            Ok(v6) => format!("[{v6}]"),
            Err(_) => "127.0.0.1".to_string(),
        };
    }

    if let Ok(v6) = trimmed.parse::<Ipv6Addr>() {
        return format!("[{v6}]");
    }

    let host_part = match trimmed.rsplit_once(':') {
        Some((h, port_str)) => {
            if port_str.parse::<u16>().ok().filter(|&p| p > 0).is_none() {
                return "127.0.0.1".to_string();
            }
            h
        }
        None => trimmed,
    };

    if let Ok(v4) = host_part.parse::<Ipv4Addr>() {
        return v4.to_string();
    }
    if is_valid_hostname(host_part) {
        return host_part.to_string();
    }
    "127.0.0.1".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_auth_and_loopback_helpers_work() {
        assert!(is_loopback_ip(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert!(is_loopback_ip(IpAddr::V6(
            "::ffff:127.0.0.1".parse().unwrap()
        )));
        assert!(!is_loopback_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50))));

        let bearer_ok = vec![(
            "authorization".to_string(),
            "bearer my-token-123".to_string(),
        )];
        assert!(is_control_authorized(&bearer_ok, Some("my-token-123")));
        assert!(!is_control_authorized(&bearer_ok, Some("wrong")));
        assert!(!is_control_authorized(&[], Some("my-token-123")));
        assert!(is_control_authorized(&[], None));
    }

    #[test]
    fn sanitize_pac_host_accepts_valid_hosts_and_rejects_injection() {
        assert_eq!(sanitize_pac_host("127.0.0.1"), "127.0.0.1");
        assert_eq!(sanitize_pac_host("192.168.1.42:19840"), "192.168.1.42");
        assert_eq!(sanitize_pac_host("localhost:19840"), "localhost");
        assert_eq!(
            sanitize_pac_host("cabin-hub.local:19840"),
            "cabin-hub.local"
        );
        assert_eq!(sanitize_pac_host("[::1]:19840"), "[::1]");
        assert_eq!(sanitize_pac_host("[::1]"), "[::1]");
        assert_eq!(sanitize_pac_host("::1"), "[::1]");
        assert_eq!(sanitize_pac_host("[fe80::1]:8080"), "[fe80::1]");

        let malicious = [
            "",
            "   ",
            "evil.com\"; alert(1); //",
            "127.0.0.1:19840\"; alert(1); //",
            "192.168.1.42:19840\"; PROXY attacker.com:8080; //",
            "[::1]\";alert(1)//",
            "[::1]:19840\";alert(1)//",
            "evil.com/path",
            "evil.com\r\nX-Injected: 1",
            "evil.com proxy.attacker.com",
            "192.168.1.1:0",
            "192.168.1.1:99999",
            "192.168.1.1:notaport",
            "[not-an-ipv6]:19840",
            "-leading-dash.local",
            "trailing-dash-.local",
            "double..dot.local",
            ".leading.dot",
            "trailing.dot.",
        ];
        for payload in malicious {
            assert_eq!(
                sanitize_pac_host(payload),
                "127.0.0.1",
                "expected malicious/invalid Host {payload:?} to fall back to 127.0.0.1"
            );
        }

        let too_long = format!("{}.com", "a".repeat(251));
        assert_eq!(sanitize_pac_host(&too_long), "127.0.0.1");
    }

    #[test]
    fn control_host_and_csrf_validators_reject_dns_rebinding_and_cross_site_origins() {
        let loopback_bind: SocketAddr = "127.0.0.1:19840".parse().unwrap();
        let lan_bind: SocketAddr = "192.168.1.42:19840".parse().unwrap();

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
                validate_control_host(&hdrs, loopback_bind, false).is_some(),
                "expected loopback Host {h:?} to be trusted"
            );
        }

        // Untrusted / DNS-rebinding hosts on loopback bind
        for h in [
            "evil.com",
            "evil.com:19840",
            "127.0.0.1.evil.com",
            "192.168.1.42:19840",
            "169.254.169.254",
            "0.0.0.0:19840",
            "localhost:0",
            "",
        ] {
            let hdrs = vec![("Host".to_string(), h.to_string())];
            assert!(
                validate_control_host(&hdrs, loopback_bind, false).is_none(),
                "expected Host {h:?} to be rejected on loopback bind"
            );
        }

        // Missing or duplicate Host rejected
        assert!(validate_control_host(&[], loopback_bind, false).is_none());
        assert!(validate_control_host(
            &[
                ("Host".to_string(), "127.0.0.1:19840".to_string()),
                ("Host".to_string(), "evil.com".to_string()),
            ],
            loopback_bind,
            false
        )
        .is_none());

        // LAN bind allows private IP and .local, still blocks public domains and link-local metadata
        assert!(validate_control_host(
            &[("Host".to_string(), "192.168.1.42:19840".to_string())],
            lan_bind,
            false
        )
        .is_some());
        assert!(validate_control_host(
            &[("Host".to_string(), "cabin-hub.local:19840".to_string())],
            lan_bind,
            false
        )
        .is_some());
        assert!(validate_control_host(
            &[("Host".to_string(), "evil.com:19840".to_string())],
            lan_bind,
            false
        )
        .is_none());
        assert!(validate_control_host(
            &[("Host".to_string(), "169.254.169.254".to_string())],
            lan_bind,
            false
        )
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

    #[test]
    fn scrub_diagnostic_bundle_redacts_proxy_auth_and_control_token() {
        let auth = ProxyAuth::new("cabin", "super-secret-lan-pass-42").unwrap();
        let basic_hdr = auth.basic_auth_header_value();
        let b64_only = basic_hdr.strip_prefix("Basic ").unwrap().to_string();
        let token = "ctrl-bearer-secret-99";

        let mut bundle = skymux_core::DiagnosticBundle {
            schema: "skymux.diagnostics.v1".to_string(),
            version: "0.1.0".to_string(),
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            started_at_unix_ms: 1,
            uptime_secs: 2,
            metrics: skymux_core::PoolMetrics {
                relay_addr: format!("https://cabin:super-secret-lan-pass-42@relay.local/{token}"),
                target_carriers: 1,
                live_carriers: 1,
                healthy_carriers: 1,
                active_streams: 0,
                unanswered_streams: 0,
                total_streams_opened: 0,
                pages_opened: 0,
                blackhole_evictions: 0,
                hedged_failovers: 0,
                edge_requests: 0,
                edge_cache_hits: 0,
                zstd_raw_bytes: 0,
                zstd_wire_bytes: 0,
                bytes_tx: 0,
                bytes_rx: 0,
                avg_rtt_ms: 0.0,
                optimistic_open: true,
                priority_scheduling: true,
                blackhole_watchdog: true,
                last_failure: None,
                carriers: vec![],
                radio_nudges: 0,
                extra_network: Default::default(),
            },
            ab_probes: vec![skymux_core::AbProbeRun {
                ts_unix_ms: 1,
                target_url: format!("http://example.com/?t={token}&p=super-secret-lan-pass-42"),
                rounds: 1,
                baseline_direct: skymux_core::AbProbeModeStats {
                    ok: 0,
                    total: 1,
                    samples_ms: vec![],
                    p50_ms: 0.0,
                    p95_ms: 0.0,
                    bytes: 0,
                    last_error: Some(format!("hdr {basic_hdr}")),
                },
                skymux_socks_e2e: skymux_core::AbProbeModeStats {
                    ok: 0,
                    total: 1,
                    samples_ms: vec![],
                    p50_ms: 0.0,
                    p95_ms: 0.0,
                    bytes: 0,
                    last_error: Some(format!("raw {b64_only} and cabin:super-secret-lan-pass-42")),
                },
                skymux_edge_1rtt: None,
                socks_vs_direct_speedup: None,
                edge_vs_direct_speedup: None,
            }],
            events: vec![skymux_core::DiagnosticEvent {
                ts_unix_ms: 1,
                kind: "test".to_string(),
                carrier_id: None,
                detail: format!(
                    "leaked pass=super-secret-lan-pass-42 auth={basic_hdr} tok={token}"
                ),
            }],
        };

        scrub_diagnostic_bundle(&mut bundle, Some(&auth), Some(token));
        let json = serde_json::to_string(&bundle).unwrap();
        assert!(!json.contains("super-secret-lan-pass-42"));
        assert!(!json.contains(&b64_only));
        assert!(!json.contains(token));
        assert!(json.contains("<redacted-proxy-auth>"));
        assert!(json.contains("<redacted-secret>"));
        assert!(json.contains("<redacted-token>"));
        // Valid JSON preserved
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["schema"], "skymux.diagnostics.v1");
    }
}
