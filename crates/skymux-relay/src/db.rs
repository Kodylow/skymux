//! PostgreSQL access shared by everything the relay stores.

use anyhow::{anyhow, Context, Result};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio_postgres::{Client, NoTls};
use tracing::warn;

const DB_TIMEOUT: Duration = Duration::from_secs(5);

/// The database named by `DATABASE_URL`, if the relay has one.
pub(crate) fn url_from_env() -> Option<String> {
    std::env::var("DATABASE_URL")
        .ok()
        .map(|url| url.trim().to_string())
        .filter(|url| !url.is_empty())
}

pub(crate) async fn with_timeout<T>(
    work: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    tokio::time::timeout(DB_TIMEOUT, work)
        .await
        .map_err(|_| anyhow!("PostgreSQL did not answer in time"))?
}

pub(crate) struct Database {
    url: String,
    /// Connection for single statements, reopened when it drops.
    shared: Mutex<Option<Arc<Client>>>,
}

impl Database {
    pub(crate) fn new(url: String) -> Self {
        Self {
            url,
            shared: Mutex::new(None),
        }
    }

    /// Opens a connection of the caller's own, which transactions need.
    pub(crate) async fn connect(&self) -> Result<Client> {
        if self.url.contains("sslmode=disable") {
            let (client, conn) = tokio_postgres::connect(&self.url, NoTls)
                .await
                .context("PostgreSQL connect failed")?;
            tokio::spawn(async move {
                if let Err(e) = conn.await {
                    warn!(error = %e, "postgres connection ended");
                }
            });
            Ok(client)
        } else {
            let tls = tokio_postgres_rustls::MakeRustlsConnect::new(
                crate::billing::build_rustls_client_config(),
            );
            let (client, conn) = tokio_postgres::connect(&self.url, tls)
                .await
                .context("PostgreSQL TLS connect failed")?;
            tokio::spawn(async move {
                if let Err(e) = conn.await {
                    warn!(error = %e, "postgres TLS connection ended");
                }
            });
            Ok(client)
        }
    }

    pub(crate) async fn shared(&self) -> Result<Arc<Client>> {
        let mut slot = self.shared.lock().await;
        if let Some(client) = slot.as_ref().filter(|c| !c.is_closed()) {
            return Ok(client.clone());
        }
        let client = Arc::new(self.connect().await?);
        *slot = Some(client.clone());
        Ok(client)
    }
}
