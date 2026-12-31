//! Keeps what was learned over a restart, if there is a database.

use super::coach::Coach;
use crate::db::{with_timeout, Database};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use tokio_postgres::Client;

const SCHEMA_SQL: &str = "
    CREATE TABLE IF NOT EXISTS public.learning (
        id INT PRIMARY KEY CHECK (id = 1),
        state TEXT NOT NULL
    );";

/// The settings of another version may do something else, so what was learned about them says
/// nothing about these.
#[derive(Serialize, Deserialize)]
struct Saved {
    protocol: String,
    coach: serde_json::Value,
}

fn protocol() -> String {
    String::from_utf8_lossy(skymux_proto::PROTO_MAGIC).into_owned()
}

// Only one coach can decide the next trial. Hold the lock on the same session
// that reads and writes the snapshot. A reconnect must start from a fresh load.
const COACH_LOCK: i64 = 0x534B_594C_4541_524E;

pub(super) struct Store(Option<Database>);
pub(super) struct Writer(Option<Client>);

impl Store {
    pub(super) fn new(db_url: Option<String>) -> Self {
        Self(db_url.map(Database::new))
    }

    pub(super) async fn load(&self) -> Result<(Writer, Option<Coach>)> {
        let Some(db) = &self.0 else {
            return Ok((Writer(None), None));
        };
        with_timeout(async {
            let client = db.connect().await?;
            let locked: bool = client
                .query_one("SELECT pg_try_advisory_lock($1)", &[&COACH_LOCK])
                .await?
                .get(0);
            anyhow::ensure!(locked, "another relay is learning");
            client.batch_execute(SCHEMA_SQL).await?;
            let row = client
                .query_opt("SELECT state FROM public.learning WHERE id = 1", &[])
                .await?;
            let writer = Writer(Some(client));
            let Some(row) = row else {
                return Ok((writer, None));
            };
            let saved: Saved = serde_json::from_str(row.get(0))?;
            if saved.protocol != protocol() {
                return Ok((writer, None));
            }
            Ok((writer, Some(serde_json::from_value(saved.coach)?)))
        })
        .await
    }
}

impl Writer {
    pub(super) fn closed(&self) -> bool {
        self.0.as_ref().is_some_and(Client::is_closed)
    }

    pub(super) async fn save(&self, coach: &Coach) -> Result<()> {
        let Some(client) = &self.0 else {
            return Ok(());
        };
        let saved = serde_json::to_string(&Saved {
            protocol: protocol(),
            coach: serde_json::to_value(coach)?,
        })?;
        with_timeout(async {
            client
                .execute(
                    "INSERT INTO public.learning (id, state) VALUES (1, $1)
                     ON CONFLICT (id) DO UPDATE SET state = excluded.state",
                    &[&saved],
                )
                .await?;
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::learning::{Learning, Rules};

    /// Run with `SKYMUX_TEST_DATABASE_URL` pointing at an empty throwaway database.
    #[tokio::test]
    #[ignore = "needs PostgreSQL"]
    async fn postgres_keeps_what_was_learned() {
        let url = std::env::var("SKYMUX_TEST_DATABASE_URL").expect("SKYMUX_TEST_DATABASE_URL");
        let store = Store::new(Some(url.clone()));
        let learning = Learning::start("test", Some(url.clone()), Rules::default());
        let mut lessons = learning.lessons();
        tokio::time::timeout(std::time::Duration::from_secs(5), lessons.changed())
            .await
            .expect("worker did not start")
            .unwrap();
        assert!(store.load().await.is_err());
        drop(learning);
        let (writer, initial) = take_over(&store).await;
        assert!(initial.is_none());
        let standby = Store::new(Some(url));
        assert!(
            standby.load().await.is_err(),
            "two writers loaded the same snapshot"
        );
        writer.save(&Coach::default()).await.unwrap();

        let mut coach = Coach::default();
        coach.plan(&mut || 0.5);
        writer.save(&coach).await.unwrap();
        drop(writer);
        let (_, loaded) = take_over(&standby).await;
        assert_eq!(
            serde_json::to_value(loaded.unwrap()).unwrap(),
            serde_json::to_value(coach).unwrap()
        );
    }

    async fn take_over(standby: &Store) -> (Writer, Option<Coach>) {
        // PostgreSQL releases the session lock when it sees the disconnect.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(snapshot) = standby.load().await {
                    break snapshot;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("standby did not take over")
    }
}
