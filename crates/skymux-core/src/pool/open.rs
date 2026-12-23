//! Opens streams and sends requests for whoever uses the pool.

use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use anyhow::{anyhow, Result};
use bytes::Bytes;
use skymux_proto::calls::CallPath;
use skymux_proto::{Frame, FrameType};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::calls::{CallFlow, CallLink};
use crate::carrier::Carrier;
use crate::stream::{MuxStream, StreamEvent};

use super::state::CarrierPool;

/// How long a new request waits for a carrier when none is healthy.
const OPEN_DEADLINE: Duration = Duration::from_secs(8);

impl CarrierPool {
    /// Opens a connection to `host` through the relay. It keeps working for as long as any carrier
    /// does.
    pub async fn open_stream(&self, host: &str, port: u16) -> Result<MuxStream> {
        let best = self.wait_for_carrier().await?;
        if self.is_stalled(&best).await {
            // They all are, and now someone is waiting.
            self.redial_now();
        }
        let (mut stream, reached) = self.streams.open(|id| Frame::open(id, host, port));
        self.total_streams_opened.fetch_add(1, Ordering::Relaxed);
        if !self.config.optimistic_open {
            match tokio::time::timeout(Duration::from_secs(10), reached).await {
                Ok(Ok(true)) => {}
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

    /// Whether the relay has a sealed service for Express pages. The relay says so as it accepts a
    /// connection, so this waits for one.
    pub async fn offers_sealed_express(&self) -> Result<bool> {
        self.wait_for_carrier().await?;
        Ok(self.has_offered_sealed_express())
    }

    /// The same as far as it is known now.
    pub fn has_offered_sealed_express(&self) -> bool {
        *self.offers_sealed_express.borrow()
    }

    /// Returns once the relay has said that it has a sealed service, which may be never.
    pub async fn sealed_express_offered(&self) {
        let mut offered = self.offers_sealed_express.subscribe();
        // The sender lives as long as `self`.
        let _ = offered.wait_for(|offered| *offered).await;
    }

    /// Returns once there is a healthy carrier, without hurrying anything along.
    pub async fn connected(&self) {
        loop {
            let ready = self.carriers_changed.notified();
            tokio::pin!(ready);
            ready.as_mut().enable();
            if self.pick_carrier(None).await.is_some() {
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

    /// The relay offers to carry calls.
    pub(super) async fn use_call_path(&self, path: CallPath) {
        let Some(relay) = self.relay_addr().await else {
            return;
        };
        let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        // The offer may arrive on two carriers. Starting over would use up numbers twice.
        if calls.as_ref().is_none_or(|(known, _)| *known != path) {
            let link = CallLink::start(&path, relay);
            *calls = Some((path, link));
        }
    }

    /// The device left the network that calls took.
    pub(super) fn pause_calls(&self) {
        let calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, link)) = &*calls {
            link.stop();
        }
        self.calls_moved.store(true, Ordering::Relaxed);
    }

    /// Offers calls the path on a new network, now that the relay has been reached from there.
    pub(super) async fn resume_calls(&self) {
        if !self.calls_moved.swap(false, Ordering::Relaxed) {
            return;
        }
        let Some(relay) = self.relay_addr().await else {
            return;
        };
        let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((path, link)) = &mut *calls {
            link.move_to(relay, path.port);
        }
    }

    async fn relay_addr(&self) -> Option<SocketAddr> {
        self.known_addrs.lock().await.addrs.first().copied()
    }

    /// A place for an app's UDP socket on the relay's path for calls. `None` if the relay has none
    /// or this network does not let it through.
    pub fn open_call_flow(&self) -> Option<CallFlow> {
        let calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        calls.as_ref()?.1.flow()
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
        self.wait_for_carrier().await?;
        let (stream, _) = self.streams.open(|id| Frame::express(id, request));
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
