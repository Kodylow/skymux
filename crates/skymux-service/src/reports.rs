//! Problem reports people send from the apps.
//!
//! With a database, reports survive a restart. Without one they are held in memory. Either way
//! they are deleted after [`MAX_AGE_SECS`], and only the newest [`MAX_STORED`] are kept. The
//! privacy policy states both limits, so change them together. The sender's address is used for
//! rate limiting and never stored.

use crate::clock::now_unix_secs;
use crate::db::{with_timeout, Database, SharedClient};
use anyhow::Result;
use ring::digest::{digest, SHA256};
use serde_json::json;
use skymux_net::PerIpRateLimiter;
use skymux_relay::{HttpRequest, HttpResponse};
use std::collections::VecDeque;
use std::net::IpAddr;
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::{mpsc, Mutex, OnceCell};
use tracing::{info, warn};

const MAX_STORED: usize = 500;
const MAX_AGE_SECS: i64 = 30 * 24 * 60 * 60;
const PURGE_INTERVAL: Duration = Duration::from_secs(60 * 60);
const RATE_WINDOW: Duration = Duration::from_secs(60);
const MAX_PER_IP_PER_WINDOW: usize = 12;
const MAX_TRACKED_IPS: usize = 1024;

#[derive(Debug, Clone)]
struct StoredReport {
    pub(crate) report_id: String,
    pub(crate) received_unix_secs: i64,
    pub(crate) payload: serde_json::Value,
}

impl StoredReport {
    pub(crate) fn to_json(&self) -> serde_json::Value {
        json!({
            "report_id": self.report_id,
            "received_unix_secs": self.received_unix_secs,
            "payload": self.payload,
        })
    }
}

/// The addresses that take, list and delete reports.
pub(crate) struct Reports {
    store: Arc<ReportStore>,
}

impl Reports {
    pub(crate) fn new(db_url: Option<String>) -> Self {
        let store = Arc::new(ReportStore::new(db_url));
        store.spawn_purge();
        Self { store }
    }

    pub(crate) fn operator_only(request: &HttpRequest) -> bool {
        match request.method.as_str() {
            "GET" => matches!(request.path.as_str(), "/debug/reports" | "/debug/latest"),
            "DELETE" => request.path.starts_with("/debug/reports/"),
            _ => false,
        }
    }

    /// Requests that [`operator_only`](Self::operator_only) names have been checked by now.
    pub(crate) async fn respond(&self, request: &HttpRequest) -> Option<HttpResponse> {
        let answer = match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/debug/report") => self.receive(request).await,
            ("GET", "/debug/latest") => self.latest().await,
            ("GET", "/debug/reports") => self.all().await,
            ("DELETE", path) => self.remove(path.strip_prefix("/debug/reports/")?).await,
            _ => return None,
        };
        Some(answer.unwrap_or_else(|error| {
            warn!(%error, "problem report storage failed");
            HttpResponse::error(
                "503 Service Unavailable",
                "Problem reports are unavailable right now; try again shortly",
            )
        }))
    }

    async fn receive(&self, request: &HttpRequest) -> Result<HttpResponse> {
        let mut report = match serde_json::from_slice::<serde_json::Value>(&request.body) {
            Ok(report) if report.is_object() => report,
            _ => {
                return Ok(HttpResponse::error(
                    "400 Bad Request",
                    "Invalid JSON report body",
                ))
            }
        };
        scrub_debug_json(&mut report);
        if !self.store.allow(request.peer) {
            return Ok(HttpResponse::error(
                "429 Too Many Requests",
                "Too many bug reports; try again shortly",
            ));
        }
        let app_version = log_label(report.get("app_version"));
        let mode = log_label(report.get("mode"));
        let report_id = self.store.submit(report).await?;
        info!(%report_id, %app_version, %mode, "received anonymized debug report");
        Ok(HttpResponse::json(
            "200 OK",
            &json!({ "ok": true, "report_id": report_id, "stored": true }),
        ))
    }

    async fn latest(&self) -> Result<HttpResponse> {
        let newest = self.store.list(1).await?;
        let report = newest.first().map(StoredReport::to_json);
        Ok(HttpResponse::json(
            "200 OK",
            &json!({ "ok": true, "report": report }),
        ))
    }

    async fn all(&self) -> Result<HttpResponse> {
        let found = self.store.list_all().await?;
        let reports: Vec<_> = found.iter().map(StoredReport::to_json).collect();
        Ok(HttpResponse::json(
            "200 OK",
            &json!({ "ok": true, "count": reports.len(), "reports": reports }),
        ))
    }

    async fn remove(&self, report_id: &str) -> Result<HttpResponse> {
        Ok(if self.store.delete(report_id).await? {
            HttpResponse::json("200 OK", &json!({ "ok": true }))
        } else {
            HttpResponse::error("404 Not Found", "Not found")
        })
    }
}

