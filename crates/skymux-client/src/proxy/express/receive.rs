//! Receives one page over several carriers at once.

use super::chunks::Chunks;
use super::page::PageWriter;
use super::Reader;
use anyhow::{bail, Result};
use bytes::Bytes;
use ring::rand::{SecureRandom, SystemRandom};
use skymux_core::{CarrierPool, MuxStream, StreamEvent};
use skymux_proto::express::{Chunk, ExpressReply, ExpressRequest};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::Instant;

/// The most carriers that share a page between them.
const MAX_LANES: usize = 8;
/// Carriers to use for the next page. On a very slow link, eight of them starting at once lose
/// each other's packets, so this follows the speed of the last page.
static LANES: AtomicUsize = AtomicUsize::new(MAX_LANES);
/// What a connection sends in its first round trip.
const FIRST_FLIGHT: f64 = 14_000.0;
/// A satellite round trip. On a shorter one, using a few carriers too many does no harm.
const ROUND_TRIP_SECS: f64 = 0.6;
/// Less than this says little about the speed of the link.
const MIN_MEASURED_BYTES: usize = 64 * 1024;
/// Longer than the relay takes to give up on a page.
const BUILD_PATIENCE: Duration = Duration::from_secs(25);
/// The least silence that shows a connection is stuck, once the relay has sent everything. What it
/// holds is then asked for on one that has finished.
const MIN_TAIL_PATIENCE: Duration = Duration::from_millis(250);
/// Patience after the first such request, longer than any round trip. It doubles each time.
const REPEAT_PATIENCE: Duration = Duration::from_millis(1500);
/// Pause before looking again for a carrier when there was none.
const REOPEN_PAUSE: Duration = Duration::from_millis(250);

type LaneEvent = (usize, Option<StreamEvent>);

/// The streams that bring one page. Dropping them tells the relay to stop.
struct Lanes {
    tasks: JoinSet<()>,
    tx: mpsc::Sender<LaneEvent>,
    rx: mpsc::Receiver<LaneEvent>,
    /// The carriers of the streams that may still bring something.
    open: Vec<usize>,
}

impl Lanes {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel(MAX_LANES);
        Self {
            tasks: JoinSet::new(),
            tx,
            rx,
            open: Vec::new(),
        }
    }

    fn add(&mut self, mut stream: MuxStream) {
        let id = stream.carrier_id();
        self.open.push(id);
        let tx = self.tx.clone();
        self.tasks.spawn(async move {
            loop {
                let event = stream.recv().await;
                let event = event.filter(|e| !matches!(e, StreamEvent::Fin | StreamEvent::Rst));
                let more = matches!(event, Some(StreamEvent::Data(_)));
                if tx.send((id, event)).await.is_err() || !more {
                    return;
                }
            }
        });
    }

    fn close(&mut self, id: usize) {
        if let Some(at) = self.open.iter().position(|open| *open == id) {
            self.open.swap_remove(at);
        }
    }

    /// The next event of any stream, with its carrier. It is `None` when the stream is lost, and
    /// only `Data` leaves the stream open.
    async fn next(&mut self) -> LaneEvent {
        // `self.tx` keeps the channel open.
        self.rx.recv().await.unwrap_or_default()
    }
}

/// Enough carriers to fill a link in the first round trip, if it brought `bytes` in `took`.
fn lanes_for(bytes: usize, took: Duration) -> usize {
    let in_flight = bytes as f64 / took.as_secs_f64() * ROUND_TRIP_SECS;
    ((in_flight / FIRST_FLIGHT) as usize).clamp(1, MAX_LANES)
}

