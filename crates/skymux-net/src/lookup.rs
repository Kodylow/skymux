//! Name lookups that don't wait long for a lost packet.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use tokio::net::{lookup_host, ToSocketAddrs};
use tokio::task::JoinSet;
use tokio::time::sleep;

/// Spacing of repeats. The system's own usually come only after 5 seconds.
const REPEAT: Duration = Duration::from_secs(1);
const MAX_ATTEMPTS: usize = 6;

/// Asks the system for the addresses of `target`, and asks again while there is no answer.
pub async fn lookup<T>(target: T) -> io::Result<Vec<SocketAddr>>
where
    T: ToSocketAddrs + Clone + Send + 'static,
{
    repeated(move || {
        let target = target.clone();
        async move { Ok(lookup_host(target).await?.collect()) }
    })
    .await
}

async fn repeated<R, F>(ask: impl Fn() -> F) -> io::Result<R>
where
    R: Send + 'static,
    F: Future<Output = io::Result<R>> + Send + 'static,
{
    let mut asked = JoinSet::new();
    loop {
        asked.spawn(ask());
        tokio::select! {
            // The first answer counts, even when it says that there is no such name.
            Some(answer) = asked.join_next() => return answer?,
            () = sleep(REPEAT), if asked.len() < MAX_ATTEMPTS => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::time::Instant;

    #[tokio::test(start_paused = true)]
    async fn a_lost_question_costs_a_second_and_a_refusal_nothing() {
        let asked = AtomicUsize::new(0);
        let started = Instant::now();
        let answer = repeated(|| {
            let nth = asked.fetch_add(1, Ordering::Relaxed);
            async move {
                if nth == 0 {
                    std::future::pending::<()>().await;
                }
                Ok(nth)
            }
        });
        assert_eq!(answer.await.unwrap(), 1);
        assert_eq!(started.elapsed(), REPEAT);

        let started = Instant::now();
        let refused = repeated(|| async { Err::<(), _>(io::Error::other("no such name")) });
        assert!(refused.await.is_err());
        assert_eq!(started.elapsed(), Duration::ZERO);
    }
}
