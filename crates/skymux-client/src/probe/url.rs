use crate::config::{DEFAULT_PROBE_URL, MAX_PROBE_ROUNDS};
use crate::probe::error::{remaining_timeout, ProbeError};
use skymux_net::EgressPolicy;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedProbeUrl {
    pub https: bool,
    pub host: String,
    pub port: u16,
    pub path: String,
}

impl ParsedProbeUrl {
    pub fn host_header(&self) -> String {
        let host_fmt = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == default_port(self.https) {
            host_fmt
        } else {
            format!("{host_fmt}:{}", self.port)
        }
    }

    pub fn scheme(&self) -> &'static str {
        if self.https {
            "https"
        } else {
            "http"
        }
    }

    pub fn canonical_url(&self) -> String {
        format!("{}://{}{}", self.scheme(), self.host_header(), self.path)
    }

    pub fn resolve_redirect(&self, location: &str) -> std::result::Result<Self, ProbeError> {
        let loc = location.trim();
        if loc.is_empty() {
            return Err(ProbeError::BadRequest(
                "empty redirect Location header".to_string(),
            ));
        }
        if loc.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return Err(ProbeError::BadRequest(
                "invalid control or whitespace character in redirect Location".to_string(),
            ));
        }
        if split_scheme(loc).is_some() {
            let next = parse_probe_url(loc)?;
            if self.https && !next.https {
                return Err(ProbeError::Blocked(
                    "redirect from https to http blocked by probe policy".to_string(),
                ));
            }
            return Ok(next);
        }
        if let Some(rest) = loc.strip_prefix("//") {
            return parse_probe_url(&format!("{}://{rest}", self.scheme()));
        }
        if loc.contains("://") {
            return Err(ProbeError::Blocked(
                "redirect to unsupported URL scheme blocked by probe policy".to_string(),
            ));
        }
        let loc_no_frag = loc.split('#').next().unwrap_or(loc);
        let new_path = if loc_no_frag.starts_with('/') {
            loc_no_frag.to_string()
        } else {
            let base_path = self.path.split('?').next().unwrap_or("/");
            let dir = match base_path.rfind('/') {
                Some(idx) => &base_path[..=idx],
                None => "/",
            };
            format!("{dir}{loc_no_frag}")
        };
        Ok(Self {
            https: self.https,
            host: self.host.clone(),
            port: self.port,
            path: new_path,
        })
    }
}

fn default_port(https: bool) -> u16 {
    if https {
        443
    } else {
        80
    }
}

/// Split an `http://` or `https://` URL into whether it is https and what follows.
fn split_scheme(url: &str) -> Option<(bool, &str)> {
    let (scheme, rest) = url.split_once("://")?;
    if scheme.eq_ignore_ascii_case("https") {
        Some((true, rest))
    } else if scheme.eq_ignore_ascii_case("http") {
        Some((false, rest))
    } else {
        None
    }
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(input: &str) -> std::result::Result<String, ProbeError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'%' {
            if i + 2 >= bytes.len() {
                return Err(ProbeError::BadRequest(
                    "invalid percent-encoding in query parameter".to_string(),
                ));
            }
            let hi = hex_val(bytes[i + 1]).ok_or_else(|| {
                ProbeError::BadRequest("invalid percent-encoding in query parameter".to_string())
            })?;
            let lo = hex_val(bytes[i + 2]).ok_or_else(|| {
                ProbeError::BadRequest("invalid percent-encoding in query parameter".to_string())
            })?;
            let decoded = (hi << 4) | lo;
            if decoded < 0x20 || decoded == 0x7f {
                return Err(ProbeError::BadRequest(
                    "control character not allowed in query parameter".to_string(),
                ));
            }
            out.push(decoded);
            i += 3;
        } else {
            if b < 0x20 || b == 0x7f {
                return Err(ProbeError::BadRequest(
                    "control character not allowed in query parameter".to_string(),
                ));
            }
            out.push(b);
            i += 1;
        }
    }
    String::from_utf8(out)
        .map_err(|_| ProbeError::BadRequest("invalid UTF-8 in query parameter".to_string()))
}

