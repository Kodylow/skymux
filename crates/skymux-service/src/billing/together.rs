//! Asks the database about everyone who waits at once.

use anyhow::{anyhow, Result};
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Mutex, PoisonError};
use tokio::sync::{oneshot, Mutex as Turn};

/// Questions of one kind, each about one key. While a query runs, new ones collect for the next. So
/// when the database takes seconds for each query, however many are waiting need only two.
pub(super) struct Together<A> {
    waiting: Mutex<Vec<(String, oneshot::Sender<Result<A>>)>>,
    turn: Turn<()>,
}

impl<A> Default for Together<A> {
    fn default() -> Self {
        Self {
            waiting: Mutex::default(),
            turn: Turn::default(),
        }
    }
}

impl<A: Clone> Together<A> {
    /// `query` answers for all of the keys it gets, unless someone else's query does.
    pub(super) async fn ask<F>(&self, key: String, query: impl Fn(Vec<String>) -> F) -> Result<A>
    where
        F: Future<Output = Result<HashMap<String, A>>>,
    {
        loop {
            let (tell, mut answer) = oneshot::channel();
            self.waiting().push((key.clone(), tell));
            let turn = tokio::select! {
                biased;
                answer = &mut answer => match answer {
                    Ok(answer) => return answer,
                    // Whoever asked for everyone has left.
                    Err(_) => continue,
                },
                turn = self.turn.lock() => turn,
            };
            let asked = std::mem::take(&mut *self.waiting());
            if !asked.is_empty() {
                let answers = query(asked.iter().map(|(key, _)| key.clone()).collect()).await;
                tell_all(asked, answers);
            }
            drop(turn);
            if let Ok(answer) = answer.await {
                return answer;
            }
        }
    }

    fn waiting(&self) -> std::sync::MutexGuard<'_, Vec<(String, oneshot::Sender<Result<A>>)>> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn tell_all<A: Clone>(
    asked: Vec<(String, oneshot::Sender<Result<A>>)>,
    answers: Result<HashMap<String, A>>,
) {
    let (answers, problem) = match answers {
        Ok(answers) => (answers, "PostgreSQL left out an answer".to_string()),
        Err(e) => (HashMap::new(), format!("{e:#}")),
    };
    for (key, tell) in asked {
        let answer = answers.get(&key).cloned();
        let answer = answer.ok_or_else(|| anyhow!("{problem}"));
        // Whoever asked may have left.
        let _ = tell.send(answer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::time::Instant;

    const SLOW: Duration = Duration::from_secs(4);

    #[tokio::test(start_paused = true)]
    async fn a_slow_database_answers_a_crowd_in_two_queries() {
        let (together, queries) = (Together::default(), AtomicUsize::new(0));
        let ask = |i: usize| {
            let (together, queries) = (&together, &queries);
            async move {
                tokio::time::sleep(Duration::from_millis(i as u64 * 10)).await;
                let answer = together.ask(i.to_string(), async |keys: Vec<String>| {
                    queries.fetch_add(1, Ordering::Relaxed);
                    tokio::time::sleep(SLOW).await;
                    Ok(keys.into_iter().map(|key| (key.clone(), key)).collect())
                });
                assert_eq!(answer.await.unwrap(), i.to_string());
            }
        };
        let begin = Instant::now();
        futures_util::future::join_all((0..100).map(ask)).await;
        assert_eq!(queries.load(Ordering::Relaxed), 2);
        assert_eq!(begin.elapsed(), SLOW * 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_or_abandoned_query_only_fails_those_it_was_for() {
        let together = Together::<u8>::default();
        let failed = |_| async { Err(anyhow!("no database")) };
        let error = together.ask("a".to_string(), failed).await.unwrap_err();
        assert_eq!(error.to_string(), "no database");

        let stuck = together.ask("a".to_string(), |_| std::future::pending());
        assert!(tokio::time::timeout(SLOW, stuck).await.is_err());
        let works = |keys: Vec<String>| async { Ok(keys.into_iter().map(|k| (k, 7)).collect()) };
        assert_eq!(together.ask("a".to_string(), works).await.unwrap(), 7);
    }

    /// Someone's query is dropped halfway. The other one it was for did nothing wrong.
    #[tokio::test(start_paused = true)]
    async fn one_who_leaves_fails_nobody_else() {
        let together = Together::<u8>::default();
        let works = |keys: Vec<String>| async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            Ok(keys.into_iter().map(|k| (k, 7)).collect())
        };
        let first = together.ask("first".to_string(), works);
        let leader = tokio::time::timeout(Duration::from_millis(1500), async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            together.ask("stranger".to_string(), works).await
        });
        let victim = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            together.ask("victim".to_string(), works).await
        };
        let (first, leader, victim) = tokio::join!(first, leader, victim);
        assert!(first.is_ok() && leader.is_err());
        assert_eq!(victim.unwrap(), 7);
    }
}
