//! Receives one page from the relay.

use super::page::PageWriter;
use anyhow::{bail, Result};
use bytes::{Buf, Bytes};
use ring::rand::{SecureRandom, SystemRandom};
use skymux_core::{CarrierPool, StreamEvent};
use skymux_proto::express::{ExpressReply, ExpressRequest, REPLY};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// Pause before asking again after a stream broke off at once.
const RETRY_PAUSE: Duration = Duration::from_millis(250);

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
    pool: &Arc<CarrierPool>,
    url: &str,
    reader: &Reader,
    known: Vec<u64>,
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
        known,
    };
    let mut heard = Instant::now();
    while heard.elapsed() < give_up {
        let payload = Bytes::from(serde_json::to_vec(&request)?);
        let Ok(mut stream) = pool.open_express(payload).await else {
            // There is no connection at all, so waiting longer is less likely to help.
            if request.offset == 0 && heard.elapsed() > give_up / 4 {
                break;
            }
            tokio::time::sleep(RETRY_PAUSE).await;
            continue;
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
