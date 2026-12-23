//! Shares one page out between the streams that carry it.
//!
//! A connection that has been idle starts slowly and needs several round trips to reach the speed
//! of the link. Eight of them start eight times as fast, which at 600 ms a round trip is most of
//! the time that a small page takes.

use super::{open_page, reply_frame, OpenPage, Owner, PageState};
use crate::edge::OriginFetcher;
use bytes::Bytes;
use skymux_proto::express::{Chunk, ExpressReply, ExpressRequest};
use skymux_proto::flow::SendCredit;
use skymux_proto::{Frame, FrameType};
use std::ops::Range;
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex};

/// Small enough that the first round trip's worth of data is shared between all lanes.
const CHUNK_LEN: usize = 8 * 1024;
/// The start of a page that may go ahead of other traffic on the carrier.
const MAX_URGENT_BYTES: usize = 128 * 1024;
/// Everything before this has been given to a lane. The lock is fair, so lanes that wait for it take
/// turns.
#[derive(Default)]
pub(super) struct Handout(Mutex<usize>);

/// What lies between the parts in `have` and before `end`, in chunks.
fn gaps(have: &[Range<usize>], end: usize) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut at = 0;
    for part in have.iter().chain([&(end..end)]) {
        while at < part.start.min(end) {
            let next = (at + CHUNK_LEN).min(part.start).min(end);
            found.push(at..next);
            at = next;
        }
        at = at.max(part.end);
    }
    found
}

/// One stream that carries its share of a page to a client.
pub(crate) struct Lane {
    pub(crate) sid: u32,
    pub(crate) hi_tx: mpsc::Sender<Frame>,
    pub(crate) lo_tx: mpsc::Sender<Frame>,
    pub(crate) credit: Arc<SendCredit>,
    pub(crate) owner: Owner,
}

impl Lane {
    pub(crate) async fn run(self, payload: Bytes, origin: OriginFetcher) {
        let opened = match serde_json::from_slice::<ExpressRequest>(&payload) {
            Ok(req) => {
                let have = req.have.clone();
                open_page(req, origin, self.owner.clone()).map(|page| (page, have))
            }
            Err(_) => Err(ExpressReply::Failed {
                reason: "The SkyMux server could not read the request.".to_string(),
            }),
        };
        let ended = match opened {
            Ok((page, have)) => self.send_page(page, have).await,
            Err(reply) => Err(reply),
        };
        if let Err(reply) = ended {
            let _ = self.hi_tx.send(reply_frame(self.sid, &reply)).await;
        }
    }

    /// Returns when there is nothing left to send, or the carrier is gone.
    async fn send_page(
        &self,
        mut page: OpenPage,
        have: Option<Vec<Range<usize>>>,
    ) -> Result<(), ExpressReply> {
        let handout = &page.sink.handout.0;
        if let Some(have) = have {
            let given = *handout.lock().await;
            for gap in gaps(&have, given) {
                let bytes = copy(&page.state.borrow(), gap.clone());
                if !self.send(gap.start, bytes, false).await {
                    return Ok(());
                }
            }
        }
        loop {
            self.credit.ready().await;
            // Whoever holds this waits for the next bytes while the other lanes queue behind it.
            let mut next = handout.lock().await;
            let at = *next;
            let ready = page.state.wait_for(|p| p.done || p.document.len() > at);
            let (bytes, urgent) = {
                let Ok(p) = ready.await else { return Ok(()) };
                if let Some(reply) = &p.reply {
                    return Err(reply.clone());
                }
                let text_len = p.text_len.unwrap_or(p.document.len());
                let end = p.document.len().min(at + CHUNK_LEN);
                (copy(&p, at..end), at < text_len.min(MAX_URGENT_BYTES))
            };
            *next += bytes.len();
            drop(next);
            // Every lane ends with an empty chunk, so the length survives losing a carrier.
            let finished = bytes.is_empty();
            if !self.send(at, bytes, urgent).await || finished {
                return Ok(());
            }
        }
    }

    async fn send(&self, offset: usize, bytes: Bytes, urgent: bool) -> bool {
        let payload = Chunk::encode(offset, &bytes);
        self.credit.ready().await;
        self.credit.consume(payload.len());
        let tx = if urgent { &self.hi_tx } else { &self.lo_tx };
        let frame = Frame::new(FrameType::Data, self.sid, payload);
        tx.send(frame).await.is_ok()
    }
}

/// Empty if the page has no such part.
fn copy(page: &PageState, range: Range<usize>) -> Bytes {
    Bytes::copy_from_slice(page.document.get(range).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::single_range_in_vec_init, clippy::reversed_empty_ranges)]
    fn gaps_cover_exactly_what_is_missing() {
        assert_eq!(gaps(&[], 0), []);
        assert_eq!(
            gaps(&[], CHUNK_LEN + 1),
            [0..CHUNK_LEN, CHUNK_LEN..CHUNK_LEN + 1]
        );
        assert_eq!(gaps(&[0..5, 9..12], 20), [5..9, 12..20]);
        assert_eq!(gaps(&[0..5, 9..30], 20), [5..9]);
        // Hostile input: overlapping, reversed and out of order.
        let odd = [7..3, 2..usize::MAX, 0..1];
        assert_eq!(gaps(&odd, 10), [0..7]);
    }
}
