//! PostgreSQL access shared by everything the relay stores.

use crate::public_tls;
use anyhow::{anyhow, Context, Result};
use std::future::Future;
use std::ops::Deref;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::task::AbortHandle;
use tokio::time::Instant;
use tokio_postgres::{CancelToken, Client, Config, NoTls};
use tracing::warn;

#[derive(Debug, Clone, Copy)]
pub(crate) enum TlsMode {
    Disabled,
    Enabled,
}

/// Sends a PostgreSQL CancelRequest on a short-lived connection so a canceled or timed-out query
/// stops waiting on a server lock immediately instead of lingering in `pg_locks`.
pub(crate) fn cancel_in_background(tls: TlsMode, token: CancelToken) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    handle.spawn(async move {
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            match tls {
                TlsMode::Disabled => {
                    let _ = token.cancel_query(NoTls).await;
                }
                TlsMode::Enabled => {
                    let tls = tokio_postgres_rustls::MakeRustlsConnect::new(
                        (*public_tls::client_config()).clone(),
                    );
                    let _ = token.cancel_query(tls).await;
                }
            }
        })
        .await;
    });
}

pub(crate) const DB_TIMEOUT: Duration = Duration::from_secs(5);
/// How long sent data may go unacknowledged. Linux alone waits about 16 minutes.
const UNACKNOWLEDGED: Duration = Duration::from_secs(10);
/// How often an idle connection is tested, so that one that died is found before anyone needs it.
const KEEPALIVE_IDLE: Duration = Duration::from_secs(30);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
/// A connection without answers is replaced only at this age. If the database itself is slow or
/// stuck, a new connection doesn't help, and the server may keep every old one busy. So the age
/// doubles, up to 16 minutes, for each replacement that didn't bring an answer either.
const REPLACE_AFTER: Duration = Duration::from_secs(60);
const MAX_DOUBLINGS: u32 = 4;

/// The database named by `DATABASE_URL`, if the relay has one.
pub(crate) fn url_from_env() -> Option<String> {
    std::env::var("DATABASE_URL")
        .ok()
        .map(|url| url.trim().to_string())
        .filter(|url| !url.is_empty())
}

pub(crate) async fn with_timeout<T>(work: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(DB_TIMEOUT, work)
        .await
        .map_err(|_| anyhow!("PostgreSQL did not answer in time"))?
}

/// `url` with limits that notice a dead connection, except where it sets its own.
fn config(url: &str) -> Result<Config> {
    let mut config: Config = url.parse().context("DATABASE_URL is not valid")?;
    // The parsed values also show names written with percent signs, and the text shows a 0.
    if config.get_tcp_user_timeout().is_none() && !url.contains("tcp_user_timeout") {
        config.tcp_user_timeout(UNACKNOWLEDGED);
    }
    let default = Config::new();
    if config.get_keepalives_idle() == default.get_keepalives_idle()
        && !url.contains("keepalives_idle")
    {
        config.keepalives_idle(KEEPALIVE_IDLE);
    }
    if config.get_keepalives_interval().is_none() && !url.contains("keepalives_interval") {
        config.keepalives_interval(KEEPALIVE_INTERVAL);
    }
    Ok(config)
}

/// A connection that closes when its last user is done, even if answers are still due.
pub(crate) struct SharedClient {
    client: Client,
    connection: AbortHandle,
    opened: Instant,
}

impl Deref for SharedClient {
    type Target = Client;

    fn deref(&self) -> &Client {
        &self.client
    }
}

impl Drop for SharedClient {
    fn drop(&mut self) {
        self.connection.abort();
    }
}

pub(crate) struct Database {
    url: String,
    /// Connection for single statements, reopened when it drops or stops answering.
    shared: Mutex<Option<Arc<SharedClient>>>,
    /// Connections replaced since the last answer.
    replaced: AtomicU32,
}

impl Database {
    pub(crate) fn new(url: String) -> Self {
        Self {
            url,
            shared: Mutex::new(None),
            replaced: AtomicU32::new(0),
        }
    }

