//! JSON that devices and relays exchange over HTTPS before a tunnel opens.
//!
//! The Android, iPhone and Mac apps read the same fields by name, so rename one only together with
//! `BoostSetup.kt`, `ExpressActivity.kt`, `SkyMuxPairing.swift`, `SkyMuxExpress.swift` and
//! `BoostService.swift`.

use base64::prelude::{Engine, BASE64_URL_SAFE_NO_PAD as URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use std::fmt;

pub const HEALTH_PATH: &str = "/health";
pub const ISSUE_CODE_PATH: &str = "/pair/issue";
pub const CLAIM_CODE_PATH: &str = "/pair/claim";
/// Where tunnels open, unless a relay names another path.
pub const TUNNEL_PATH: &str = "/mux";
/// A header in the relay's answer when a tunnel opens: it has a sealed service for Express pages.
/// See [`crate::express::SEALED_HOST`].
pub const SEALED_HEADER: &str = "skymux-sealed-express";
/// A header in the same answer, and in a refusal: the relay got the first bytes of the tunnel from
/// [`tunnel_authorization`]. Without it the device opens another tunnel and sends none.
pub const EARLY_HEADER: &str = "skymux-early";
/// A header in the same answer, for paired devices: the addresses of relays that accept the same
/// token, separated by commas. A device may use whichever is nearest.
pub const SISTERS_HEADER: &str = "skymux-sisters";
/// A header in the same answer: every port this relay can be reached on, separated by commas. Some
/// networks block or break one of them.
pub const PORTS_HEADER: &str = "skymux-ports";
/// A header in the request for a tunnel that says it comes from a sister relay, not from a device.
/// Its value is the address of that sister, or empty if it does not know it.
pub const FROM_SISTER_HEADER: &str = "skymux-from-sister";
/// [`Health::service`] of every relay.
pub const RELAY_SERVICE: &str = "skymux-ws-relay";

/// The `Authorization` header that opens a tunnel, with the tunnel's first bytes, which so arrive a
/// round trip sooner. They name websites, and logs of web servers leave this header out.
pub fn tunnel_authorization(token: &str, early: &[u8]) -> String {
    if early.is_empty() {
        return format!("Bearer {token}");
    }
    format!("Bearer {token} {}", URL_SAFE_NO_PAD.encode(early))
}

/// The token in an `Authorization` header, and the first bytes of the tunnel. They only mean
/// something once the token has been checked.
pub fn parse_tunnel_authorization(header: &str) -> Option<(&str, Vec<u8>)> {
    let (scheme, rest) = header.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let (token, early) = rest.trim().split_once(' ').unwrap_or((rest.trim(), ""));
    Some((token, URL_SAFE_NO_PAD.decode(early).ok()?))
}

/// Answer to `GET /health`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Health {
    pub ok: bool,
    pub service: String,
    /// The relay can't read any website traffic.
    pub zero_knowledge: bool,
    /// The relay, or a sealed service behind it, loads Express pages.
    pub express_pages: bool,
}

/// Answer to `POST /pair/issue`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssuedCode {
    /// Six digits, written as `482-917`.
    pub code: String,
    pub expires_in_secs: u64,
}

/// Body of `POST /pair/claim`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimCode {
    /// With or without the hyphen.
    pub code: String,
}

/// Answer to a claim that worked.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedDevice {
    pub ok: bool,
    /// Names this device when the operator wants to revoke it. Not a secret.
    pub device_id: String,
    pub auth_token: String,
    pub ws_path: String,
}

impl fmt::Debug for PairedDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairedDevice")
            .field("device_id", &self.device_id)
            .field("auth_token", &"[hidden]")
            .field("ws_path", &self.ws_path)
            .finish_non_exhaustive()
    }
}

/// Answer to a claim with a code that doesn't work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimRefused {
    pub ok: bool,
    /// [`Self::reason`] in words, for people.
    pub error: String,
    pub reason: ClaimError,
}

/// Why a code was not accepted. Telling these apart gives a guesser nothing: a finished code
/// never works again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimError {
    Unknown,
    Expired,
    Used,
    Cancelled,
}

impl fmt::Display for ClaimError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unknown => "This relay has no such pairing code; check the digits and the relay",
            Self::Expired => "This pairing code has expired; get a new one",
            Self::Used => "This pairing code was already used; get a new one",
            Self::Cancelled => "This pairing code was cancelled; get a new one",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tunnels_first_bytes_travel_with_its_token() {
        for early in [&b""[..], b"SKM5 \xff\x00"] {
            let header = tunnel_authorization("a-token", early);
            let (token, got) = parse_tunnel_authorization(&header).unwrap();
            assert_eq!((token, &got[..]), ("a-token", early));
        }
        assert_eq!(parse_tunnel_authorization("Basic abc"), None);
        assert_eq!(parse_tunnel_authorization("Bearer abc not*base64"), None);
    }

    #[test]
    fn the_apps_find_the_fields_they_read() {
        let json = |v: serde_json::Result<String>| v.unwrap();
        let health = Health {
            ok: true,
            service: RELAY_SERVICE.into(),
            zero_knowledge: true,
            express_pages: false,
        };
        assert_eq!(
            json(serde_json::to_string(&health)),
            r#"{"ok":true,"service":"skymux-ws-relay","zero_knowledge":true,"express_pages":false}"#
        );
        let paired = PairedDevice {
            ok: true,
            device_id: "d1".into(),
            auth_token: "secret".into(),
            ws_path: TUNNEL_PATH.into(),
        };
        assert_eq!(
            json(serde_json::to_string(&paired)),
            r#"{"ok":true,"device_id":"d1","auth_token":"secret","ws_path":"/mux"}"#
        );
        assert!(!format!("{paired:?}").contains("secret"));
        let refused = ClaimRefused {
            ok: false,
            error: ClaimError::Used.to_string(),
            reason: ClaimError::Used,
        };
        assert_eq!(
            json(serde_json::to_string(&refused)),
            r#"{"ok":false,"error":"This pairing code was already used; get a new one","reason":"used"}"#
        );
    }
}
