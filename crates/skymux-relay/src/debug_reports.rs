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

pub(crate) fn scrub_debug_json(val: &mut serde_json::Value) {
    match val {
        serde_json::Value::String(s) => {
            if s.to_ascii_lowercase().contains("bearer ") {
                *s = "[REDACTED-BEARER]".to_string();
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
        assert_eq!(payload["note"], "[REDACTED-BEARER]");

        let id = store.submit(peer, payload).await.expect("first submit");
        assert!(id.starts_with("BUG-"));
        let latest = store.latest().await.expect("latest report");
        assert_eq!(latest.report_id, id);
        assert_eq!(latest.payload["app_version"], "0.6.3");
        assert_eq!(store.list().await.len(), 1);
    }
}