    /// Opens a connection of the caller's own, which transactions need.
    pub(crate) async fn connect(&self) -> Result<Client> {
        Ok(self.open().await?.0)
    }

    pub(crate) fn tls_mode(&self) -> TlsMode {
        if self.url.contains("sslmode=disable") {
            TlsMode::Disabled
        } else {
            TlsMode::Enabled
        }
    }

    pub(crate) async fn open(&self) -> Result<(Client, AbortHandle)> {
        let config = config(&self.url)?;
        if matches!(self.tls_mode(), TlsMode::Disabled) {
            let (client, conn) = config
                .connect(NoTls)
                .await
                .context("PostgreSQL connect failed")?;
            let task = tokio::spawn(async move {
                if let Err(e) = conn.await {
                    warn!(error = %e, "postgres connection ended");
                }
            });
            Ok((client, task.abort_handle()))
        } else {
            let tls = tokio_postgres_rustls::MakeRustlsConnect::new(
                (*public_tls::client_config()).clone(),
            );
            let (client, conn) = config
                .connect(tls)
                .await
                .context("PostgreSQL TLS connect failed")?;
            let task = tokio::spawn(async move {
                if let Err(e) = conn.await {
                    warn!(error = %e, "postgres TLS connection ended");
                }
            });
            Ok((client, task.abort_handle()))
        }
    }

    pub(crate) async fn shared(&self) -> Result<Arc<SharedClient>> {
        let mut slot = self.shared.lock().await;
        if let Some(client) = slot.as_ref().filter(|c| !c.is_closed()) {
            return Ok(client.clone());
        }
        let (client, connection) = self.open().await?;
        let client = Arc::new(SharedClient {
            client,
            connection,
            opened: Instant::now(),
        });
        *slot = Some(client.clone());
        Ok(client)
    }

    /// Runs `work`, which asks something on the shared connection. If no answer comes in time, the
    /// next caller may get a new connection, because this one may have died without a word.
    pub(crate) async fn in_time<T>(
        &self,
        limit: Duration,
        work: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let Ok(done) = tokio::time::timeout(limit, work).await else {
            self.give_up_on_old_connection();
            return Err(anyhow!("PostgreSQL did not answer in time"));
        };
        if done.is_ok() {
            self.replaced.store(0, Ordering::Relaxed);
        }
        done
    }

