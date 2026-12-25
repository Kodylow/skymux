//! Receives one page from the relay.

use super::page::PageWriter;
use super::pictures::{PageId, Picture, Pictures};
use super::sealed::{SealedError, SealedExpress, SealedPage};
use crate::config::ExpressLoader;
use crate::pack_list::Browser;
use anyhow::{bail, ensure, Context, Result};
use bytes::Buf;
use ring::rand::{SecureRandom, SystemRandom};
use skymux_core::{CarrierPool, MuxStream, StreamEvent};
use skymux_proto::express::{read_picture_address, ExpressReply, ExpressRequest, REPLY};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::task::JoinSet;
use tokio::time::Instant;

/// Pause before asking again after a stream broke off at once.
const RETRY_PAUSE: Duration = Duration::from_millis(250);

/// How long to look for a relay that cannot be reached, however long the page itself may take.
const UNREACHABLE: Duration = Duration::from_secs(8);

/// How long to wait for the next part of an answer from the relay.
const ANSWER_WITHIN: Duration = Duration::from_secs(90);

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

    /// Whether SkyMux adds a second network, such as mobile data, to the Wi-Fi now.
    pub(super) fn uses_extra_network(&self) -> bool {
        match self {
            Self::Relay(pool) | Self::SealedIfOffered(pool, _) => pool.uses_extra_network(),
            // Loads nothing ahead.
            Self::Sealed(_) => false,
        }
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

    /// Returns once the relay can be reached.
    pub(crate) async fn connected(&self) {
        match self {
            Self::Relay(pool) | Self::SealedIfOffered(pool, _) => pool.connected().await,
            Self::Sealed(sealed) => sealed.connected().await,
        }
    }

    /// Start a video. `None` if the pages come from a sealed server, which has no player.
    pub(super) async fn play(&self, request: &ExpressRequest) -> Result<Option<MuxStream>> {
        self.tell_relay(serde_json::to_vec(request)?).await
    }

    /// Send the relay a request that it can read. `None` if a sealed server is in its place.
    pub(crate) async fn tell_relay(&self, request: Vec<u8>) -> Result<Option<MuxStream>> {
        let pool = match self {
            Self::Relay(pool) => pool,
            Self::SealedIfOffered(pool, _) if !pool.offers_sealed_express().await? => pool,
            Self::Sealed(_) | Self::SealedIfOffered(..) => return Ok(None),
        };
        Ok(Some(pool.open_express(request.into()).await?))
    }

    /// Send the relay a request that it can read, and wait for the whole answer.
    pub(crate) async fn ask_relay(&self, request: Vec<u8>, max: usize) -> Result<Vec<u8>> {
        let sent = self.tell_relay(request).await?;
        let mut stream = sent.context("A sealed SkyMux server can't do this yet.")?;
        let mut answer = Vec::new();
        loop {
            match tokio::time::timeout(ANSWER_WITHIN, stream.recv()).await? {
                Some(StreamEvent::Data(chunk)) => {
                    ensure!(answer.len() + chunk.len() <= max, "the answer is too long");
                    answer.extend_from_slice(&chunk);
                }
                Some(StreamEvent::Fin) => return Ok(answer),
                _ => bail!("the connection to the SkyMux server broke"),
            }
        }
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

/// Tell the relay that the browser wants the picture with this name now, if `page` has it.
async fn ask_for_picture(route: &ExpressRoute, page: PageId, name: u64) {
    if route.is_sealed() {
        return;
    }
    let request = ExpressRequest {
        page_id: page,
        offset: 0,
        url: String::new(),
        user_agent: String::new(),
        accept_language: String::new(),
        is_for_later: false,
        ahead: Vec::new(),
        known: Vec::new(),
        picture_key: None,
        wanted_picture: Some(name),
        plays_video: false,
    };
    if let Ok(mut stream) = route.load(&request).await {
        // Nothing follows but the end. If it gets lost, the picture still comes in its turn.
        stream.recv().await;
    }
}

impl PageStream {
    async fn recv(&mut self) -> Option<StreamEvent> {
        match self {
            Self::Relay(stream) => stream.recv().await,
            Self::Sealed(page) => page.recv().await,
        }
    }
}

/// Answer the browser's request for the picture that `query` names. It waits for the pages that are
/// still arriving, and never makes anyone load a picture: a website could then find out when a style
/// of its own asks for one, such as when the pointer moves over something.
pub(super) async fn serve_picture(
    pictures: &Pictures,
    local: &mut TcpStream,
    route: &ExpressRoute,
    query: &str,
) -> anyhow::Result<bool> {
    let key = pictures.key();
    let named = key.and_then(|key| read_picture_address(&key, query));
    let Some(name) = named else {
        return Ok(false);
    };
    let place = pictures.place(name);
    let mut news = place.subscribe();
    let is_here = |p: &Option<Arc<Picture>>| p.as_ref().is_some_and(|p| !p.body.is_empty());
    let mut arriving = pictures.arriving.subscribe();
    let pages = arriving.borrow_and_update().clone();
    if !is_here(&news.borrow_and_update()) {
        tokio::select! {
            _ = news.changed() => {}
            () = async {
                let mut asks = JoinSet::new();
                for page in pages.iter().copied() {
                    let route = route.clone();
                    asks.spawn(async move { ask_for_picture(&route, page, name).await });
                }
                // Fails only without a sender, which is here.
                let _ = arriving.wait_for(|now| now.is_disjoint(&pages)).await;
            } => {}
        }
    }
    let picture = place.borrow().clone();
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
        ahead: page.ahead(),
        known: page.known_ids(&page_id),
        picture_key: page.picture_key(),
        wanted_picture: None,
        plays_video: false,
    };
    let _arriving = page.pictures().map(|pictures| pictures.expect(page_id));
    // Only now, or the browser could ask for a picture before anyone expects it.
    page.show_early().await?;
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
                () = page.reader_left() => return Ok(None),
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