struct PgReports {
    db: Database,
    schema: OnceCell<()>,
    table: String,
}

enum Backend {
    Postgres(PgReports),
    /// Newest first.
    Memory(Mutex<VecDeque<StoredReport>>),
}

struct ReportStore {
    rate_limiter: PerIpRateLimiter,
    backend: Backend,
}

impl ReportStore {
    pub(crate) fn new(db_url: Option<String>) -> Self {
        Self::new_with_table(db_url, "public.problem_reports".to_string())
    }

    fn new_with_table(db_url: Option<String>, table: String) -> Self {
        let backend = match db_url {
            Some(url) => Backend::Postgres(PgReports {
                db: Database::new(url),
                schema: OnceCell::new(),
                table,
            }),
            None => Backend::Memory(Mutex::default()),
        };
        Self {
            rate_limiter: PerIpRateLimiter::new(
                MAX_PER_IP_PER_WINDOW,
                RATE_WINDOW,
                MAX_TRACKED_IPS,
            ),
            backend,
        }
    }

    /// Whether this address may send another report now. Counts the attempt.
    pub(crate) fn allow(&self, peer_ip: IpAddr) -> bool {
        self.rate_limiter.check_and_record(peer_ip).is_ok()
    }

    /// Stores a report and returns the reference its sender can quote.
    pub(crate) async fn submit(&self, payload: serde_json::Value) -> Result<String> {
        self.insert(payload, now_unix_secs() as i64).await
    }

    async fn insert(&self, payload: serde_json::Value, received_unix_secs: i64) -> Result<String> {
        // Hash only the scrubbed JSON. Android includes a random submission ID so
        // two independent reports with identical diagnostics still get separate references.
        let encoded = payload.to_string();
        let hash = digest(&SHA256, encoded.as_bytes());
        let reference: String = hash.as_ref()[..16]
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect();
        let report_id = format!("BUG-{reference}");
        match &self.backend {
            Backend::Postgres(pg) => {
                with_timeout(async {
                    let query = format!(
                        "INSERT INTO {} (report_id, received_at, payload) VALUES ($1, $2, $3)
                         ON CONFLICT (report_id) DO NOTHING",
                        pg.table
                    );
                    pg.client()
                        .await?
                        .execute(&query, &[&report_id, &received_unix_secs, &encoded])
                        .await?;
                    Ok(())
                })
                .await?;
            }
            Backend::Memory(reports) => {
                let mut reports = reports.lock().await;
                if !reports.iter().any(|r| r.report_id == report_id) {
                    reports.push_front(StoredReport {
                        report_id: report_id.clone(),
                        received_unix_secs,
                        payload,
                    });
                }
            }
        }
        // The report is safe by now, and the timer purges again.
        if let Err(e) = self.purge().await {
            warn!(error = %e, "could not delete old problem reports");
        }
        Ok(report_id)
    }

    /// Deletes reports past either limit.
    async fn purge(&self) -> Result<()> {
        let oldest = now_unix_secs() as i64 - MAX_AGE_SECS;
        match &self.backend {
            Backend::Postgres(pg) => {
                with_timeout(async {
                    let query = format!(
                        "DELETE FROM {}
                         WHERE received_at < $1 OR seq <= (
                             SELECT seq FROM {}
                             ORDER BY seq DESC OFFSET $2 LIMIT 1)",
                        pg.table, pg.table
                    );
                    pg.client()
                        .await?
                        .execute(&query, &[&oldest, &(MAX_STORED as i64)])
                        .await?;
                    Ok(())
                })
                .await
            }
            Backend::Memory(reports) => {
                let mut reports = reports.lock().await;
                reports.truncate(MAX_STORED);
                reports.retain(|r| r.received_unix_secs >= oldest);
                Ok(())
            }
        }
    }