pub fn parse_probe_url(url: &str) -> std::result::Result<ParsedProbeUrl, ProbeError> {
    if url.is_empty() || url.len() > 2048 {
        return Err(ProbeError::BadRequest(
            "probe url must be between 1 and 2048 bytes".to_string(),
        ));
    }
    if url.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(ProbeError::BadRequest(
            "probe url must not contain whitespace or control characters".to_string(),
        ));
    }
    let no_frag = url.split('#').next().unwrap_or(url);
    let (https, rest) = split_scheme(no_frag).ok_or_else(|| {
        ProbeError::BadRequest("probe url must start with https:// or http://".to_string())
    })?;
    let split_idx = rest.find(['/', '?']);
    let (authority, path) = match split_idx {
        Some(idx) => {
            let auth = &rest[..idx];
            let tail = &rest[idx..];
            let p = if tail.starts_with('/') {
                tail.to_string()
            } else {
                format!("/{tail}")
            };
            (auth, p)
        }
        None => (rest, "/".to_string()),
    };

    if authority.is_empty() {
        return Err(ProbeError::BadRequest("probe url missing host".to_string()));
    }
    if authority.contains('@') {
        return Err(ProbeError::BadRequest(
            "probe url must not contain userinfo".to_string(),
        ));
    }

    let (host, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let end = after_bracket
            .find(']')
            .ok_or_else(|| ProbeError::BadRequest("unclosed IPv6 bracket in probe url".into()))?;
        let raw_v6 = &after_bracket[..end];
        let v6: Ipv6Addr = raw_v6
            .parse()
            .map_err(|_| ProbeError::BadRequest("invalid IPv6 address in probe url".into()))?;
        let rem = &after_bracket[end + 1..];
        let port = if rem.is_empty() {
            default_port(https)
        } else if let Some(port_str) = rem.strip_prefix(':') {
            let p = port_str
                .parse::<u16>()
                .map_err(|_| ProbeError::BadRequest("invalid port in probe url".into()))?;
            if p == 0 {
                return Err(ProbeError::BadRequest(
                    "port 0 is not allowed in probe url".into(),
                ));
            }
            p
        } else {
            return Err(ProbeError::BadRequest(
                "invalid authority after IPv6 address".into(),
            ));
        };
        (v6.to_string(), port)
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        if h.contains(':') {
            return Err(ProbeError::BadRequest(
                "IPv6 addresses in probe url must be enclosed in brackets".into(),
            ));
        }
        let p = p_str
            .parse::<u16>()
            .map_err(|_| ProbeError::BadRequest("invalid port in probe url".into()))?;
        if p == 0 {
            return Err(ProbeError::BadRequest(
                "port 0 is not allowed in probe url".into(),
            ));
        }
        (h.to_string(), p)
    } else {
        (authority.to_string(), default_port(https))
    };

    if host.is_empty()
        || host
            .bytes()
            .any(|b| matches!(b, b'\\' | b'/' | b'?' | b'#' | b'@' | b'[' | b']'))
    {
        return Err(ProbeError::BadRequest(
            "invalid host in probe url".to_string(),
        ));
    }

    Ok(ParsedProbeUrl {
        https,
        host,
        port,
        path,
    })
}

pub(crate) fn parse_probe_query(
    query: Option<&str>,
) -> std::result::Result<(String, usize), ProbeError> {
    let mut target_url = DEFAULT_PROBE_URL.to_string();
    let mut rounds = 3usize;
    if let Some(q) = query {
        for pair in q.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = pair.split_once('=').ok_or_else(|| {
                ProbeError::BadRequest("malformed query parameter in probe request".to_string())
            })?;
            match k {
                "url" => {
                    if v.is_empty() {
                        return Err(ProbeError::BadRequest(
                            "url query parameter must not be empty".to_string(),
                        ));
                    }
                    target_url = percent_decode(v)?;
                }
                "rounds" => {
                    rounds = v.parse::<usize>().map_err(|_| {
                        ProbeError::BadRequest("rounds must be a positive integer".to_string())
                    })?;
                    if rounds == 0 || rounds > MAX_PROBE_ROUNDS {
                        return Err(ProbeError::BadRequest(format!(
                            "rounds must be between 1 and {MAX_PROBE_ROUNDS}"
                        )));
                    }
                }
                _ => {
                    return Err(ProbeError::BadRequest(format!(
                        "unsupported probe query parameter: {k}"
                    )));
                }
            }
        }
    }
    Ok((target_url, rounds))
}

