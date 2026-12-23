//! Express pages: load a page here on the ground, where a round trip costs milliseconds, and send
//! one self-contained document across the satellite. The wire format is in `skymux_proto::express`.
//!
//! The text, layout and image slots go first, then the images, so reading can start after a single
//! round trip. Scripts, frames, web fonts and unused CSS are left out.
//!
//! Each page is built once into memory by a task of its own, and streams read from there. A client
//! that loses its carrier reads on from where it was over another one.

#[cfg_attr(not(target_os = "linux"), path = "no_browser.rs")]
mod browser;
mod build;
mod css;
mod html;
mod images;
mod pieces;
mod sources;
#[cfg(test)]
mod tests;

pub use browser::prepare as prepare_express;

use crate::edge::OriginFetcher;
use bytes::Bytes;
use skymux_proto::express::{ExpressReply, ExpressRequest};
use skymux_proto::flow::SendCredit;
use skymux_proto::{Frame, FrameType, MAX_CHUNK_LEN};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::{mpsc, watch, Notify};

const BUILD_DEADLINE: Duration = Duration::from_secs(20);
/// How long a page outlives its last reader, for a client that is changing carriers.
const RESUME_WINDOW: Duration = Duration::from_secs(30);
/// Ends a page whose reader has stopped reading. A whole page needs under a third of this at
/// 0.36 Mbps.
const MAX_PAGE_LIFETIME: Duration = Duration::from_secs(5 * 60);
/// Compressed bytes in one page, and pages in memory at once.
const MAX_PAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_PAGES: usize = 32;
/// Pages one person can have in progress, so that nobody can take them all.
const MAX_PAGES_PER_OWNER: usize = 4;
/// The start of a page that may go ahead of other traffic on the carrier.
const MAX_URGENT_BYTES: usize = 128 * 1024;

type PageId = [u8; 16];

/// Whose page it is. Not an address, because everyone on a plane may share one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Owner {
    /// The hash of a pass, which covers all of its carriers.
    Pass(String),
    /// A carrier signed in with the operator's own token or certificate.
    Carrier(u64),
}

impl Owner {
    pub(crate) fn new(pass_hash: Option<String>) -> Self {
        static NEXT_CARRIER: AtomicU64 = AtomicU64::new(0);
        pass_hash.map_or_else(
            || Self::Carrier(NEXT_CARRIER.fetch_add(1, Ordering::Relaxed)),
            Self::Pass,
        )
    }
}

pub(crate) fn too_busy() -> ExpressReply {
    ExpressReply::Failed {
        reason: "The SkyMux server is busy with other pages. Try again in a minute.".to_string(),
    }
}

pub(crate) fn reply_frame(sid: u32, reply: &ExpressReply) -> Frame {
    // Serializing strings into memory cannot fail.
    let payload = serde_json::to_vec(reply).unwrap_or_default();
    Frame::new(FrameType::EdgeResp, sid, payload)
}

#[derive(Default)]
struct PageState {
    document: Vec<u8>,
    /// Length of the part that holds the text and layout, once known.
    text_len: Option<usize>,
    /// Sent instead of a document.
    reply: Option<ExpressReply>,
    done: bool,
}

/// Where a page is built.
struct PageSink {
    page: watch::Sender<PageState>,
    owner: Owner,
    /// Ends the page to make room for another.
    evicted: Notify,
}

impl PageSink {
    fn has_room(&self, n: usize) -> bool {
        self.page.borrow().document.len() + n <= MAX_PAGE_BYTES
    }

    fn push(&self, bytes: Vec<u8>) {
        self.page
            .send_modify(|p| p.document.extend_from_slice(&bytes));
    }

    fn text_done(&self) {
        self.page
            .send_modify(|p| p.text_len = Some(p.document.len()));
    }

    /// Returns once nobody has been reading for [`RESUME_WINDOW`].
    async fn abandoned(&self) {
        loop {
            self.page.closed().await;
            tokio::time::sleep(RESUME_WINDOW).await;
            if self.page.is_closed() {
                return;
            }
        }
    }
}

/// The pages that are being built or read, for the whole relay: a client may come back on any
/// carrier, and [`MAX_PAGES`] protects the memory they all share.
static PAGES: LazyLock<Mutex<HashMap<PageId, Arc<PageSink>>>> = LazyLock::new(Mutex::default);

fn pages() -> MutexGuard<'static, HashMap<PageId, Arc<PageSink>>> {
    PAGES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether there is room for another page that satisfies `counts`, after making some if needed by
/// ending one that nobody is reading.
fn make_room(
    pages: &mut HashMap<PageId, Arc<PageSink>>,
    limit: usize,
    counts: impl Fn(&PageSink) -> bool,
) -> bool {
    if pages.values().filter(|p| counts(p)).count() < limit {
        return true;
    }
    let mut unread = pages
        .iter()
        .filter(|(_, p)| p.page.is_closed() && counts(p));
    let Some(id) = unread.next().map(|(id, _)| *id) else {
        return false;
    };
    if let Some(page) = pages.remove(&id) {
        page.evicted.notify_one();
    }
    true
}

