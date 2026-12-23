//! Express pages: load a page here on the ground, where a round trip costs milliseconds, and send
//! one self-contained document across the satellite. The wire format is in `skymux_proto::express`.
//!
//! The text, layout and image slots go first, then the images, so reading can start after a single
//! round trip. Scripts, frames, web fonts and unused CSS are left out.
//!
//! Each page is built once into memory by a task of its own, and streams read from there. A client
//! whose stream broke off reads on from where it was.

mod answers;
#[cfg_attr(not(target_os = "linux"), path = "no_browser.rs")]
mod browser;
mod build;
mod cpu;
mod css;
mod described;
mod forms;
mod html;
mod images;
mod loader;
mod pictures;
mod pieces;
mod sink;
mod sources;
#[cfg(test)]
mod tests;

pub use browser::prepare as prepare_express;

use crate::edge::OriginFetcher;
use crate::owner::Owner;
use crate::session::RelayStream;
use anyhow::{ensure, Result};
use bytes::Bytes;
use sink::{PageSink, PageState, MAX_UNREAD};
use skymux_proto::express::{ExpressReply, ExpressRequest, COMING, DOCUMENT, REPLY};
use skymux_proto::session::SendHalf;
use skymux_proto::{Frame, MAX_CHUNK_LEN};
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;
use tokio::sync::{watch, Semaphore};

const BUILD_DEADLINE: Duration = Duration::from_secs(20);
/// Ends a page whose reader has stopped reading. A whole page needs under a third of this at
/// 0.36 Mbps.
const MAX_PAGE_LIFETIME: Duration = Duration::from_secs(5 * 60);
/// Pages in memory at once.
const MAX_PAGES: usize = 32;
/// Pages one person can have in progress, so that nobody can take them all.
const MAX_PAGES_PER_OWNER: usize = 4;
/// Pictures being loaded at once. More wait their turn.
const MAX_PICTURES: usize = 64;
/// A browser asks for about six at once, for each page that is loading.
const MAX_PICTURES_PER_OWNER: usize = 16;

type PageId = [u8; 16];

