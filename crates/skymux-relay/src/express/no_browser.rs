//! Stands in for `browser` where the kernel offers no jail for it: anywhere but Linux.

use super::loader::{Loader, Response};
use crate::config::RelayConfig;
use anyhow::{bail, Result};
use std::path::Path;
use url::Url;

pub(super) struct Rendered {
    pub(super) html: String,
    pub(super) url: Url,
}

/// Take `express_browser` out of the settings, because it cannot be used here.
pub async fn prepare(mut config: RelayConfig) -> RelayConfig {
    if config.express_browser.take().is_some() {
        tracing::warn!("Express runs scripts only on Linux, so pages that need them open directly");
    }
    config
}

pub(super) async fn render(_: &Path, _: &Url, _: Response, _: &Loader) -> Result<Rendered> {
    bail!("scripts run only on Linux")
}