    /// Purges now and every hour, so old reports go even when no new ones arrive.
    pub(crate) fn spawn_purge(self: &Arc<Self>) {
        drop(self.spawn_purge_task(None));
    }

    #[cfg(test)]
    fn spawn_purge_observed(
        self: &Arc<Self>,
        completed: mpsc::UnboundedSender<()>,
    ) -> tokio::task::JoinHandle<()> {
        self.spawn_purge_task(Some(completed))
    }

    fn spawn_purge_task(
        self: &Arc<Self>,
        completed: Option<mpsc::UnboundedSender<()>>,
    ) -> tokio::task::JoinHandle<()> {
        let store: Weak<Self> = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut timer = tokio::time::interval(PURGE_INTERVAL);
            loop {
                timer.tick().await;
                let Some(store) = store.upgrade() else { return };
                if let Err(e) = store.purge().await {
                    warn!(error = %e, "could not delete old problem reports");
                }
                if let Some(completed) = &completed {
                    let _ = completed.send(());
                }
            }
        })
    }

    /// The newest reports first, at most `limit`.
    pub(crate) async fn list(&self, limit: usize) -> Result<Vec<StoredReport>> {
        match &self.backend {
            Backend::Postgres(pg) => {
                with_timeout(async {
                    let query = format!(
                        "SELECT report_id, received_at, payload FROM {} ORDER BY seq DESC LIMIT $1",
                        pg.table
                    );
                    let rows = pg.client().await?.query(&query, &[&(limit as i64)]).await?;
                    rows.iter()
                        .map(|row| {
                            Ok(StoredReport {
                                report_id: row.get(0),
                                received_unix_secs: row.get(1),
                                payload: serde_json::from_str(row.get(2))?,
                            })
                        })
                        .collect()
                })
                .await
            }
            Backend::Memory(reports) => {
                Ok(reports.lock().await.iter().take(limit).cloned().collect())
            }
        }
    }

    pub(crate) async fn list_all(&self) -> Result<Vec<StoredReport>> {
        self.list(MAX_STORED).await
    }

    /// Deletes one report, for a sender who asks. Returns whether there was one.
    pub(crate) async fn delete(&self, report_id: &str) -> Result<bool> {
        match &self.backend {
            Backend::Postgres(pg) => {
                with_timeout(async {
                    let query = format!("DELETE FROM {} WHERE report_id = $1", pg.table);
                    let deleted = pg.client().await?.execute(&query, &[&report_id]).await?;
                    Ok(deleted > 0)
                })
                .await
            }
            Backend::Memory(reports) => {
                let mut reports = reports.lock().await;
                let before = reports.len();
                reports.retain(|r| r.report_id != report_id);
                Ok(reports.len() < before)
            }
        }
    }
}

