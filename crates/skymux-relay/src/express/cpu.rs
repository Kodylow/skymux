//! Limits how many cores page work may keep busy.

use std::sync::{Arc, LazyLock};
use tokio::sync::Semaphore;

/// Page work that keeps a core busy. Holding it to the number of cores leaves the async workers,
/// which carry everyone's traffic, their share of the machine.
static CPU: LazyLock<Arc<Semaphore>> = LazyLock::new(|| {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    Arc::new(Semaphore::new(cores))
});

pub(super) async fn on_cpu<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let permit = CPU.clone().acquire_owned().await.ok()?;
    let task = tokio::task::spawn_blocking(move || {
        // Held by the work itself, which goes on even if the page is given up.
        let _permit = permit;
        work()
    });
    task.await.ok()
}