/// Read a page that is already here, or start building it.
fn open_page(
    req: ExpressRequest,
    origin: OriginFetcher,
    owner: Owner,
) -> Result<watch::Receiver<PageState>, ExpressReply> {
    let id = req.page_id;
    let mut pages = pages();
    if let Some(page) = pages.get(&id) {
        return Ok(page.page.subscribe());
    }
    if req.offset > 0 {
        return Err(ExpressReply::Failed {
            reason: "The SkyMux server no longer has the rest of this page.".to_string(),
        });
    }
    if !make_room(&mut pages, MAX_PAGES_PER_OWNER, |p| p.owner == owner) {
        return Err(ExpressReply::Failed {
            reason: "Several pages are already loading. Try again when one is done.".to_string(),
        });
    }
    if !make_room(&mut pages, MAX_PAGES, |_| true) {
        return Err(too_busy());
    }
    let (tx, rx) = watch::channel(PageState::default());
    let sink = Arc::new(PageSink {
        page: tx,
        owner,
        evicted: Notify::new(),
    });
    pages.insert(id, sink.clone());
    drop(pages);
    tokio::spawn(async move {
        let building = async {
            let built =
                tokio::time::timeout(BUILD_DEADLINE, build::build(req, origin, &sink)).await;
            sink.page.send_modify(|page| {
                page.done = true;
                page.reply = match built {
                    Ok(built) => built.err(),
                    // Whatever text arrived is still a readable page.
                    Err(_) if page.text_len.is_some() => None,
                    Err(_) => Some(ExpressReply::Failed {
                        reason: "The page took too long to load.".to_string(),
                    }),
                };
            });
            std::future::pending::<()>().await;
        };
        tokio::select! {
            () = building => {}
            () = sink.abandoned() => {}
            // Already out of the map, where a new page may have taken this one's id.
            () = sink.evicted.notified() => return,
            () = tokio::time::sleep(MAX_PAGE_LIFETIME) => {}
        }
        self::pages().remove(&id);
    });
    Ok(rx)
}

/// One stream that carries a page, or the rest of one, to a client.
pub(crate) struct PageReader {
    pub(crate) sid: u32,
    pub(crate) hi_tx: mpsc::Sender<Frame>,
    pub(crate) lo_tx: mpsc::Sender<Frame>,
    pub(crate) credit: Arc<SendCredit>,
    pub(crate) owner: Owner,
}

impl PageReader {
    pub(crate) async fn run(self, payload: Bytes, origin: OriginFetcher) {
        let opened = match serde_json::from_slice::<ExpressRequest>(&payload) {
            Ok(req) => {
                let offset = req.offset;
                open_page(req, origin, self.owner.clone()).map(|page| (page, offset))
            }
            Err(_) => Err(ExpressReply::Failed {
                reason: "The SkyMux server could not read the request.".to_string(),
            }),
        };
        let ended = match opened {
            Ok((page, offset)) => self.send_page(page, offset).await,
            Err(reply) => Err(reply),
        };
        if let Err(reply) = ended {
            let _ = self.hi_tx.send(reply_frame(self.sid, &reply)).await;
        }
    }

    async fn send_page(
        &self,
        mut page: watch::Receiver<PageState>,
        mut offset: usize,
    ) -> Result<(), ExpressReply> {
        let mut used_lo = false;
        loop {
            // Waiting for credit first leaves the page in one place instead of in every queue.
            self.credit.ready().await;
            let (chunk, urgent) = {
                let ready = page.wait_for(|p| p.done || p.document.len() > offset).await;
                let Ok(p) = ready else { return Ok(()) };
                if let Some(reply) = &p.reply {
                    return Err(reply.clone());
                }
                let rest = p.document.get(offset..).unwrap_or_default();
                let chunk = Bytes::copy_from_slice(&rest[..rest.len().min(MAX_CHUNK_LEN)]);
                let text_len = p.text_len.unwrap_or(p.document.len());
                (chunk, offset < text_len.min(MAX_URGENT_BYTES))
            };
            // Once on the bulk queue, always there: a stream's frames must stay in order.
            used_lo |= !urgent;
            let tx = if used_lo { &self.lo_tx } else { &self.hi_tx };
            let finished = chunk.is_empty();
            let frame = if finished {
                FrameType::Fin
            } else {
                FrameType::Data
            };
            offset += chunk.len();
            self.credit.consume(chunk.len());
            if tx.send(Frame::new(frame, self.sid, chunk)).await.is_err() || finished {
                return Ok(());
            }
        }
    }
}