impl PgReports {
    async fn client(&self) -> Result<Arc<SharedClient>> {
        let client = self.db.shared().await?;
        self.schema
            .get_or_try_init(|| async {
                let query = format!(
                    "CREATE TABLE IF NOT EXISTS {} (
                        seq BIGSERIAL PRIMARY KEY,
                        report_id TEXT NOT NULL UNIQUE,
                        received_at BIGINT NOT NULL,
                        payload TEXT NOT NULL
                    )",
                    self.table
                );
                client.batch_execute(&query).await
            })
            .await?;
        Ok(client)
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
fn log_label(value: Option<&serde_json::Value>) -> String {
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

fn scrub_debug_json(val: &mut serde_json::Value) {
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
    use std::process::Command;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT_TEST_TABLE: AtomicU32 = AtomicU32::new(0);

    fn note(text: &str) -> serde_json::Value {
        json!({ "note": text })
    }

    #[tokio::test]
    async fn concurrent_report_retries_share_a_reference() {
        let store = ReportStore::new(None);
        check_retries(&store).await;
    }

    async fn check_retries(store: &ReportStore) {
        let report = json!({"submission_id":"e418f0136cc6482fa0ded178a60cedcf","note":"slow"});
        let (a, b) = tokio::join!(store.submit(report.clone()), store.submit(report));
        let id = a.unwrap();
        assert_eq!(id, b.unwrap());
        let all = store.list_all().await.unwrap();
        assert_eq!(all.iter().filter(|r| r.report_id == id).count(), 1);
        let other = store
            .submit(json!({"submission_id":"d418f0136cc6482fa0ded178a60cedcf","note":"slow"}))
            .await
            .unwrap();
        assert_ne!(other, id);
        assert!(store.delete(&other).await.unwrap());
        assert!(store.delete(&id).await.unwrap());
    }

    #[tokio::test]
    async fn reports_are_listed_newest_first_and_deleted_by_reference() {
        let store = ReportStore::new(None);
        let first = store.submit(note("first")).await.unwrap();
        let second = store.submit(note("second")).await.unwrap();
        assert_eq!(first.len(), "BUG-".len() + 32);
        assert_eq!(store.list(1).await.unwrap()[0].report_id, second);

        assert!(store.delete(&second).await.unwrap());
        assert!(!store.delete(&second).await.unwrap());
        let left = store.list_all().await.unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].payload, note("first"));
    }

    #[tokio::test]
    async fn memory_keeps_both_limits() {
        keeps_both_limits(&ReportStore::new(None)).await;
    }

    async fn keeps_both_limits(store: &ReportStore) {
        let now = now_unix_secs() as i64;
        store
            .insert(note("expired"), now - MAX_AGE_SECS - 1)
            .await
            .unwrap();
        assert!(store.list_all().await.unwrap().is_empty());

        store.insert(note("oldest"), now).await.unwrap();
        for id in 0..MAX_STORED {
            store
                .insert(json!({"note":"newer", "submission_id":id}), now)
                .await
                .unwrap();
        }
        let kept = store.list(MAX_STORED + 1).await.unwrap();
        assert_eq!(kept.len(), MAX_STORED);
        assert!(kept.iter().all(|r| r.payload["note"] == "newer"));
    }

    /// Run with `SKYMUX_TEST_DATABASE_URL` pointing at PostgreSQL.
    #[tokio::test]
    #[ignore = "needs PostgreSQL"]
    async fn postgres_reports_survive_a_process_restart_and_expire() {
        let url = std::env::var("SKYMUX_TEST_DATABASE_URL").expect("SKYMUX_TEST_DATABASE_URL");
        if let Ok(report_id) = std::env::var("SKYMUX_REPORT_RESTART_ID") {
            let store = ReportStore::new(Some(url));
            let found = store.list_all().await.unwrap();
            assert!(
                found.iter().any(|report| report.report_id == report_id),
                "the report was not present after starting a new process"
            );
            assert!(store.delete(&report_id).await.unwrap());
            assert!(!store.delete(&report_id).await.unwrap());

            let expired_id = store
                .insert(note("expired"), now_unix_secs() as i64 - MAX_AGE_SECS - 1)
                .await
                .unwrap();
            assert!(
                !store
                    .list_all()
                    .await
                    .unwrap()
                    .iter()
                    .any(|report| report.report_id == expired_id),
                "an expired report remained in PostgreSQL"
            );
            return;
        }

        let store = ReportStore::new(Some(url.clone()));
        check_retries(&store).await;
        assert!(
            store.list_all().await.unwrap().len() < MAX_STORED,
            "use a PostgreSQL database with room for one test report"
        );
        let id = store
            .submit(note("survives a process restart"))
            .await
            .unwrap();
        let executable = std::env::current_exe().unwrap();
        let status = Command::new(executable)
            .arg("--exact")
            .arg("reports::tests::postgres_reports_survive_a_process_restart_and_expire")
            .arg("--ignored")
            .arg("--nocapture")
            .env("SKYMUX_TEST_DATABASE_URL", &url)
            .env("SKYMUX_REPORT_RESTART_ID", &id)
            .status()
            .expect("could not start the PostgreSQL restart test process");
        if !status.success() {
            let _ = store.delete(&id).await;
            panic!("the PostgreSQL restart test process failed with {status}");
        }
        assert!(
            !store
                .list_all()
                .await
                .unwrap()
                .iter()
                .any(|report| report.report_id == id),
            "the child process did not delete the report"
        );
    }

