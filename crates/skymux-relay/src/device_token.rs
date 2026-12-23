//! Per-device credentials handed out by `/pair/claim`.
//!
//! A paired device receives `skd1.<device id>.<mac>` instead of the operator token. The MAC is
//! HMAC-SHA256 over the device id, keyed by the operator token, so the relay stays stateless:
//! tokens survive a restart, and rotating the operator token invalidates all of them.
//!
//! A device token opens carriers and nothing else. It cannot mint pairing codes or read bug
//! reports, and one lost device can be shut out through [`REVOKED_DEVICES_ENV`].

use anyhow::{anyhow, Result};
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use skymux_net::constant_time_eq;
use std::collections::HashSet;

/// Comma-separated device ids that may no longer connect.
pub(crate) const REVOKED_DEVICES_ENV: &str = "SKYMUX_REVOKED_DEVICES";

const PREFIX: &str = "skd1.";
const MAC_CONTEXT: &[u8] = b"skymux-device-token-v1:";
const DEVICE_ID_BYTES: usize = 8;

pub(crate) struct DeviceTokens {
    key: hmac::Key,
    rng: SystemRandom,
    revoked: HashSet<String>,
}

impl DeviceTokens {
    pub(crate) fn new(operator_token: &str, revoked_csv: &str) -> Self {
        Self {
            key: hmac::Key::new(hmac::HMAC_SHA256, operator_token.as_bytes()),
            rng: SystemRandom::new(),
            revoked: revoked_csv
                .split(',')
                .map(|id| id.trim().to_ascii_lowercase())
                .filter(|id| !id.is_empty())
                .collect(),
        }
    }

    pub(crate) fn from_env(operator_token: &str) -> Self {
        let revoked = std::env::var(REVOKED_DEVICES_ENV).unwrap_or_default();
        Self::new(operator_token, &revoked)
    }

    /// Mint a token for a newly paired device. Returns `(device_id, token)`.
    pub(crate) fn issue(&self) -> Result<(String, String)> {
        let mut raw = [0u8; DEVICE_ID_BYTES];
        self.rng
            .fill(&mut raw)
            .map_err(|_| anyhow!("CSPRNG failed while generating device id"))?;
        let device_id = to_hex(&raw);
        let token = format!("{PREFIX}{device_id}.{}", self.mac_hex(&device_id));
        Ok((device_id, token))
    }

    /// The device that `token` belongs to, if it was issued under the current operator token and has
    /// not been revoked.
    pub(crate) fn device_id<'a>(&self, token: &'a str) -> Option<&'a str> {
        let (device_id, mac) = token.strip_prefix(PREFIX)?.split_once('.')?;
        let is_valid = constant_time_eq(mac.as_bytes(), self.mac_hex(device_id).as_bytes())
            && !self.revoked.contains(device_id);
        is_valid.then_some(device_id)
    }

    fn mac_hex(&self, device_id: &str) -> String {
        let mut ctx = hmac::Context::with_key(&self.key);
        ctx.update(MAC_CONTEXT);
        ctx.update(device_id.as_bytes());
        to_hex(ctx.sign().as_ref())
    }
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const OPERATOR: &str = "9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e";

    #[test]
    fn issued_tokens_validate_across_restarts_and_die_with_the_operator_token() {
        let (_, token) = DeviceTokens::new(OPERATOR, "").issue().unwrap();
        assert!(DeviceTokens::new(OPERATOR, "").device_id(&token).is_some());
        assert!(!DeviceTokens::new("another-operator-token-0123456789", "")
            .device_id(&token)
            .is_some());
        assert!(!token.contains(OPERATOR));
    }

    #[test]
    fn forged_and_malformed_tokens_are_rejected() {
        let tokens = DeviceTokens::new(OPERATOR, "");
        let (id, token) = tokens.issue().unwrap();
        let mac = token.rsplit('.').next().unwrap();
        for bad in [
            String::new(),
            OPERATOR.to_string(),
            "skd1.".to_string(),
            format!("skd1.{id}"),
            format!("skd1.{id}."),
            format!("skd1.{id}.{}", &mac[..63]),
            format!("skd1.0000000000000000.{mac}"),
            format!("{token}0"),
        ] {
            assert!(!tokens.device_id(&bad).is_some(), "accepted {bad:?}");
        }
    }

    #[test]
    fn revoking_one_device_leaves_the_others_working() {
        let tokens = DeviceTokens::new(OPERATOR, "");
        let (lost_id, lost) = tokens.issue().unwrap();
        let (_, kept) = tokens.issue().unwrap();
        let after = DeviceTokens::new(OPERATOR, &format!(" {} ,", lost_id.to_uppercase()));
        assert!(!after.device_id(&lost).is_some());
        assert!(after.device_id(&kept).is_some());
    }
}
