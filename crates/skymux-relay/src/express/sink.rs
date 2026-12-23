//! Where a page is built, and read from while it is.

use crate::owner::Owner;
use skymux_proto::express::ExpressReply;
use std::time::Duration;
use tokio::sync::{watch, Notify};
use tokio::time::Instant;

/// How long a page outlives its last reader, for a client that is changing carriers.
const RESUME_WINDOW: Duration = Duration::from_secs(30);
/// Compressed bytes in one page.
const MAX_PAGE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Default)]
pub(super) struct PageState {
    pub(super) document: Vec<u8>,
    /// Length of the part that holds the text and layout, once known.
    pub(super) text_len: Option<usize>,
    /// Sent instead of a document.
    pub(super) reply: Option<ExpressReply>,
    pub(super) done: bool,
}

/// Where a page is built.
pub(super) struct PageSink {
    pub(super) page: watch::Sender<PageState>,
    pub(super) owner: Owner,
    pub(super) started: Instant,
    /// Ends the page to make room for another.
    pub(super) evicted: Notify,
}

impl PageSink {
    pub(super) fn has_room(&self, n: usize) -> bool {
        self.page.borrow().document.len() + n <= MAX_PAGE_BYTES
    }

    pub(super) fn push(&self, bytes: Vec<u8>) {
        self.page
            .send_modify(|p| p.document.extend_from_slice(&bytes));
    }

    pub(super) fn text_done(&self) {
        self.page
            .send_modify(|p| p.text_len = Some(p.document.len()));
    }

    /// Returns once nobody has been reading for [`RESUME_WINDOW`].
    pub(super) async fn abandoned(&self) {
        loop {
            self.page.closed().await;
            tokio::time::sleep(RESUME_WINDOW).await;
            if self.page.is_closed() {
                return;
            }
        }
    }
}