    fn give_up_on_old_connection(&self) {
        // If the lock is taken, someone is getting or opening a connection right now, and gives up
        // on it in turn if it doesn't answer.
        let Ok(mut slot) = self.shared.try_lock() else {
            return;
        };
        let replaced = self.replaced.load(Ordering::Relaxed);
        let patience = REPLACE_AFTER * 2_u32.pow(replaced.min(MAX_DOUBLINGS));
        if slot
            .as_ref()
            .is_some_and(|c| c.opened.elapsed() >= patience)
        {
            self.replaced.store(replaced + 1, Ordering::Relaxed);
            warn!("PostgreSQL stopped answering; the next query opens a new connection");
            *slot = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Lets everyone in and then never answers. Counts connections opened and closed.
    async fn silent_server() -> (Database, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (opened, closed) = <(Arc<AtomicUsize>, Arc<AtomicUsize>)>::default();
        let counts = (opened.clone(), closed.clone());
        tokio::spawn(async move {
            loop {
                let (mut tcp, _) = listener.accept().await.unwrap();
                opened.fetch_add(1, Ordering::Relaxed);
                let closed = closed.clone();
                tokio::spawn(async move {
                    let mut request = [0; 1024];
                    assert!(tcp.read(&mut request).await.unwrap() > 0);
                    // AuthenticationOk, then ReadyForQuery.
                    tcp.write_all(b"R\0\0\0\x08\0\0\0\0Z\0\0\0\x05I")
                        .await
                        .unwrap();
                    while matches!(tcp.read(&mut request).await, Ok(n) if n > 0) {}
                    closed.fetch_add(1, Ordering::Relaxed);
                });
            }
        });
        let url = format!("postgres://x@{addr}/x?sslmode=disable");
        (Database::new(url), counts.0, counts.1)
    }

    /// Asks something on the shared connection and waits, on a skipped clock, for it to give up.
    async fn ask_in_vain(db: &Database) {
        let client = db.shared().await.unwrap();
        tokio::time::pause();
        let asked = db.in_time(DB_TIMEOUT, async {
            Ok(client.batch_execute("SELECT 1").await?)
        });
        assert!(asked.await.is_err());
        tokio::time::resume();
    }

    #[tokio::test]
    async fn a_silent_connection_is_replaced_once_for_everyone_and_closed() {
        let (db, opened, closed) = silent_server().await;
        let first = Arc::downgrade(&db.shared().await.unwrap());

        // It may only be slow, and one new connection after another wouldn't help then.
        ask_in_vain(&db).await;
        assert!(Arc::ptr_eq(
            &db.shared().await.unwrap(),
            &first.upgrade().unwrap()
        ));

        tokio::time::pause();
        tokio::time::advance(REPLACE_AFTER).await;
        tokio::time::resume();
        ask_in_vain(&db).await;
        let clients = futures_util::future::join_all((0..100).map(|_| db.shared())).await;
        let new = clients[0].as_ref().unwrap();
        assert!(clients
            .iter()
            .all(|c| Arc::ptr_eq(c.as_ref().unwrap(), new)));
        assert_eq!(opened.load(Ordering::Relaxed), 2);

        // Its answer is still due, and it must not stay open for that.
        let gone = async {
            while closed.load(Ordering::Relaxed) == 0 {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), gone)
            .await
            .expect("the old connection stayed open");
    }

    #[tokio::test]
    async fn a_stuck_database_is_left_with_few_connections() {
        let (db, opened, _) = silent_server().await;
        // One minute each: a lock held for two hours.
        for _ in 0..120 {
            ask_in_vain(&db).await;
            tokio::time::pause();
            tokio::time::advance(REPLACE_AFTER - DB_TIMEOUT).await;
            tokio::time::resume();
        }
        let during = opened.load(Ordering::Relaxed);
        assert!((5..=12).contains(&during), "{during} connections");

        // After an answer, the next silence is again taken for a dead connection.
        db.in_time(DB_TIMEOUT, async { Ok(()) }).await.unwrap();
        ask_in_vain(&db).await;
        db.shared().await.unwrap();
        ask_in_vain(&db).await;
        assert_eq!(opened.load(Ordering::Relaxed), during + 1);
    }

    #[test]
    fn limits_in_the_url_win() {
        let ours = config("postgres://x@db/x").unwrap();
        assert_eq!(ours.get_tcp_user_timeout(), Some(&UNACKNOWLEDGED));
        assert_eq!(ours.get_keepalives_idle(), KEEPALIVE_IDLE);

        let url = "postgres://x@db/x?tcp_user_timeout=0&keepalives_idle=7200&keepalives_interval=3";
        let theirs = config(url).unwrap();
        assert_eq!(theirs.get_tcp_user_timeout(), None);
        assert_eq!(theirs.get_keepalives_idle(), Duration::from_secs(7200));
        assert_eq!(
            theirs.get_keepalives_interval(),
            Some(Duration::from_secs(3))
        );

        for other_form in [
            "host=db user=x tcp_user_timeout = 7 keepalives_idle = '8'",
            "postgres://x@db/x?tcp%5Fuser%5Ftimeout=7&keepalives%5Fidle=8",
        ] {
            let theirs = config(other_form).unwrap();
            assert_eq!(theirs.get_tcp_user_timeout(), Some(&Duration::from_secs(7)));
            assert_eq!(theirs.get_keepalives_idle(), Duration::from_secs(8));
            assert_eq!(theirs.get_keepalives_interval(), Some(KEEPALIVE_INTERVAL));
        }
    }
}