fn too_busy() -> ExpressReply {
    ExpressReply::Failed {
        reason: "The SkyMux server is busy with other pages. Try again in a minute.".to_string(),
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
) -> Result<(Arc<PageSink>, watch::Receiver<PageState>), ExpressReply> {
    let id = req.page_id;
    let mut pages = pages();
    if let Some(page) = pages.get(&id) {
        return Ok((page.clone(), page.page.subscribe()));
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
    let (sink, rx) = PageSink::new(owner);
    let sink = Arc::new(sink);
    let opened = sink.clone();
    pages.insert(id, sink.clone());
    drop(pages);
    tokio::spawn(async move {
        let building = async {
            let built =
                tokio::time::timeout(BUILD_DEADLINE, build::build(req, origin, &sink)).await;
            // The pictures go at the pace of the link, however slow.
            let built = match built {
                Ok(Ok(Some(pictures))) => {
                    pictures.send(&sink).await;
                    Ok(Ok(()))
                }
                Ok(built) => Ok(built.map(|_| ())),
                Err(late) => Err(late),
            };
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
    Ok((opened, rx))
}

/// The way back to a reader.
pub(crate) trait Answer: Send {
    /// Waits until there is room for more.
    fn ready(&mut self) -> impl Future<Output = ()> + Send;
    /// Waits until at most `left` bytes have not been sent.
    fn nearly_sent(&mut self, left: usize) -> impl Future<Output = ()> + Send;
    fn write(&mut self, bytes: Bytes) -> impl Future<Output = Result<()>> + Send;
}

impl Answer for &SendHalf {
    async fn ready(&mut self) {
        SendHalf::ready(self).await;
    }

    async fn nearly_sent(&mut self, left: usize) {
        SendHalf::nearly_sent(self, left).await;
    }

    async fn write(&mut self, bytes: Bytes) -> Result<()> {
        SendHalf::write(self, bytes)
    }
}

/// Answers one request for a page, or for the rest of one. Fails if the document broke off. The
/// client hears why when it asks for the rest.
pub(crate) async fn answer(
    mut out: impl Answer,
    request: ExpressRequest,
    origin: OriginFetcher,
    owner: Owner,
) -> Result<()> {
    let offset = request.offset;
    match open_page(request, origin, owner) {
        Ok((sink, page)) => send_page(&mut out, &sink, page, offset).await,
        Err(reply) => send_reply(&mut out, &reply).await,
    }
}

/// Answers a request that arrived in a frame.
pub(crate) async fn serve(
    stream: Arc<RelayStream>,
    request: Bytes,
    origin: OriginFetcher,
    owner: Owner,
) {
    let mut out = &stream.send;
    let request = serde_json::from_slice::<ExpressRequest>(&request);
    stream.send.mark_as_page();
    let sent = if !origin.config.express_pages {
        send_reply(&mut out, &ExpressReply::TurnedOff).await
    } else if let Ok(request) = request {
        if request.is_picture {
            send_picture(&mut out, request, origin, owner).await
        } else {
            answer(out, request, origin, owner).await
        }
    } else {
        let reason = "The SkyMux server could not read the request.".to_string();
        send_reply(&mut out, &ExpressReply::Failed { reason }).await
    };
    if sent.is_ok() {
        stream.send.finish();
        stream.send.finished().await;
    } else {
        stream.send.drained().await;
        stream.control(Frame::rst(stream.id));
    }
}

/// The owner's places for loading pictures.
fn picture_places(owner: Owner) -> Arc<Semaphore> {
    static PLACES: LazyLock<Mutex<HashMap<Owner, Weak<Semaphore>>>> = LazyLock::new(Mutex::default);
    let mut places = PLACES.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(theirs) = places.get(&owner).and_then(Weak::upgrade) {
        return theirs;
    }
    places.retain(|_, theirs| theirs.strong_count() > 0);
    let theirs = Arc::new(Semaphore::new(MAX_PICTURES_PER_OWNER));
    places.insert(owner, Arc::downgrade(&theirs));
    theirs
}

async fn send_picture(
    out: &mut impl Answer,
    request: ExpressRequest,
    origin: OriginFetcher,
    owner: Owner,
) -> Result<()> {
    let page = pages().get(&request.page_id).cloned();
    if page.is_some_and(|page| page.owner == owner && page.ask(&request.url)) {
        return out.write(Bytes::from_static(&[COMING])).await;
    }
    static PLACES: Semaphore = Semaphore::const_new(MAX_PICTURES);
    let theirs = picture_places(owner);
    // Their own limit first, so that nobody waits in the shared line more than sixteen times.
    let places = (theirs.acquire().await?, PLACES.acquire().await?);
    let picture = build::picture(request, origin).await.unwrap_or_default();
    drop(places);
    let answer = Bytes::from([&[DOCUMENT], &picture[..]].concat());
    for start in (0..answer.len()).step_by(MAX_CHUNK_LEN) {
        out.ready().await;
        out.write(answer.slice(start..answer.len().min(start + MAX_CHUNK_LEN)))
            .await?;
    }
    Ok(())
}

async fn send_reply(out: &mut impl Answer, reply: &ExpressReply) -> Result<()> {
    let mut answer = vec![REPLY];
    serde_json::to_writer(&mut answer, reply)?;
    out.write(answer.into()).await
}

async fn send_page(
    out: &mut impl Answer,
    sink: &PageSink,
    mut page: watch::Receiver<PageState>,
    mut offset: usize,
) -> Result<()> {
    let mut started = false;
    loop {
        // Waiting for room first leaves the page in one place instead of in every queue.
        out.ready().await;
        if sink.is_choosing(offset) {
            out.nearly_sent(MAX_UNREAD).await;
        }
        let next = {
            let ready = page.wait_for(|p| p.done || p.document.len() > offset);
            let p = ready.await?;
            if let Some(reply) = &p.reply {
                ensure!(!started, "the page could not be finished");
                Err(reply.clone())
            } else {
                let rest = p.document.get(offset..).unwrap_or_default();
                let chunk = &rest[..rest.len().min(MAX_CHUNK_LEN - 1)];
                offset += chunk.len();
                Ok(if started {
                    Bytes::copy_from_slice(chunk)
                } else {
                    [&[DOCUMENT], chunk].concat().into()
                })
            }
        };
        let chunk = match next {
            Ok(chunk) => chunk,
            Err(reply) => return send_reply(out, &reply).await,
        };
        let finished = chunk.len() <= usize::from(!started);
        started = true;
        out.write(chunk).await?;
        sink.read.send_replace(offset);
        if finished {
            return Ok(());
        }
    }
}
