//! Receives one page from the relay.

use super::page::PageWriter;
use super::sealed::{SealedError, SealedExpress, SealedPage};
use anyhow::{bail, Result};
use bytes::Buf;
use ring::rand::{SecureRandom, SystemRandom};
use skymux_core::{CarrierPool, MuxStream, StreamEvent};
use skymux_proto::express::{ExpressReply, ExpressRequest, REPLY};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// Pause before asking again after a stream broke off at once.
const RETRY_PAUSE: Duration = Duration::from_millis(250);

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
    async fn load(&self, request: &ExpressRequest) -> Result<PageStream, SealedError> {
        let pool = match self {
            Self::Relay(pool) => pool,
            Self::SealedIfOffered(pool, _) if !pool.offers_sealed_express().await? => pool,
            Self::Sealed(sealed) | Self::SealedIfOffered(_, sealed) => {
                let page = sealed.load(request.clone()).await?;
                return Ok(PageStream::Sealed(page.into()));
            }
        };
        let payload = serde_json::to_vec(request).map_err(anyhow::Error::from)?;
        let stream = pool.open_express(payload.into()).await?;
        Ok(PageStream::Relay(stream))
    }

    /// Whether the operator will be unable to read the next page. Waits for the relay if only a
    /// connection can tell, and is `None` if there is none for some seconds.
    pub(super) async fn will_be_sealed(&self) -> Option<bool> {
        match self {
            Self::SealedIfOffered(pool, _) => pool.offers_sealed_express().await.ok(),
            Self::Relay(_) | Self::Sealed(_) => Some(self.is_sealed()),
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

impl PageStream {
    async fn recv(&mut self) -> Option<StreamEvent> {
        match self {
            Self::Relay(stream) => stream.recv().await,
            Self::Sealed(page) => page.recv().await,
        }
    }
}

/// Who the page is for, as far as the site may know.
pub(super) struct Reader {
    pub(super) user_agent: String,
    pub(super) accept_language: String,
}

/// Receive the page into `page`, or return why there is none. The carriers share the page between
/// them, and only a relay that restarted breaks it off. Nothing new for as long as `give_up` ends
/// it, or a quarter of that while the relay cannot be reached.
pub(super) async fn receive_page(
    page: &mut PageWriter<'_>,
    route: &ExpressRoute,
    url: &str,
    reader: &Reader,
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
        user_agent: reader.user_agent.clone(),
        accept_language: reader.accept_language.clone(),
        is_for_later: page.is_kept(),
        known: page.known_ids(&page_id),
    };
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
                if request.offset == 0 && heard.elapsed() > give_up / 4 {
                    break;
                }
                tokio::time::sleep(RETRY_PAUSE).await;
                continue;
            }
        };
        let mut kind = None;
        let mut reply = Vec::new();
        loop {
            match tokio::time::timeout_at(heard + give_up, stream.recv()).await {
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
