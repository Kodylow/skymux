//! Work that keeps an app's thread waiting for a while: one at a time, with steps to show, and a way
//! to stop it.

use std::future::Future;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Mutex, MutexGuard};
use tokio::sync::oneshot;

pub(crate) struct Job {
    /// The step in progress, or 0 when nothing runs.
    step: AtomicI32,
    /// `Some` exactly while something runs.
    stop: Mutex<Option<oneshot::Sender<()>>>,
}

/// Clears the job when its work ends, however it ends.
struct Running<'a>(&'a Job);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.at(0);
        *self.0.stop_slot() = None;
    }
}

impl Job {
    pub(crate) const fn new() -> Self {
        Self {
            step: AtomicI32::new(0),
            stop: Mutex::new(None),
        }
    }

    fn stop_slot(&self) -> MutexGuard<'_, Option<oneshot::Sender<()>>> {
        self.stop.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn at(&self, step: i32) {
        self.step.store(step, Ordering::Relaxed);
    }

    pub(crate) fn step(&self) -> i32 {
        self.step.load(Ordering::Relaxed)
    }

    pub(crate) fn stop(&self) {
        // The slot is cleared by the work itself, so that new work can't start before it ended.
        if let Some(sender) = self.stop_slot().as_mut() {
            let (used, _) = oneshot::channel();
            let _ = std::mem::replace(sender, used).send(());
        }
    }

    /// Finish `work`, or say why not: `busy`, `stopped` or `failed`.
    pub(crate) fn run<F: Future>(&self, work: F) -> Result<F::Output, &'static str> {
        let (sender, mut stopped) = oneshot::channel();
        {
            let mut slot = self.stop_slot();
            if slot.is_some() {
                return Err("busy");
            }
            *slot = Some(sender);
        }
        let _running = Running(self);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| "failed")?;
        let result = runtime.block_on(async {
            tokio::select! {
                result = work => Ok(result),
                _ = &mut stopped => Err("stopped"),
            }
        });
        // A lookup that hangs would otherwise keep this call from returning.
        runtime.shutdown_background();
        result
    }
}
