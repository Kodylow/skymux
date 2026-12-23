use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use quinn::{Connection, Endpoint};
use tokio::sync::watch;
use tokio::time::Instant;
use tracing::info;

use crate::tuning::{client_config, QuicTuning};

/// Long enough for a 600 ms handshake that loses its first packet.
const DIAL_TIMEOUT: Duration = Duration::from_secs(4);
/// How long the TCP carriers wait for QUIC before dialing anyway.
const TCP_HEAD_START: Duration = Duration::from_secs(1);
/// Networks that drop UDP rarely change their mind mid-flight.
const BLOCKED_RETRY: Duration = Duration::from_secs(600);

#[derive(Debug, Clone)]
pub struct QuicSettings {
    /// Relay UDP address (`host:port`).
    pub relay_addr: String,
    /// QUIC connections to keep open. Two lets one blackholed path fail over instantly.
    pub connections: usize,
    pub tuning: QuicTuning,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Dialing,
    Up(usize),
    Blocked(Instant),
}

/// Decides, per carrier slot, whether to run over QUIC or fall back to TCP.
///
/// The first `connections` slots dial QUIC. The others stay parked while QUIC works, and dial
/// TCP when it has not come up within a second or has been found blocked.
pub struct QuicGate {
    settings: QuicSettings,
    client: quinn::ClientConfig,
    server_name: String,
    state: watch::Sender<State>,
}

impl QuicGate {
    pub fn new(
        settings: QuicSettings,
        tls: &rustls::ClientConfig,
        server_name: String,
    ) -> Result<Self> {
        let client = client_config(tls, &settings.tuning)?;
        Ok(Self {
            settings,
            client,
            server_name,
            state: watch::Sender::new(State::Dialing),
        })
    }

    pub fn label(&self) -> String {
        format!("quic-{}", self.settings.tuning.congestion_control.name())
    }

    /// Wait until carrier `slot` (1-based) knows its transport. `None` means dial TCP.
    pub async fn connect(&self, slot: usize) -> Option<QuicLease<'_>> {
        if slot > self.settings.connections {
            self.wait_for_fallback().await;
            return None;
        }
        if self.is_blocked() {
            return None;
        }
        match tokio::time::timeout(DIAL_TIMEOUT, self.dial()).await {
            Ok(Ok(conn)) => {
                self.state.send_modify(|s| {
                    *s = match *s {
                        State::Up(n) => State::Up(n + 1),
                        _ => State::Up(1),
                    }
                });
                Some(QuicLease { gate: self, conn })
            }
            failed => {
                let reason = match failed {
                    Ok(Err(e)) => format!("{e:#}"),
                    _ => "handshake timed out".to_string(),
                };
                info!(
                    slot,
                    reason, "QUIC unavailable, falling back to TCP carriers"
                );
                self.state.send_if_modified(|s| {
                    let none_up = !matches!(s, State::Up(_));
                    if none_up {
                        *s = State::Blocked(Instant::now() + BLOCKED_RETRY);
                    }
                    none_up
                });
                None
            }
        }
    }

    fn is_blocked(&self) -> bool {
        matches!(*self.state.borrow(), State::Blocked(until) if Instant::now() < until)
    }

    async fn wait_for_fallback(&self) {
        let mut state = self.state.subscribe();
        loop {
            let current = *state.borrow_and_update();
            match current {
                State::Blocked(_) => return,
                State::Up(_) => {
                    let _ = state.changed().await;
                }
                State::Dialing => {
                    if tokio::time::timeout(TCP_HEAD_START, state.changed())
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            }
        }
    }

    async fn dial(&self) -> Result<Connection> {
        let addr = tokio::net::lookup_host(&self.settings.relay_addr)
            .await
            .context("resolve QUIC relay")?
            .next()
            .ok_or_else(|| anyhow!("QUIC relay did not resolve"))?;
        let bind: SocketAddr = if addr.is_ipv4() {
            (Ipv4Addr::UNSPECIFIED, 0).into()
        } else {
            (Ipv6Addr::UNSPECIFIED, 0).into()
        };
        // A socket per connection, so the connections take different source ports and a
        // middlebox that drops one flow does not take the other with it.
        let endpoint = Endpoint::client(bind)?;
        let connecting = endpoint.connect_with(self.client.clone(), addr, &self.server_name)?;
        Ok(connecting.await?)
    }
}

/// A live QUIC connection. Dropping it tells the parked TCP slots when the last one is gone.
pub struct QuicLease<'a> {
    gate: &'a QuicGate,
    conn: Connection,
}

impl QuicLease<'_> {
    pub fn connection(&self) -> &Connection {
        &self.conn
    }
}

impl Drop for QuicLease<'_> {
    fn drop(&mut self) {
        self.gate.state.send_modify(|s| {
            *s = match *s {
                State::Up(n) if n > 1 => State::Up(n - 1),
                _ => State::Dialing,
            }
        });
    }
}