/// Receive the page into `page`, or return why there is none. What is lost with a carrier comes
/// again over another one. Nothing new for as long as `give_up` ends it, or a quarter of that while
/// the relay cannot be reached.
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
        have: None,
        url: url.to_string(),
        user_agent: reader.user_agent.clone(),
        accept_language: reader.accept_language.clone(),
        is_for_later: page.is_kept(),
        known,
    };
    let mut chunks = Chunks::default();
    let mut lanes = Lanes::new();
    let mut heard = Instant::now();
    let mut asked = heard;
    let mut first_heard = None;
    let mut heard_count = 0;
    let mut heard_bytes = 0;
    let mut repeats = 0;
    // Naming what is known makes a long request for a short answer, so one carrier does.
    let mut ask = if request.known.is_empty() {
        LANES.load(Ordering::Relaxed)
    } else {
        1
    };
    let mut refusal = None;
    while heard.elapsed() < give_up {
        if ask > 0 {
            let payload = Bytes::from(serde_json::to_vec(&request)?);
            match pool.open_express(payload, ask, &lanes.open).await {
                Ok(streams) => streams.into_iter().for_each(|s| lanes.add(s)),
                // There is no connection at all, so waiting longer is less likely to help.
                Err(_) if first_heard.is_none() && heard.elapsed() > give_up / 4 => break,
                Err(_) if lanes.open.is_empty() => {
                    tokio::time::sleep(REOPEN_PAUSE).await;
                    continue;
                }
                Err(_) => {}
            }
            asked = Instant::now();
            ask = 0;
        }
        let patience = match first_heard {
            Some(first) if chunks.knows_length() && repeats == 0 => {
                // Chunks are further apart on a slower link.
                let usual: Duration = heard.duration_since(first) / heard_count;
                (usual * 8).clamp(MIN_TAIL_PATIENCE, REPEAT_PATIENCE)
            }
            Some(_) if chunks.knows_length() => REPEAT_PATIENCE * (1 << (repeats - 1).min(4)),
            _ => BUILD_PATIENCE,
        };
        let event = tokio::time::timeout_at(heard.max(asked) + patience, lanes.next()).await;
        match event {
            Ok((id, Some(StreamEvent::Data(payload)))) => {
                let Some(chunk) = Chunk::decode(&payload) else {
                    bail!("malformed express chunk");
                };
                if chunk.bytes.is_empty() {
                    lanes.close(id);
                }
                let len = chunk.bytes.len();
                if chunks.add(chunk)? {
                    heard = Instant::now();
                    if first_heard.is_some() {
                        heard_bytes += len;
                    }
                    first_heard.get_or_insert(heard);
                    heard_count += 1;
                    while let Some(bytes) = chunks.take() {
                        page.add(&bytes).await?;
                    }
                    if chunks.is_complete() {
                        let took = first_heard.map_or(Duration::ZERO, |first| heard - first);
                        if heard_bytes >= MIN_MEASURED_BYTES {
                            LANES.store(lanes_for(heard_bytes, took), Ordering::Relaxed);
                        }
                        return Ok(None);
                    }
                }
                continue;
            }
            Ok((id, Some(StreamEvent::EdgeResp(reply)))) => {
                lanes.close(id);
                refusal = Some(serde_json::from_slice(&reply)?);
                // One carrier may be full while the others bring the page.
                if lanes.open.is_empty() {
                    break;
                }
                continue;
            }
            Ok((id, _)) => lanes.close(id),
            Err(_) => repeats += 1,
        }
        // One stream brings everything that is missing, so more would bring it twice.
        request.have = Some(chunks.have());
        ask = 1;
    }
    let started = page.cut_short().await?;
    Ok(
        (!started).then_some(refusal.unwrap_or(ExpressReply::Failed {
            reason: "The SkyMux server could not be reached.".to_string(),
        })),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_links_get_fewer_carriers() {
        let lanes = |kbps: usize| lanes_for(kbps * 125, Duration::from_secs(1));
        assert_eq!([100, 360, 1000, 2500].map(lanes), [1, 1, 5, 8]);
        assert_eq!(lanes_for(1, Duration::ZERO), MAX_LANES);
    }
}
