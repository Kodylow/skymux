//! Programs started for a check or a demo, stopped when it ends.

use std::time::Duration;
use tokio::process::Child;

pub(crate) async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

pub(crate) struct ChildGuard(pub(crate) Vec<Child>);

impl ChildGuard {
    pub(crate) fn new() -> Self {
        Self(Vec::new())
    }

    pub(crate) fn push(&mut self, child: Child) {
        self.0.push(child);
    }

    pub(crate) fn any_exited(&mut self) -> bool {
        self.0
            .iter_mut()
            .any(|c| matches!(c.try_wait(), Ok(Some(_))))
    }

    pub(crate) async fn terminate_all(&mut self) {
        for child in self.0.iter_mut().rev() {
            let _ = child.start_kill();
        }
        for child in self.0.iter_mut() {
            let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
        }
        self.0.clear();
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        for child in self.0.iter_mut().rev() {
            let _ = child.start_kill();
        }
    }
}