pub async fn resolve_and_validate_probe_target(
    parsed: &ParsedProbeUrl,
    policy: &EgressPolicy,
) -> std::result::Result<Vec<SocketAddr>, ProbeError> {
    resolve_and_validate_probe_target_with_deadline(
        parsed,
        policy,
        Instant::now() + Duration::from_secs(5),
    )
    .await
}

/// Validate every resolved address for a diagnostic probe target against `policy`.
///
/// Rejects empty DNS responses with [`ProbeError::Internal`] and rejects any list
/// containing even a single loopback, metadata, private, or disallowed-port address
/// with [`ProbeError::Blocked`].
pub fn validate_egress_addrs(
    policy: &EgressPolicy,
    addrs: &[SocketAddr],
) -> std::result::Result<(), ProbeError> {
    if addrs.is_empty() {
        return Err(ProbeError::Internal(
            "DNS lookup returned no addresses".to_string(),
        ));
    }
    for addr in addrs {
        policy
            .check_addr(*addr)
            .map_err(|e| ProbeError::Blocked(e.to_string()))?;
    }
    Ok(())
}

pub(crate) async fn resolve_and_validate_probe_target_with_resolver<F, Fut>(
    parsed: &ParsedProbeUrl,
    policy: &EgressPolicy,
    deadline: Instant,
    resolver: F,
) -> std::result::Result<Vec<SocketAddr>, ProbeError>
where
    F: FnOnce(String, u16) -> Fut,
    Fut: std::future::Future<Output = std::io::Result<Vec<SocketAddr>>>,
{
    if let Ok(ip) = parsed.host.parse::<IpAddr>() {
        let addr = SocketAddr::new(ip, parsed.port);
        validate_egress_addrs(policy, &[addr])?;
        return Ok(vec![addr]);
    }

    let lower = parsed.host.to_ascii_lowercase();
    if !policy.allow_loopback && (lower == "localhost" || lower.ends_with(".localhost")) {
        return Err(ProbeError::Blocked(format!(
            "loopback destination {} blocked by egress policy",
            parsed.host
        )));
    }

    let wait = remaining_timeout(deadline, Duration::from_secs(5))?;
    let addrs = tokio::time::timeout(wait, resolver(parsed.host.clone(), parsed.port))
        .await
        .map_err(|_| ProbeError::Timeout(format!("DNS lookup timed out for {}", parsed.host)))?
        .map_err(|e| ProbeError::Internal(format!("DNS lookup failed for {}: {e}", parsed.host)))?;

    validate_egress_addrs(policy, &addrs)?;
    Ok(addrs)
}

pub async fn resolve_and_validate_probe_target_with_deadline(
    parsed: &ParsedProbeUrl,
    policy: &EgressPolicy,
    deadline: Instant,
) -> std::result::Result<Vec<SocketAddr>, ProbeError> {
    resolve_and_validate_probe_target_with_resolver(
        parsed,
        policy,
        deadline,
        |host, port| async move {
            tokio::net::lookup_host((host.as_str(), port))
                .await
                .map(Iterator::collect)
        },
    )
    .await
}

/// The probe URL with its host replaced by an address that has already been checked.
pub fn build_pinned_edge_url(target_addr: SocketAddr, url: &ParsedProbeUrl) -> String {
    ParsedProbeUrl {
        host: target_addr.ip().to_string(),
        port: target_addr.port(),
        ..url.clone()
    }
    .canonical_url()
}
