//! Small tools that every measurement uses.

use std::future::Future;
use std::time::Duration;
use tokio::task::JoinSet;

/// Run `work` side by side and return the results in the order given. Stops it all when dropped.
pub(crate) async fn in_order<T: Send + 'static>(
    work: impl IntoIterator<Item = impl Future<Output = T> + Send + 'static>,
) -> Vec<T> {
    let mut tasks = JoinSet::new();
    for (i, job) in work.into_iter().enumerate() {
        tasks.spawn(async move { (i, job.await) });
    }
    let mut done = Vec::new();
    while let Some(result) = tasks.join_next().await {
        done.extend(result);
    }
    done.sort_by_key(|(i, _)| *i);
    done.into_iter().map(|(_, value)| value).collect()
}

pub(crate) fn millis(d: Duration) -> f64 {
    round(d.as_secs_f64() * 1000.0, 1)
}

pub(crate) fn round(value: f64, digits: i32) -> f64 {
    let scale = 10f64.powi(digits);
    (value * scale).round() / scale
}
