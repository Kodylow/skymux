use anyhow::{anyhow, Result};
use base64::engine::general_purpose::{STANDARD as B64_STANDARD, URL_SAFE_NO_PAD as B64_URL};
use base64::Engine as _;
use ring::rand::{SecureRandom, SystemRandom};
use skymux_proto::security::constant_time_eq;
use zeroize::Zeroize;

/// Username/password credentials protecting SOCKS5 (RFC 1929), HTTP CONNECT (`Proxy-Authorization: Basic`),
/// and 1-RTT Edge proxy listeners. Required whenever any proxy listener binds to a non-loopback address.
#[derive(Clone, PartialEq, Eq)]
pub struct ProxyAuth {
    pub username: String,
    pub password: String,
}

impl std::fmt::Debug for ProxyAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyAuth")
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .finish()
    }
}

impl Drop for ProxyAuth {
    fn drop(&mut self) {
        self.password.zeroize();
    }
}

impl ProxyAuth {
    /// Construct and validate proxy credentials.
    ///
    /// Both username and password must be 1..=255 bytes (RFC 1929 length limit) and free of
    /// ASCII control characters. Username must not contain `:` (HTTP Basic separator).
    pub fn new(username: impl Into<String>, password: impl Into<String>) -> Result<Self> {
        let auth = Self {
            username: username.into(),
            password: password.into(),
        };
        auth.validate()?;
        Ok(auth)
    }

    /// Parse a `username:password` credential string.
    pub fn parse_colon_pair(raw: &str) -> Result<Self> {
        let trimmed = raw.trim_end_matches(['\r', '\n']);
        let (user, pass) = trimmed
            .split_once(':')
            .ok_or_else(|| anyhow!("proxy auth must be formatted as username:password"))?;
        Self::new(user, pass)
    }

    /// Generate a high-entropy per-session credential (192 bits of OS CSPRNG randomness).
    pub fn generate_session() -> Result<Self> {
        let rng = SystemRandom::new();
        let mut bytes = [0u8; 24];
        rng.fill(&mut bytes)
            .map_err(|_| anyhow!("OS CSPRNG failed generating session proxy password"))?;
        let password = B64_URL.encode(bytes);
        bytes.zeroize();
        Self::new("skymux", password)
    }

    /// Validate credential invariants (RFC 1929 & HTTP Basic compatibility).
    pub fn validate(&self) -> Result<()> {
        if self.username.is_empty() || self.username.len() > 255 {
            return Err(anyhow!(
                "proxy auth username must be between 1 and 255 bytes"
            ));
        }
        if self.username.contains(':') {
            return Err(anyhow!("proxy auth username must not contain ':'"));
        }
        if self.username.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(anyhow!(
                "proxy auth username must not contain control characters"
            ));
        }
        if self.password.is_empty() || self.password.len() > 255 {
            return Err(anyhow!(
                "proxy auth password must be between 1 and 255 bytes"
            ));
        }
        if self.password.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(anyhow!(
                "proxy auth password must not contain control characters"
            ));
        }
        Ok(())
    }

    /// Constant-time check against raw username and password bytes.
    pub fn verify_bytes(&self, username: &[u8], password: &[u8]) -> bool {
        let user_ok = constant_time_eq(username, self.username.as_bytes());
        let pass_ok = constant_time_eq(password, self.password.as_bytes());
        user_ok & pass_ok
    }

    /// Verify HTTP `Proxy-Authorization: Basic <base64(user:pass)>` from raw header lines.
    /// Rejects missing, malformed, non-Basic, or duplicate `Proxy-Authorization` headers.
    pub fn verify_http_proxy_authorization(&self, raw_headers: &[String]) -> bool {
        let mut found: Option<&str> = None;
        for line in raw_headers {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("proxy-authorization") {
                    if found.is_some() {
                        // Reject duplicate Proxy-Authorization headers to avoid smuggling ambiguity.
                        return false;
                    }
                    found = Some(v.trim());
                }
            }
        }
        let Some(val) = found else {
            return false;
        };
        let Some((scheme, encoded)) = val.split_once(|c: char| c.is_ascii_whitespace()) else {
            return false;
        };
        if !scheme.eq_ignore_ascii_case("basic") {
            return false;
        }
        let encoded = encoded.trim();
        if encoded.is_empty() || encoded.len() > 1024 {
            return false;
        }
        let Ok(mut decoded) = B64_STANDARD.decode(encoded.as_bytes()) else {
            return false;
        };
        let valid = match decoded.iter().position(|&b| b == b':') {
            Some(idx) => self.verify_bytes(&decoded[..idx], &decoded[idx + 1..]),
            None => false,
        };
        decoded.zeroize();
        valid
    }

    /// Encode an HTTP `Basic <base64>` header value for internal loopback probes.
    pub(crate) fn basic_auth_header_value(&self) -> String {
        let mut raw = format!("{}:{}", self.username, self.password);
        let encoded = B64_STANDARD.encode(raw.as_bytes());
        raw.zeroize();
        format!("Basic {encoded}")
    }
}
