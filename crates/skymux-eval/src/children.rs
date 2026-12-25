//! Programs started for a check, stopped when it ends.

use std::time::Duration;
use tokio::process::Child;

pub(crate) struct ChildGuard(pub(crate) Vec<Child>);

impl ChildGuard {
    pub(crate) fn new() -> Self {
        Self(Vec::new())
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
