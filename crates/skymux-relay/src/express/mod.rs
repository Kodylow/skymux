//! Express pages: load a page here on the ground, where a round trip costs milliseconds, and send
//! one self-contained document across the satellite. The wire format is in `skymux_proto::express`.
//!
//! The text, layout and image slots go first, then the images, so reading can start after a single
//! round trip. Scripts, frames, web fonts and unused CSS are left out. The text doesn't wait long for
//! stylesheets: what comes late follows it as another style.
//!
//! Each page is built once into memory by a task of its own, and streams read from there. A client
//! whose stream broke off reads on from where it was.

mod ahead;
mod answers;
#[cfg_attr(not(target_os = "linux"), path = "no_browser.rs")]
mod browser;
mod build;
mod css;
mod described;
mod forms;
mod html;
mod images;
#[cfg(target_os = "linux")]
mod jail;
mod loader;
mod picture_loads;
mod pictures;
mod pieces;
#[cfg_attr(not(target_os = "linux"), path = "no_player.rs")]
mod player;
mod reply;
mod sink;
mod sources;
mod styles;
#[cfg(test)]
mod tests;
mod text_length;
mod videos;
mod website;

use crate::config::RelayConfig;
use crate::edge::OriginFetcher;
use crate::owner::Owner;
use crate::session::RelayStream;
use anyhow::{ensure, Result};
use bytes::Bytes;
pub(crate) use reply::Answer;
use reply::{send_reply, too_busy};
use sink::{PageSink, PageState, MAX_UNREAD};
use skymux_proto::express::{ExpressReply, ExpressRequest, DOCUMENT};
use skymux_proto::Purpose;
use skymux_proto::{Frame, MAX_CHUNK_LEN};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::watch;

/// Ends a page whose reader has stopped reading. A whole page needs under a third of this at
/// 0.36 Mbps.
const MAX_PAGE_LIFETIME: Duration = Duration::from_secs(5 * 60);
/// Pages in memory at once.
const MAX_PAGES: usize = 32;
/// Pages one person can have in progress, so that nobody can take them all.
const MAX_PAGES_PER_OWNER: usize = 4;
/// The same for all visitors of the website together, which leaves most places to people with a
/// device or a pass.
const MAX_PAGES_OF_VISITORS: usize = 12;

type PageId = [u8; 16];

/// Check the programs that Express uses, and take those that do not work here out of the settings.
/// Call this once, before the relay starts.
pub async fn prepare_express(config: RelayConfig) -> RelayConfig {
    player::prepare(browser::prepare(config).await).await
}

/// The pages that are being built or read, for the whole relay: a client may come back on any
/// carrier, and [`MAX_PAGES`] protects the memory they all share.
static PAGES: LazyLock<Mutex<HashMap<PageId, Arc<PageSink>>>> = LazyLock::new(Mutex::default);

fn pages() -> MutexGuard<'static, HashMap<PageId, Arc<PageSink>>> {
    PAGES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether there is room for another page that satisfies `counts`, after making some if needed by
/// ending one that nobody is reading. That is the oldest, because the reader of a newer one may only
/// have lost its connection and be on the way back.
fn make_room(
    pages: &mut HashMap<PageId, Arc<PageSink>>,
    limit: usize,
    counts: impl Fn(&PageSink) -> bool,
) -> bool {
    if pages.values().filter(|p| counts(p)).count() < limit {
        return true;
    }
    let unread = pages
        .iter()
        .filter(|(_, p)| p.page.is_closed() && counts(p));
    let oldest = unread.min_by_key(|(_, p)| p.started);
    let Some(id) = oldest.map(|(id, _)| *id) else {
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
    home: Option<String>,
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
    let most = match owner {
        Owner::Visitors => MAX_PAGES_OF_VISITORS,
        _ => MAX_PAGES_PER_OWNER,
    };
    if !make_room(&mut pages, most, |p| p.owner == owner) {
        if owner == Owner::Visitors {
            return Err(too_busy());
        }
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
    let is_ahead = !req.ahead.is_empty();
    pages.insert(id, sink.clone());
    drop(pages);
    tokio::spawn(async move {
        let building = async {
            if is_ahead {
                ahead::build(req, origin, &sink).await;
                sink.page.send_modify(|page| page.done = true);
                return std::future::pending::<()>().await;
            }
            let built = tokio::time::timeout(
                build::BUILD_DEADLINE,
                build::build(req, origin, &sink, home),
            )
            .await;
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
            () = sink.abandoned(is_ahead) => {}
            // Already out of the map, where a new page may have taken this one's id.
            () = sink.evicted.notified() => return,
            () = tokio::time::sleep(MAX_PAGE_LIFETIME) => {}
        }
        self::pages().remove(&id);
    });
    Ok((opened, rx))
}

/// Answers one request for a page, or for the rest of one. Fails if the document broke off. The
/// client hears why when it asks for the rest.
///
/// `home` is where links and searches go for a reader who has no client: an address on this relay.
pub(crate) async fn answer(
    mut out: impl Answer,
    request: ExpressRequest,
    origin: OriginFetcher,
    owner: Owner,
    home: Option<String>,
) -> Result<()> {
    let offset = request.offset;
    match open_page(request, origin, owner, home) {
        Ok((sink, page)) => send_page(&mut out, &sink, page, offset).await,
        Err(reply) => send_reply(&mut out, &reply).await,
    }
}

/// What the stream with this request is for.
pub(crate) fn purpose(request: &[u8]) -> Purpose {
    match serde_json::from_slice::<ExpressRequest>(request) {
        Ok(request) if !request.ahead.is_empty() => Purpose::Background,
        _ => Purpose::Ordinary,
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
    let plays = matches!(&request, Ok(request) if request.plays_video);
    let is_ahead = matches!(&request, Ok(request) if !request.ahead.is_empty());
    if !plays && !is_ahead {
        stream.send.mark_as_page();
    }
    let sent = if !origin.config.express_pages {
        send_reply(&mut out, &ExpressReply::TurnedOff).await
    } else if let Ok(request) = request {
        if let Some(name) = request.wanted_picture {
            let page = pages().get(&request.page_id).cloned();
            if let Some(page) = page.filter(|page| page.owner == owner) {
                page.ask(name);
            }
            Ok(())
        } else if plays {
            player::play(out, request, origin, owner).await
        } else {
            answer(out, request, origin, owner, None).await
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
