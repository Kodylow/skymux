//! Receives one page from the relay.

use super::page::PageWriter;
use super::pictures::{Arriving, Picture, Pictures};
use super::sealed::{SealedError, SealedExpress, SealedPage};
use crate::config::ExpressLoader;
use crate::pack_list::Browser;
use anyhow::{bail, Result};
use bytes::Buf;
use ring::rand::{SecureRandom, SystemRandom};
use skymux_core::{CarrierPool, MuxStream, StreamEvent};
use skymux_proto::express::{
    read_picture_address, ExpressReply, ExpressRequest, COMING, DOCUMENT, REPLY,
};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::task::JoinSet;
use tokio::time::Instant;

/// Pause before asking again after a stream broke off at once.
const RETRY_PAUSE: Duration = Duration::from_millis(250);
const PICTURE_TRIES: usize = 3;
const PICTURE_PATIENCE: Duration = Duration::from_secs(30);
const MAX_PICTURE_BYTES: usize = 4 * 1024 * 1024;

/// How long to look for a relay that cannot be reached, however long the page itself may take.
const UNREACHABLE: Duration = Duration::from_secs(8);

/// Who loads the pages.
#[derive(Clone)]
pub(crate) enum ExpressRoute {
    /// The relay, which can read them.
    Relay(Arc<CarrierPool>),
    /// A sealed service behind the relay, which proves that nobody can look into it. Nothing goes
    /// to the relay instead when the proof fails.
    Sealed(Arc<SealedExpress>),
    /// The sealed service if the relay has one, and otherwise the relay. Once the relay has offered
    /// one, nothing goes to the relay instead here either.
    SealedIfOffered(Arc<CarrierPool>, Arc<SealedExpress>),
}

enum PageStream {
    Relay(MuxStream),
    Sealed(Box<SealedPage>),
}

impl ExpressRoute {
    /// The way that `loader` allows. One of `servers` keeps a sealed service ready.
    pub(crate) fn start(
        servers: &mut JoinSet<()>,
        pool: &Arc<CarrierPool>,
        loader: ExpressLoader,
    ) -> Result<Self> {
        Ok(match loader {
            ExpressLoader::Relay => Self::Relay(pool.clone()),
            ExpressLoader::Sealed(trust) => {
                let sealed = Arc::new(SealedExpress::new(pool.clone(), trust)?);
                servers.spawn(sealed.clone().keep_ready());
                Self::Sealed(sealed)
            }
            ExpressLoader::SealedIfOffered(trust) => {
                let sealed = Arc::new(SealedExpress::new(pool.clone(), trust)?);
                let (offers, waiting) = (pool.clone(), sealed.clone());
                servers.spawn(async move {
                    offers.sealed_express_offered().await;
                    waiting.keep_ready().await;
                });
                Self::SealedIfOffered(pool.clone(), sealed)
            }
        })
    }

    async fn load(&self, request: &ExpressRequest) -> Result<PageStream, SealedError> {
        let pool = match self {
            Self::Relay(pool) => pool,
            Self::SealedIfOffered(pool, _) if !pool.offers_sealed_express().await? => pool,
            Self::Sealed(sealed) | Self::SealedIfOffered(_, sealed) => {
                // Leaving out what this device has would make a repeat visit smaller, and whoever
                // carries the sealed page can see its size.
                let request = ExpressRequest {
                    known: Vec::new(),
                    // Asking for pictures one by one would show how far someone reads.
                    picture_key: None,
                    ..request.clone()
                };
                let page = sealed.load(request).await?;
                return Ok(PageStream::Sealed(page.into()));
            }
        };
        let payload = serde_json::to_vec(request).map_err(anyhow::Error::from)?;
        let stream = pool.open_express(payload.into()).await?;
        Ok(PageStream::Relay(stream))
    }

