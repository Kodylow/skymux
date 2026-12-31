//! Opens streams and sends requests for whoever uses the pool.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use bytes::Bytes;
use skymux_proto::{Frame, Purpose};
use tokio::sync::oneshot;
use tokio::time::Instant;

use crate::background::purpose_of;
use crate::carrier::Carrier;
use crate::stream::MuxStream;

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
        let opened = self
            .streams
            .open(purpose, |id| Frame::open(id, host, port, purpose));
        self.total_streams_opened.fetch_add(1, Ordering::Relaxed);
        Ok(opened)
    }

    /// Whether anything can be sent now.
    pub async fn has_carrier(&self) -> bool {
        match self.pick_carrier().await {
            Some(best) => best.is_let_in() && !self.is_stalled(&best).await,
            None => false,
        }
    }

    /// Whether the relay has let some healthy carrier in.
    pub async fn is_connected(&self) -> bool {
        self.is_let_in().await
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
            if let Some(c) = self.pick_carrier().await {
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
}
