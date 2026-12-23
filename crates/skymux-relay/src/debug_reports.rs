use skymux_proto::security::PerIpRateLimiter;
use std::collections::VecDeque;
use std::net::IpAddr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

const DEBUG_REPORT_MAX_STORED: usize = 50;
const DEBUG_REPORT_RATE_WINDOW_SECS: u64 = 60;
const DEBUG_REPORT_MAX_PER_IP_PER_WINDOW: usize = 12;
const DEBUG_REPORT_MAX_TRACKED_IPS: usize = 1024;

#[derive(Debug, Clone)]
pub(crate) struct StoredDebugReport {
    pub(crate) report_id: String,
    pub(crate) received_unix_secs: u64,
    pub(crate) payload: serde_json::Value,
}

impl StoredDebugReport {
    pub(crate) fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "report_id": self.report_id,
            "received_unix_secs": self.received_unix_secs,
            "payload": self.payload,
        })
    }
}

pub(crate) struct DebugReportStore {
    rng: ring::rand::SystemRandom,
    rate_limiter: PerIpRateLimiter,
    reports: Mutex<VecDeque<StoredDebugReport>>,
}

impl DebugReportStore {
    pub(crate) fn new() -> Self {
        Self {
            rng: ring::rand::SystemRandom::new(),
            rate_limiter: PerIpRateLimiter::new(
                DEBUG_REPORT_MAX_PER_IP_PER_WINDOW,
                Duration::from_secs(DEBUG_REPORT_RATE_WINDOW_SECS),
                DEBUG_REPORT_MAX_TRACKED_IPS,
            ),
            reports: Mutex::new(VecDeque::new()),
        }
    }

    fn random_report_id(&self) -> String {
        use ring::rand::SecureRandom;
        let mut buf = [0u8; 2];
        if self.rng.fill(&mut buf).is_ok() {
            format!("BUG-{:02X}{:02X}", buf[0], buf[1])
        } else {
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.subsec_millis())
                .unwrap_or(0);
            format!("BUG-{:04X}", ts & 0xFFFF)
        }
    }

    pub(crate) async fn submit(
        &self,
        peer_ip: IpAddr,
        payload: serde_json::Value,
    ) -> Option<String> {
        if self.rate_limiter.check_and_record(peer_ip).is_err() {
            return None;
        }

        let report_id = self.random_report_id();
        let received_unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let mut reports = self.reports.lock().await;
        while reports.len() >= DEBUG_REPORT_MAX_STORED {
            reports.pop_back();
        }
        reports.push_front(StoredDebugReport {
            report_id: report_id.clone(),
            received_unix_secs,
            payload,
        });
        Some(report_id)
    }

    pub(crate) async fn list(&self) -> Vec<StoredDebugReport> {
        let reports = self.reports.lock().await;
        reports.iter().cloned().collect()
    }

    pub(crate) async fn latest(&self) -> Option<StoredDebugReport> {
        let reports = self.reports.lock().await;
        reports.front().cloned()
    }
}

/// Whether a string carries a credential: a bearer header, a device token, a PEM private key
/// or a paid pass code. The app redacts these before sending; this catches older app versions
/// and anything it missed.
fn contains_secret(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    ["bearer ", "skd1.", "private key-----"]
        .iter()
        .any(|marker| lower.contains(marker))
        || lower.split("skymux-").skip(1).any(starts_with_code_group)
}

/// Pass codes are `SKYMUX-` followed by groups of four hex digits. Requiring a whole group
/// keeps ordinary names such as `skymux-relay` readable.
fn starts_with_code_group(rest: &str) -> bool {
    let bytes = rest.as_bytes();
    bytes.len() > 4 && bytes[..4].iter().all(u8::is_ascii_hexdigit) && bytes[4] == b'-'
}

const LOG_LABEL_MAX_CHARS: usize = 32;

/// Reduce a report field to something safe to log. Reports are unauthenticated input, so a
/// raw value could forge log lines or send escape codes to the operator's terminal.
pub(crate) fn log_label(value: Option<&serde_json::Value>) -> String {
    let label: String = value
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'))
        .take(LOG_LABEL_MAX_CHARS)
        .collect();
    if label.is_empty() {
        "unknown".to_string()
    } else {
        label
    }
}

pub(crate) fn scrub_debug_json(val: &mut serde_json::Value) {
    match val {
        serde_json::Value::String(s) => {
            if contains_secret(s) {
                *s = "[REDACTED-SECRET]".to_string();
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr.iter_mut() {
                scrub_debug_json(item);
            }
        }
        serde_json::Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                let kl = k.to_ascii_lowercase();
                if kl.contains("token")
                    || kl.contains("secret")
                    || kl.contains("password")
                    || kl.contains("authorization")
                    || kl.contains("private_key")
                {
                    *v = serde_json::Value::String("[REDACTED]".to_string());
                } else {
                    scrub_debug_json(v);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn debug_report_store_scrubs_secrets_and_stores_latest() {
        let store = DebugReportStore::new();
        let peer: IpAddr = "127.0.0.1".parse().unwrap();
        let mut payload = serde_json::json!({
            "app_version": "0.6.3",
            "mode": "direct",
            "auth_token": "should-never-survive",
            "note": "Authorization: Bearer supersecret123456"
        });
        scrub_debug_json(&mut payload);
        assert_eq!(payload["auth_token"], "[REDACTED]");
        assert_eq!(payload["note"], "[REDACTED-SECRET]");

        let id = store.submit(peer, payload).await.expect("first submit");
        assert!(id.starts_with("BUG-"));
        let latest = store.latest().await.expect("latest report");
        assert_eq!(latest.report_id, id);
        assert_eq!(latest.payload["app_version"], "0.6.3");
        assert_eq!(store.list().await.len(), 1);
    }

    #[test]
    fn scrubber_catches_every_credential_the_apps_hold() {
        let mut payload = serde_json::json!({
            "app_logs": [
                "claimed skd1.0011223344556677.aabb",
                "pass SKYMUX-ABCD-1234-ABCD-1234",
                "-----BEGIN EC PRIVATE KEY-----",
                "skymux-relay: carrier 3 evicted"
            ]
        });
        scrub_debug_json(&mut payload);
        let logs = payload["app_logs"].as_array().unwrap();
        assert!(logs[..3].iter().all(|l| l == "[REDACTED-SECRET]"));
        assert_eq!(logs[3], "skymux-relay: carrier 3 evicted");
    }

    #[test]
    fn log_labels_cannot_forge_log_lines() {
        let evil = serde_json::json!("0.6.7\n\u{1b}[2J ERROR fake");
        assert_eq!(log_label(Some(&evil)), "0.6.72JERRORfake");
        assert_eq!(
            log_label(Some(&serde_json::json!("x".repeat(500)))).len(),
            32
        );
        assert_eq!(log_label(None), "unknown");
    }
}