    /// Whether it is certain by now that the operator cannot read the next page.
    pub(super) fn is_sealed(&self) -> bool {
        match self {
            Self::Relay(_) => false,
            Self::Sealed(_) => true,
            Self::SealedIfOffered(pool, _) => pool.has_offered_sealed_express(),
        }
    }
}

/// Tell the relay that the browser wants the picture at `url`. `None` if it comes with `page`, or
/// if the relay cannot be reached.
pub(super) async fn ask_for_picture(
    route: &ExpressRoute,
    page: Option<[u8; 16]>,
    url: &str,
    browser: &Browser,
) -> Option<Picture> {
    if route.is_sealed() {
        return None;
    }
    let request = ExpressRequest {
        page_id: page.unwrap_or_default(),
        offset: 0,
        url: url.to_string(),
        user_agent: browser.user_agent.clone(),
        accept_language: browser.accept_language.clone(),
        is_for_later: false,
        known: Vec::new(),
        picture_key: None,
        is_picture: true,
    };
    for _ in 0..PICTURE_TRIES {
        let mut answer = Vec::new();
        if let Ok(mut stream) = route.load(&request).await {
            while let Ok(Some(event)) = tokio::time::timeout(PICTURE_PATIENCE, stream.recv()).await
            {
                match event {
                    StreamEvent::Data(chunk) => answer.extend_from_slice(&chunk),
                    StreamEvent::Fin => {
                        let (kind, picture) = answer.split_first()?;
                        return (*kind != COMING).then(|| match *kind {
                            DOCUMENT => Picture::read(picture),
                            _ => Picture::default(),
                        });
                    }
                    StreamEvent::Rst => break,
                    #[allow(unreachable_patterns)]
                    _ => {}
                }
                if answer.len() > MAX_PICTURE_BYTES {
                    return Some(Picture::default());
                }
            }
        }
        tokio::time::sleep(RETRY_PAUSE).await;
    }
    None
}

impl PageStream {
    async fn recv(&mut self) -> Option<StreamEvent> {
        match self {
            Self::Relay(stream) => stream.recv().await,
            Self::Sealed(page) => page.recv().await,
        }
    }
}

async fn is_over(arriving: Option<&Arriving<'_>>) {
    match arriving {
        Some(arriving) => arriving.is_over().await,
        None => std::future::pending().await,
    }
}

/// Answer the browser's request for the picture that `query` names.
pub(super) async fn serve_picture(
    pictures: &Pictures,
    local: &mut TcpStream,
    route: &ExpressRoute,
    query: &str,
    browser: &Browser,
) -> anyhow::Result<bool> {
    let named = pictures
        .key()
        .and_then(|key| read_picture_address(&key, query));
    let Some((name, url)) = named else {
        return Ok(false);
    };
    let place = pictures.place(name);
    let mut news = place.subscribe();
    // One that did not load may load now.
    let is_here = |p: &Option<Arc<Picture>>| p.as_ref().is_some_and(|p| !p.body.is_empty());
    let here = Some(news.borrow_and_update().clone()).filter(is_here);
    let picture = if let Some(picture) = here {
        picture
    } else {
        tokio::select! {
            biased;
            _ = news.changed() => news.borrow().clone(),
            picture = fetch_picture(pictures, route, &url, browser) => {
                if let Some(picture) = &picture {
                    place.send_replace(Some(picture.clone()));
                }
                picture
            }
        }
    };
    let Some(picture) = picture.filter(|p| !p.body.is_empty()) else {
        return Ok(false);
    };
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nCache-Control: no-store\r\n\
         Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; sandbox\r\n\
         X-Content-Type-Options: nosniff\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        picture.kind,
        picture.body.len()
    );
    local.write_all(head.as_bytes()).await?;
    local.write_all(&picture.body).await?;
    Ok(true)
}

