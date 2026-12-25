//! Where a page is built, and read from while it is.

use crate::owner::Owner;
use skymux_proto::express::ExpressReply;
use std::collections::HashSet;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::{watch, Notify};
use tokio::time::Instant;

/// How long a page outlives its last reader, for a client that is changing carriers.
const RESUME_WINDOW: Duration = Duration::from_secs(30);
/// Bytes of the document that wait here while pictures are being sent, so that the link stays busy.
pub(super) const MAX_UNREAD: usize = 16 * 1024;
/// Pictures that one browser may ask for. The rest come in their turn.
const MAX_ASKED: usize = 1000;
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
    /// How much of the document is on its way to the client.
    pub(super) read: watch::Sender<usize>,
    /// The pictures that come after the text, if the browser can ask for them.
    pictures: Mutex<HashSet<u64>>,
    /// Those that the browser has asked for.
    pub(super) asked: watch::Sender<HashSet<u64>>,
}

impl PageSink {
    pub(super) fn new(owner: Owner) -> (Self, watch::Receiver<PageState>) {
        let (page, reader) = watch::channel(PageState::default());
        let sink = Self {
            page,
            owner,
            started: Instant::now(),
            evicted: Notify::new(),
            read: watch::Sender::new(0),
            pictures: Mutex::default(),
            asked: watch::Sender::default(),
        };
        (sink, reader)
    }

    /// The pictures that come after the text.
    pub(super) fn pictures(&self) -> MutexGuard<'_, HashSet<u64>> {
        self.pictures.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The browser wants this picture now. Asking for one that the page does not list does nothing.
    pub(super) fn ask(&self, name: u64) {
        // A browser that has the text already asks before the page is loaded here.
        let is_early = self.page.borrow().text_len.is_none();
        if is_early || self.pictures().contains(&name) {
            self.asked
                .send_if_modified(|asked| asked.len() < MAX_ASKED && asked.insert(name));
        }
    }

    /// Whether what follows `offset` is pictures, whose order can still change.
    pub(super) fn is_choosing(&self, offset: usize) -> bool {
        let text = self.page.borrow().text_len;
        text.is_some_and(|text| offset >= text) && !self.pictures().is_empty()
    }

    /// Returns once nearly all of the document is on its way, so that what comes next is chosen as
    /// late as possible.
    pub(super) async fn drained(&self) {
        let len = self.page.borrow().document.len();
        let mut read = self.read.subscribe();
        // Fails only without a sender, which is here.
        let _ = read.wait_for(|read| read + MAX_UNREAD >= len).await;
    }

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

    /// Returns once nobody has been reading for [`RESUME_WINDOW`], or at once if nobody asked for
    /// these pages, so that no more are loaded once their reader has turned that off.
    pub(super) async fn abandoned(&self, is_ahead: bool) {
        loop {
            self.page.closed().await;
            if is_ahead {
                return;
            }
            tokio::time::sleep(RESUME_WINDOW).await;
            if self.page.is_closed() {
                return;
            }
        }
    }
}
