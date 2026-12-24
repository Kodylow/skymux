//! The other relays that this pool's own relay named.

use std::sync::Arc;

use tokio::sync::watch;

use crate::config::is_plaintext_ws_url;

use super::state::CarrierPool;

/// More would only cost measurements.
const MAX_SISTERS: usize = 8;

impl CarrierPool {
    /// Takes note of the relays that `from` named, if this device was set up with `from`. A sister
    /// has no say, so the token only goes where the person's own relay sends it.
    pub(super) fn note_sisters(&self, from: &str, named: &str) {
        let is_pinned = self.config.relay_spki_pin_sha256.is_some();
        if is_pinned || from != self.config.relay_addr {
            return;
        }
        let may_be_plaintext = is_plaintext_ws_url(from);
        let sisters: Vec<Arc<str>> = named
            .split(',')
            .map(str::trim)
            .filter(|s| s.starts_with("wss://") || may_be_plaintext && s.starts_with("ws://"))
            .filter(|s| *s != from)
            .take(MAX_SISTERS)
            .map(Arc::from)
            .collect();
        self.sisters.send_if_modified(|known| {
            let changed = *known != sisters;
            *known = sisters;
            changed
        });
    }

    /// The relays that this pool's own relay named, and every change to that list.
    pub fn sisters(&self) -> watch::Receiver<Vec<Arc<str>>> {
        self.sisters.subscribe()
    }
}