/// Ask the relay for a picture. If it comes with its page, wait for as long as that lasts.
async fn fetch_picture(
    pictures: &Pictures,
    route: &ExpressRoute,
    url: &str,
    browser: &Browser,
) -> Option<Arc<Picture>> {
    let mut arriving = pictures.arriving.subscribe();
    loop {
        let page = *arriving.borrow_and_update();
        match ask_for_picture(route, page, url, browser).await {
            Some(picture) => return Some(picture.into()),
            None if page.is_none() => return None,
            // The page brings it, unless it ends first.
            None => arriving.wait_for(|now| *now != page).await.ok()?,
        };
    }
}

/// Receive the page into `page`, or return why there is none. The carriers share the page between
/// them, and only a relay that restarted breaks it off. Nothing new for as long as `give_up` ends
/// it, and at most [`UNREACHABLE`] while there is no connection to the relay.
pub(super) async fn receive_page(
    page: &mut PageWriter<'_>,
    route: &ExpressRoute,
    url: &str,
    browser: &Browser,
    give_up: Duration,
) -> Result<Option<ExpressReply>> {
    let mut page_id = [0; 16];
    if SystemRandom::new().fill(&mut page_id).is_err() {
        bail!("no random numbers available");
    }
    let mut request = ExpressRequest {
        page_id,
        offset: 0,
        url: url.to_string(),
        user_agent: browser.user_agent.clone(),
        accept_language: browser.accept_language.clone(),
        is_for_later: page.is_kept(),
        known: page.known_ids(&page_id),
        picture_key: page.pictures().and_then(Pictures::key),
        is_picture: false,
    };
    let arriving = page.pictures().map(|pictures| pictures.expect(page_id));
    let mut heard = Instant::now();
    let mut has_connected = false;
    while heard.elapsed() < give_up {
        let mut stream = match route.load(&request).await {
            Ok(stream) => {
                // Connecting to a sealed server can take long, and the page starts loading now.
                // Only once, or a server that hangs up on every try would never be given up.
                if !std::mem::replace(&mut has_connected, true) {
                    heard = Instant::now();
                }
                stream
            }
            Err(SealedError::NotProven(e)) => {
                // An earlier try may have reached a server that did prove itself.
                let sent = if has_connected {
                    "Loading stopped"
                } else {
                    "Nothing was sent"
                };
                let reason = format!(
                    "{sent}, because the sealed SkyMux server did not prove what it is: {e}."
                );
                return Ok((!page.cut_short().await?).then_some(ExpressReply::Failed { reason }));
            }
            Err(SealedError::Unreachable(_)) => {
                // There is no connection at all, so waiting longer is less likely to help.
                if request.offset == 0 && heard.elapsed() > UNREACHABLE.min(give_up / 4) {
                    break;
                }
                tokio::time::sleep(RETRY_PAUSE).await;
                continue;
            }
        };
        let mut kind = None;
        let mut reply = Vec::new();
        loop {
            let event = tokio::select! {
                event = tokio::time::timeout_at(heard + give_up, stream.recv()) => event,
                () = is_over(arriving.as_ref()), if page.has_all_text() => return Ok(None),
            };
            match event {
                Ok(Some(StreamEvent::Data(mut chunk))) => {
                    heard = Instant::now();
                    let kind = *kind.get_or_insert_with(|| chunk.get_u8());
                    if kind == REPLY {
                        reply.extend_from_slice(&chunk);
                    } else if !chunk.is_empty() {
                        request.offset += chunk.len();
                        page.add(&chunk).await?;
                    }
                }
                Ok(Some(StreamEvent::Fin)) if kind == Some(REPLY) => {
                    let reply = serde_json::from_slice(&reply)?;
                    return Ok((!page.cut_short().await?).then_some(reply));
                }
                Ok(Some(StreamEvent::Fin)) if kind.is_some() => return Ok(None),
                // The rest will not come this way.
                _ => break,
            }
        }
        tokio::time::sleep(RETRY_PAUSE).await;
    }
    let reason = "The SkyMux server could not be reached.".to_string();
    Ok((!page.cut_short().await?).then_some(ExpressReply::Failed { reason }))
}
