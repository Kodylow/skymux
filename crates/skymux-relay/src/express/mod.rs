//! Express pages: load a page here on the ground, where a round trip costs milliseconds, and send
//! one self-contained document across the satellite. The wire format is in `skymux_proto::express`.
//!
//! The text, layout and image slots go first, then the images, so reading can start after a single
//! round trip. Scripts, frames, web fonts and unused CSS are left out.
//!
//! Each page is built once into memory by a task of its own, and streams read from there. A client
//! whose stream broke off reads on from where it was.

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
use crate::session::RelayStream;
use anyhow::{ensure, Result};
use bytes::Bytes;
use skymux_proto::express::{ExpressReply, ExpressRequest, DOCUMENT, REPLY};
use skymux_proto::session::SendHalf;
use skymux_proto::{Frame, MAX_CHUNK_LEN};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::{watch, Notify};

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

type PageId = [u8; 16];

/// Whose page it is. Not an address, because everyone on a plane may share one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Owner {
    /// The hash of a pass, which covers all of its carriers.
    Pass(String),
    /// A device signed in with the operator's own token or certificate.
    Session(u64),
}

fn too_busy() -> ExpressReply {
    ExpressReply::Failed {
        reason: "The SkyMux server is busy with other pages. Try again in a minute.".to_string(),
    }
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

/// Answers one request for a page, or for the rest of one.
pub(crate) async fn serve(
    stream: Arc<RelayStream>,
    request: Bytes,
    origin: OriginFetcher,
    owner: Owner,
) {
    stream.send.mark_as_page();
    let page = if !origin.config.express_pages {
        Err(ExpressReply::TurnedOff)
    } else {
        match serde_json::from_slice::<ExpressRequest>(&request) {
            Ok(req) => {
                let offset = req.offset;
                open_page(req, origin, owner).map(|page| (page, offset))
            }
            Err(_) => Err(ExpressReply::Failed {
                reason: "The SkyMux server could not read the request.".to_string(),
            }),
        }
    };
    let sent = match page {
        Ok((page, offset)) => send_page(&stream.send, page, offset).await,
        Err(reply) => send_reply(&stream.send, &reply),
    };
    if sent.is_ok() {
        stream.send.finish();
        stream.send.finished().await;
    } else {
        // The document broke off. The client hears why when it asks for the rest.
        stream.send.drained().await;
        stream.control(Frame::rst(stream.id));
    }
}

fn send_reply(send: &SendHalf, reply: &ExpressReply) -> Result<()> {
    let mut answer = vec![REPLY];
    serde_json::to_writer(&mut answer, reply)?;
    send.write(answer.into())
}

async fn send_page(
    send: &SendHalf,
    mut page: watch::Receiver<PageState>,
    mut offset: usize,
) -> Result<()> {
    let mut started = false;
    loop {
        // Waiting for room first leaves the page in one place instead of in every queue.
        send.ready().await;
        let chunk = {
            let ready = page.wait_for(|p| p.done || p.document.len() > offset);
            let p = ready.await?;
            if let Some(reply) = &p.reply {
                ensure!(!started, "the page could not be finished");
                return send_reply(send, reply);
            }
            let rest = p.document.get(offset..).unwrap_or_default();
            let chunk = &rest[..rest.len().min(MAX_CHUNK_LEN - 1)];
            offset += chunk.len();
            if started {
                Bytes::copy_from_slice(chunk)
            } else {
                [&[DOCUMENT], chunk].concat().into()
            }
        };
        let finished = chunk.len() <= usize::from(!started);
        started = true;
        send.write(chunk)?;
        if finished {
            return Ok(());
        }
    }
}
