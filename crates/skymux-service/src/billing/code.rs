//! Pass codes: their shape, and the hash that stands for one everywhere else.

use ring::digest::{digest, SHA256};

/// `SKYMUX` plus 128 bits of hex: the only shape the website and apps generate.
const CODE_HEX_DIGITS: usize = 32;

fn normalize_code(raw_code: &str) -> String {
    raw_code
        .trim()
        .to_ascii_uppercase()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect()
}

/// Deterministic SHA-256 hash of a Mullvad-style anonymous account code.
pub fn hash_anon_code(raw_code: &str) -> String {
    let input = format!("skymux-anon-v1:{}", normalize_code(raw_code));
    let d = digest(&SHA256, input.as_bytes());
    d.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// Checks that a code is a full 128-bit `SKYMUX-...` code, so nobody can pay for a mistyped code
/// or for a short one that a stranger could guess.
pub fn is_valid_anon_code_format(raw_code: &str) -> bool {
    let trimmed = raw_code.trim();
    if trimmed.len() > 64
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return false;
    }
    let normalized = normalize_code(trimmed);
    let Some(hex) = normalized.strip_prefix("SKYMUX") else {
        return false;
    };
    let distinct = hex.bytes().collect::<std::collections::HashSet<_>>().len();
    hex.len() == CODE_HEX_DIGITS && hex.bytes().all(|b| b.is_ascii_hexdigit()) && distinct >= 4
}

pub(crate) fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}
