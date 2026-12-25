//! Keeps what was learned over a restart, if there is a database.

use super::coach::Coach;
use crate::db::Database;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use tokio::sync::OnceCell;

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

pub(super) struct Store(Option<(Database, OnceCell<()>)>);

impl Store {
    pub(super) fn new(db_url: Option<String>) -> Self {
        Self(db_url.map(|url| (Database::new(url), OnceCell::new())))
    }

    pub(super) async fn load(&self) -> Result<Option<Coach>> {
        let Some((db, schema)) = &self.0 else {
            return Ok(None);
        };
        let row = db
            .in_time(async {
                let client = db.shared().await?;
                schema
                    .get_or_try_init(|| async { client.batch_execute(SCHEMA_SQL).await })
                    .await?;
                let sql = "SELECT state FROM public.learning WHERE id = 1";
                Ok(client.query_opt(sql, &[]).await?)
            })
            .await?;
        let Some(row) = row else { return Ok(None) };
        let saved: Saved = serde_json::from_str(row.get(0))?;
        if saved.protocol != protocol() {
            return Ok(None);
        }
        Ok(Some(serde_json::from_value(saved.coach)?))
    }

    pub(super) async fn save(&self, coach: &Coach) -> Result<()> {
        let Some((db, _)) = &self.0 else {
            return Ok(());
        };
        let saved = serde_json::to_string(&Saved {
            protocol: protocol(),
            coach: serde_json::to_value(coach)?,
        })?;
        db.in_time(async {
            db.shared()
                .await?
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

    /// Run with `SKYMUX_TEST_DATABASE_URL` pointing at an empty throwaway database.
    #[tokio::test]
    #[ignore = "needs PostgreSQL"]
    async fn postgres_keeps_what_was_learned() {
        let url = std::env::var("SKYMUX_TEST_DATABASE_URL").expect("SKYMUX_TEST_DATABASE_URL");
        let store = Store::new(Some(url.clone()));
        assert!(store.load().await.unwrap().is_none());
        store.save(&Coach::default()).await.unwrap();

        let mut coach = Coach::default();
        coach.plan(&mut || 0.5);
        store.save(&coach).await.unwrap();
        let loaded = Store::new(Some(url)).load().await.unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(loaded).unwrap(),
            serde_json::to_value(coach).unwrap()
        );
    }
}
