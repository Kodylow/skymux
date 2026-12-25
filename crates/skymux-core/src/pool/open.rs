//! Opens streams and sends requests for whoever uses the pool.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use bytes::Bytes;
use skymux_proto::{Frame, FrameType, Purpose};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use crate::background::purpose_of;
use crate::carrier::Carrier;
use crate::stream::{MuxStream, StreamEvent};

use super::state::CarrierPool;

/// How long a new request waits for a carrier when none is healthy.
const OPEN_DEADLINE: Duration = Duration::from_secs(8);

impl CarrierPool {
    /// Opens a connection to `host` through the relay. It keeps working for as long as any carrier
    /// does.
    pub async fn open_stream(&self, host: &str, port: u16) -> Result<MuxStream> {
        self.open_timed(host, port, oneshot::channel().0).await
    }

    /// The same. `took` is told how long it took until the relay had reached `host` and said so, and
    /// nothing if it didn't.
    pub async fn open_timed(
        &self,
        host: &str,
        port: u16,
        took: oneshot::Sender<Duration>,
    ) -> Result<MuxStream> {
        let (mut stream, reached) = self.start_stream(host, port, purpose_of(host)).await?;
        let asked = Instant::now();
        let timed = async move {
            let reached = reached.await == Ok(true);
            if reached {
                let _ = took.send(asked.elapsed());
            }
            reached
        };
        if self.config.optimistic_open {
            tokio::spawn(timed);
        } else {
            match tokio::time::timeout(Duration::from_secs(10), timed).await {
                Ok(true) => {}
                _ => {
                    stream.send_rst();
                    return Err(anyhow!(
                        "relay rejected or timed out OPEN for {host}:{port}"
                    ));
                }
            }
        }
        Ok(stream)
    }

    /// The same without waiting for the destination. The receiver learns `true` once the relay reached
    /// it, `false` if the relay says that it sent nothing there, and nothing if the stream ends in
    /// another way.
    pub async fn start_stream(
        &self,
        host: &str,
        port: u16,
        purpose: Purpose,
    ) -> Result<(MuxStream, oneshot::Receiver<bool>)> {
        // Before the stream exists, because starting over can end the ones there are.
        self.start_over_if_slept().await;
        let best = self.wait_for_carrier().await?;
        if self.is_stalled(&best).await {
            // They all are, and now someone is waiting.
            self.redial_now();
        }
        if purpose == Purpose::Ordinary {
            self.pages.connection();
        }
        let opened = self
            .streams
            .open(purpose, |id| Frame::open(id, host, port, purpose));
        self.total_streams_opened.fetch_add(1, Ordering::Relaxed);
        Ok(opened)
    }

    /// Whether the relay has a sealed service for Express pages. The relay says so as it accepts a
    /// connection, so this waits for one.
    pub async fn offers_sealed_express(&self) -> Result<bool> {
        self.wait_for_carrier().await?;
        let mut offered = self.offers_sealed_express.subscribe();
        let answered = offered.wait_for(Option::is_some);
        let answer = tokio::time::timeout(OPEN_DEADLINE, answered)
            .await
            .map_err(|_| anyhow!("no answer from the relay"))??;
        Ok(*answer == Some(true))
    }

    /// The same as far as it is known now.
    pub fn has_offered_sealed_express(&self) -> bool {
        *self.offers_sealed_express.borrow() == Some(true)
    }

    /// Returns once the relay has said that it has a sealed service, which may be never.
    pub async fn sealed_express_offered(&self) {
        let mut offered = self.offers_sealed_express.subscribe();
        // The sender lives as long as `self`.
        let _ = offered.wait_for(|offered| *offered == Some(true)).await;
    }

    /// Whether anything can be sent now.
    pub async fn has_carrier(&self) -> bool {
        match self.pick_carrier(None).await {
            Some(best) => best.is_let_in() && !self.is_stalled(&best).await,
            None => false,
        }
    }

    /// Returns once the relay has let some carrier in, without hurrying anything along.
    pub async fn connected(&self) {
        loop {
            let ready = self.carriers_changed.notified();
            tokio::pin!(ready);
            ready.as_mut().enable();
            if self.is_let_in().await {
                return;
            }
            ready.await;
        }
    }

    /// The best healthy carrier, waiting for one to connect if there is none.
    async fn wait_for_carrier(&self) -> Result<Arc<Carrier>> {
        let deadline = Instant::now() + OPEN_DEADLINE;
        loop {
            // Register before looking, so a carrier that connects in between still wakes us.
            let ready = self.carriers_changed.notified();
            tokio::pin!(ready);
            ready.as_mut().enable();
            if let Some(c) = self.pick_carrier(None).await {
                return Ok(c);
            }
            if self.last_failure.is_rejected() {
                return Err(anyhow!("the relay rejected this pass"));
            }
            self.redial_now();
            tokio::time::timeout_at(deadline, ready)
                .await
                .map_err(|_| anyhow!("no healthy carriers available"))?;
        }
    }

    /// Leaves room for a call that goes past the pool, in both directions, until told otherwise.
    pub fn set_call(&self, on: bool) {
        self.streams.outbox.set_call(on);
    }

    /// Whether it leaves room for one now.
    pub fn in_call(&self) -> bool {
        self.streams.outbox.in_call()
    }

    /// Ask the relay for an Express page. The answer arrives as `Data` and `Fin`. See
    /// [`skymux_proto::express`].
    pub async fn open_express(&self, request: Bytes) -> Result<MuxStream> {
        self.start_over_if_slept().await;
        self.wait_for_carrier().await?;
        let (stream, _) = self
            .streams
            .open(Purpose::Ordinary, |id| Frame::express(id, request));
        stream.asks();
        self.total_streams_opened.fetch_add(1, Ordering::Relaxed);
        Ok(stream)
    }

    /// Send a 1-RTT Ground-Side Edge HTTP/HTTPS request on a carrier and return (carrier_id, rx).
    pub async fn send_edge_request(
        &self,
        payload: Bytes,
        exclude_carrier: Option<usize>,
    ) -> Result<(usize, mpsc::Receiver<StreamEvent>)> {
        let carrier = match exclude_carrier {
            // A backup leg is only worth sending now.
            Some(_) => self
                .pick_carrier(exclude_carrier)
                .await
                .ok_or_else(|| anyhow!("no healthy carrier available for edge request"))?,
            None => self.wait_for_carrier().await?,
        };
        let id = self.streams.next_id();
        let (tx, rx) = mpsc::channel(4);
        carrier.edge_requests.lock().await.insert(id, tx);
        let request = Frame::new(FrameType::EdgeReq, id, payload);
        if let Err(e) = carrier.send_frame(request) {
            self.retire(&carrier).await;
            return Err(e);
        }
        if exclude_carrier.is_none() {
            self.edge_requests.fetch_add(1, Ordering::Relaxed);
        }
        Ok((carrier.id, rx))
    }
}