    /// Run with `SKYMUX_TEST_DATABASE_URL` pointing at PostgreSQL.
    #[tokio::test]
    #[ignore = "needs PostgreSQL: set SKYMUX_TEST_DATABASE_URL and run with --ignored"]
    async fn postgres_idle_purge_expires_only_its_fixture() -> Result<()> {
        let url = std::env::var("SKYMUX_TEST_DATABASE_URL")
            .expect("SKYMUX_TEST_DATABASE_URL must point at PostgreSQL");
        let table = format!(
            "public.problem_reports_idle_{}_{}",
            std::process::id(),
            NEXT_TEST_TABLE.fetch_add(1, Ordering::Relaxed)
        );
        let store = Arc::new(ReportStore::new_with_table(Some(url), table.clone()));
        store.list_all().await?;

        let (completed, mut purges) = mpsc::unbounded_channel();
        let purge_task = store.spawn_purge_observed(completed);
        purges
            .recv()
            .await
            .ok_or_else(|| anyhow::anyhow!("the initial report purge stopped"))?;

        let expired_at = now_unix_secs() as i64 - MAX_AGE_SECS - 1;
        let fresh_at = now_unix_secs() as i64;
        let pg = match &store.backend {
            Backend::Postgres(pg) => pg,
            Backend::Memory(_) => unreachable!("the test configured PostgreSQL"),
        };
        let client = pg.client().await?;
        let seed = format!(
            "INSERT INTO {} (report_id, received_at, payload) VALUES ($1, $2, $3)",
            table
        );
        client
            .execute(
                &seed,
                &[
                    &"fixture-expired",
                    &expired_at,
                    &note("expired").to_string(),
                ],
            )
            .await?;
        client
            .execute(
                &seed,
                &[&"fixture-fresh", &fresh_at, &note("fresh").to_string()],
            )
            .await?;

        let result = async {
            let seeded = store.list_all().await?;
            anyhow::ensure!(seeded.len() == 2, "the isolated fixture was not seeded");

            tokio::time::pause();
            tokio::time::advance(PURGE_INTERVAL).await;
            tokio::time::resume();

            purges
                .recv()
                .await
                .ok_or_else(|| anyhow::anyhow!("the scheduled report purge stopped"))?;
            let after_purge = store.list_all().await?;
            Ok::<_, anyhow::Error>((
                after_purge
                    .iter()
                    .any(|report| report.report_id == "fixture-expired"),
                after_purge
                    .iter()
                    .any(|report| report.report_id == "fixture-fresh"),
            ))
        }
        .await;

        let cleanup = pg
            .client()
            .await?
            .batch_execute(&format!("DROP TABLE IF EXISTS {}", table))
            .await;
        purge_task.abort();
        cleanup?;
        let (expired_remains, fresh_remains) = result?;
        assert!(!expired_remains, "the idle purge kept an expired report");
        assert!(
            fresh_remains,
            "the idle purge removed an unrelated fresh report"
        );
        Ok(())
    }

    #[test]
    fn scrubber_redacts_named_fields_and_bearer_headers() {
        let mut payload = json!({
            "app_version": "0.6.3",
            "auth_token": "should-never-survive",
            "note": "Authorization: Bearer supersecret123456"
        });
        scrub_debug_json(&mut payload);
        assert_eq!(payload["app_version"], "0.6.3");
        assert_eq!(payload["auth_token"], "[REDACTED]");
        assert_eq!(payload["note"], "[REDACTED-SECRET]");
    }

    #[test]
    fn scrubber_catches_every_credential_the_apps_hold() {
        let mut payload = json!({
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
        let evil = json!("0.6.7\n\u{1b}[2J ERROR fake");
        assert_eq!(log_label(Some(&evil)), "0.6.72JERRORfake");
        assert_eq!(log_label(Some(&json!("x".repeat(500)))).len(), 32);
        assert_eq!(log_label(None), "unknown");
    }
}
