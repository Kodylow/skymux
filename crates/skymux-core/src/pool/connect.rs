//! Dialing a carrier: name lookup, TCP, TLS and the optional WebSocket upgrade.
//!
//! Every step here costs whole round trips, and a round trip is ~600 ms on a
//! geostationary link, so this module avoids the ones that carry no information:
//! the relay's address is remembered between dials, addresses are raced instead of
//! tried one after the other, and lost SYNs are not left to the kernel's exponential
//! retransmit timer.

use std::collections::VecDeque;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use futures_util::stream::FuturesUnordered;
use futures_util::StreamExt;
use skymux_net::{tune_tcp_stream, DeviceNetwork, SendQueue};
use skymux_proto::api::{FROM_SISTER_HEADER, PORTS_HEADER, SEALED_HEADER, SISTERS_HEADER};
use skymux_proto::Network;
use tokio::io::BufReader;
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderValue, Uri};
use zeroize::Zeroize;

use crate::config::{is_plaintext_ws_url, is_ws_url, validate_ws_transport_security};

use crate::ws_io::WsIo;

use super::addrs::KnownAddrs;
use super::failure::is_rejection;
use super::link::{Link, LinkIo, Socket};
use super::state::CarrierPool;

/// Read-ahead between the socket and the decoder above it. Without it, tungstenite makes one system
/// call per 4 KiB, and rustls about one per 16 KiB record.
const SOCKET_READ_BUFFER: usize = 256 * 1024;
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);
const TCP_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(12);
/// Head start each address gets over the next one when none is known to work.
const ADDRESS_STAGGER: Duration = Duration::from_millis(300);
/// Head start for an address that worked last time, and the spacing of repeat SYNs.
const REPEAT_STAGGER: Duration = Duration::from_secs(2);
const MAX_ADDRESSES: usize = 4;
const MAX_TCP_ATTEMPTS: usize = 6;

impl CarrierPool {
    /// Opens a connection to the relay for carrier slot `idx`.
    pub(super) async fn dial_link(&self, idx: usize) -> Result<Link> {
        let network = self.network_of(idx);
        self.count_dial(network);
        let relay = self.relay();
        let ports = self.ports_of(&relay);
        // What is learned about ports holds for the main network.
        let port = match network {
            Network::Main => ports.pick(idx),
            Network::Extra => ports.own(),
        };
        let dialed = if is_ws_url(&relay) {
            let known = &self.known_addrs[network as usize];
            self.dial_ws(&relay, known, network, port).await
        } else {
            self.dial_mtls(network, port).await
        };
        if network == Network::Main {
            match &dialed {
                Ok(_) => ports.opened(port),
                Err(e) if is_rejection(e) => ports.opened(port),
                // Without any connection, this says nothing about the port.
                Err(_) if self.carriers.read().await.is_empty() => {}
                Err(_) => ports.failed(port),
            }
        }
        dialed
    }

    async fn dial_mtls(&self, network: Network, port: u16) -> Result<Link> {
        let tls_config = self
            .tls_config
            .clone()
            .ok_or_else(|| anyhow!("missing mTLS client config"))?;
        let known = &self.known_addrs[network as usize];
        let (tcp, congestion_control, t0) = self
            .dial_tcp(&self.config.relay_addr, known, network, port)
            .await?;
        let send_queue = SendQueue::of(tcp.get_ref())?;
        let tls = tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            TlsConnector::from(tls_config).connect(self.server_name.clone(), tcp),
        )
        .await
        .context("TLS handshake timed out")??;
        Ok(Link {
            relay: self.relay(),
            port,
            io: LinkIo::Tls(Box::new(tls)),
            // TCP and TLS 1.3 take one round trip each.
            rtt_ms: rtt_estimate(t0, 2),
            congestion_control,
            send_queue,
        })
    }

    /// Opens a tunnel to `port` of `relay`, whose addresses are kept in `known`.
    pub(super) async fn dial_ws(
        &self,
        relay: &str,
        known: &Mutex<KnownAddrs>,
        network: Network,
        port: u16,
    ) -> Result<Link> {
        validate_ws_transport_security(&self.config)?;
        let mut req = relay.into_client_request()?;
        if let Some(ref token) = self.config.auth_token {
            let mut bearer = format!("Bearer {token}");
            let hv = HeaderValue::from_str(&bearer);
            bearer.zeroize();
            req.headers_mut().insert("Authorization", hv?);
        }
        if let Some(address) = &self.config.sister_of {
            let address = HeaderValue::from_str(address)?;
            req.headers_mut().insert(FROM_SISTER_HEADER, address);
        }
        let plaintext = is_plaintext_ws_url(relay);
        let target = ws_dial_target(req.uri(), plaintext)?;
        // Dialing the socket here, not through `connect_async`, is what turns Nagle off.
        // With Nagle on, a small frame waits for the previous one to be acknowledged,
        // so an OPEN followed by a ClientHello costs one extra round trip per page.
        let (tcp, _, t0) = self.dial_tcp(&target, known, network, port).await?;
        let send_queue = SendQueue::of(tcp.get_ref())?;
        let connector = self
            .tls_config
            .clone()
            .map(tokio_tungstenite::Connector::Rustls);
        let (ws, answer) = tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            tokio_tungstenite::client_async_tls_with_config(req, tcp, None, connector),
        )
        .await
        .context("WebSocket handshake timed out")??;
        if answer.headers().contains_key(SEALED_HEADER) {
            self.offers_sealed_express.send_replace(true);
        }
        if let Some(sisters) = answer.headers().get(SISTERS_HEADER) {
            self.note_sisters(relay, sisters.to_str().unwrap_or_default());
        }
        if let Some(named) = answer.headers().get(PORTS_HEADER) {
            let named = named.to_str().unwrap_or_default().split(',');
            let named = named.filter_map(|port| port.trim().parse().ok());
            if self.ports_of(relay).learn(named) {
                self.ports_learned.notify_one();
            }
        }
        Ok(Link {
            relay: relay.into(),
            port,
            io: LinkIo::Ws(Box::new(WsIo::new(ws))),
            // TCP, TLS 1.3 and the HTTP upgrade take one round trip each.
            rtt_ms: rtt_estimate(t0, if plaintext { 2 } else { 3 }),
            congestion_control: "wss-tls13".to_string(),
            send_queue,
        })
    }

    /// How long one round trip to `relay` takes. Times the TLS handshake, which only the relay itself
    /// can answer. The satellite modem on a plane may answer TCP in its place.
    pub(super) async fn time_to(&self, relay: &str, known: &Mutex<KnownAddrs>) -> Result<Duration> {
        let uri: Uri = relay.parse()?;
        let plaintext = is_plaintext_ws_url(relay);
        let target = ws_dial_target(&uri, plaintext)?;
        let port = self.ports_of(relay).usual();
        let (tcp, _, t0) = self.dial_tcp(&target, known, Network::Main, port).await?;
        let Some(tls_config) = self.tls_config.clone().filter(|_| !plaintext) else {
            return Ok(t0.elapsed());
        };
        let name = skymux_net::parse_server_name(uri.host().unwrap_or_default())?;
        let t0 = Instant::now();
        let handshake = TlsConnector::from(tls_config).connect(name, tcp);
        tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake).await??;
        Ok(t0.elapsed())
    }

    /// Connect to `port` of the host in `target` (`host:port`), returning the tuned socket, its
    /// congestion control, and when dialing began (name lookup excluded).
    async fn dial_tcp(
        &self,
        target: &str,
        known: &Mutex<KnownAddrs>,
        network: Network,
        port: u16,
    ) -> Result<(Socket, String, Instant)> {
        let device_network = match network {
            Network::Main => None,
            Network::Extra => {
                let extra = self.extra.borrow().as_ref().map(|e| e.network.clone());
                Some(extra.ok_or_else(|| anyhow!("the second network is off"))?)
            }
        };
        let through = device_network.as_ref();
        let (addrs, proven) = relay_addrs(target, known, through).await?;
        let t0 = Instant::now();
        let raced = tokio::time::timeout(
            TCP_TIMEOUT,
            race_connect(&addrs, proven, |addr| async move {
                let addr = SocketAddr::new(addr.ip(), port);
                let tcp = match through {
                    Some(network) => network.connect(addr).await?,
                    None => TcpStream::connect(addr).await?,
                };
                Ok((addr, tcp))
            }),
        )
        .await;
        let (addr, tcp) = match raced {
            Ok(Ok(won)) => won,
            failed => {
                // The relay may have moved: look its name up again next time. If other connections
                // work, only this port is out of reach.
                if self.carriers.read().await.is_empty() {
                    *known.lock().await = KnownAddrs::default();
                }
                return Err(match failed {
                    Ok(Err(e)) => anyhow!(e).context("relay connect failed"),
                    _ => anyhow!("relay connect timed out"),
                });
            }
        };
        let mut known = known.lock().await;
        if let Some(pos) = known.addrs.iter().position(|a| a.ip() == addr.ip()) {
            known.addrs[..=pos].rotate_right(1);
            known.proven = true;
        }
        drop(known);
        let tune = tune_tcp_stream(&tcp, self.config.mss);
        let tcp = BufReader::with_capacity(SOCKET_READ_BUFFER, tcp);
        Ok((tcp, tune.congestion_control, t0))
    }

    /// Carry frames over `link` until it dies.
    pub(super) async fn serve_link(self: &Arc<Self>, idx: usize, link: Link) -> Result<()> {
        let Link {
            io,
            rtt_ms,
            congestion_control,
            send_queue,
            ..
        } = link;
        match io {
            LinkIo::Tls(tls) => {
                self.run_carrier_io(idx, *tls, rtt_ms, congestion_control, send_queue)
                    .await
            }
            LinkIo::Ws(ws) => {
                self.run_carrier_io(idx, *ws, rtt_ms, congestion_control, send_queue)
                    .await
            }
        }
    }
}

/// Relay addresses, best first. Holding the lock across the lookup means carriers
/// that start together share one DNS round trip.
async fn relay_addrs(
    target: &str,
    known: &Mutex<KnownAddrs>,
    through: Option<&DeviceNetwork>,
) -> Result<(Vec<SocketAddr>, bool)> {
    let mut known = known.lock().await;
    if known.addrs.is_empty() {
        let lookup = async {
            match through {
                Some(network) => network.lookup(target).await,
                None => Ok(tokio::net::lookup_host(target).await?.collect()),
            }
        };
        let found = tokio::time::timeout(LOOKUP_TIMEOUT, lookup)
            .await
            .context("relay name lookup timed out")??;
        known.addrs = interleave_families(found.into_iter());
        known.proven = false;
    }
    if known.addrs.is_empty() {
        return Err(anyhow!("relay name has no addresses"));
    }
    Ok((known.addrs.clone(), known.proven))
}

fn rtt_estimate(t0: Instant, round_trips: u32) -> f64 {
    (t0.elapsed().as_secs_f64() * 1000.0 / f64::from(round_trips)).clamp(10.0, 2000.0)
}

/// The port in a relay's address.
pub(super) fn port_of(relay: &str) -> u16 {
    if is_ws_url(relay) {
        let own = relay.parse::<Uri>().ok().and_then(|uri| uri.port_u16());
        return own.unwrap_or(if is_plaintext_ws_url(relay) { 80 } else { 443 });
    }
    let port = relay.rsplit_once(':').and_then(|(_, p)| p.parse().ok());
    port.unwrap_or(443)
}

fn ws_dial_target(uri: &Uri, plaintext: bool) -> Result<String> {
    let host = uri
        .host()
        .ok_or_else(|| anyhow!("relay URL has no host name"))?;
    let port = uri.port_u16().unwrap_or(if plaintext { 80 } else { 443 });
    Ok(format!("{host}:{port}"))
}

/// Alternate address families, keeping the resolver's order within each, so that a
/// network with broken IPv6 costs one stagger and not a full connect timeout.
fn interleave_families(found: impl Iterator<Item = SocketAddr>) -> Vec<SocketAddr> {
    let mut found = found.peekable();
    let first_is_v6 = found.peek().is_some_and(SocketAddr::is_ipv6);
    let (mut preferred, mut other): (VecDeque<_>, VecDeque<_>) =
        found.partition(|a| a.is_ipv6() == first_is_v6);
    let mut out = Vec::new();
    while out.len() < MAX_ADDRESSES {
        let before = out.len();
        out.extend(preferred.pop_front());
        out.extend(other.pop_front());
        if out.len() == before {
            break;
        }
    }
    out.truncate(MAX_ADDRESSES);
    out
}

/// Start a connection attempt per address, staggered, and return the first to succeed.
/// Once every address has been tried, repeat attempts join the ones still pending, so a
/// SYN lost during a handoff is resent within `REPEAT_STAGGER`.
async fn race_connect<T, F, Fut>(
    addrs: &[SocketAddr],
    proven: bool,
    connect: F,
) -> std::io::Result<T>
where
    F: Fn(SocketAddr) -> Fut,
    Fut: Future<Output = std::io::Result<T>>,
{
    let mut pending = FuturesUnordered::new();
    let mut started = 0;
    loop {
        if started < MAX_TCP_ATTEMPTS {
            pending.push(connect(addrs[started % addrs.len()]));
            started += 1;
        }
        let stagger = if started < addrs.len() && !(proven && started == 1) {
            ADDRESS_STAGGER
        } else {
            REPEAT_STAGGER
        };
        let next_start = tokio::time::sleep(stagger);
        tokio::pin!(next_start);
        loop {
            tokio::select! {
                Some(result) = pending.next() => match result {
                    Ok(won) => return Ok(won),
                    // An address refused: move on to the next at once, but leave
                    // repeating a refused address to the caller's backoff.
                    Err(_) if started < addrs.len() => break,
                    Err(e) if pending.is_empty() => return Err(e),
                    Err(_) => {}
                },
                () = &mut next_start, if started < MAX_TCP_ATTEMPTS => break,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Error, ErrorKind};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn families_alternate_and_are_capped() {
        let found = [
            "[2001:db8::1]:1",
            "[2001:db8::2]:1",
            "[2001:db8::3]:1",
            "[2001:db8::4]:1",
            "192.0.2.1:1",
        ]
        .map(addr);
        assert_eq!(
            interleave_families(found.into_iter()),
            [
                "[2001:db8::1]:1",
                "192.0.2.1:1",
                "[2001:db8::2]:1",
                "[2001:db8::3]:1"
            ]
            .map(addr)
        );
    }

    #[test]
    fn ws_targets_use_scheme_default_ports() {
        let target = |url: &str, plain| ws_dial_target(&url.parse().unwrap(), plain).unwrap();
        assert_eq!(target("wss://relay.test/mux", false), "relay.test:443");
        assert_eq!(target("ws://relay.test/mux", true), "relay.test:80");
        assert_eq!(target("wss://[::1]:8443/mux", false), "[::1]:8443");
    }

    #[tokio::test(start_paused = true)]
    async fn black_holed_first_address_costs_one_stagger() {
        let addrs = ["[2001:db8::1]:1", "192.0.2.1:1"].map(addr);
        let t0 = Instant::now();
        let won = race_connect(&addrs, false, |a| async move {
            if a.is_ipv6() {
                std::future::pending::<()>().await;
            }
            Ok(a)
        })
        .await
        .unwrap();
        assert_eq!(won, addrs[1]);
        assert_eq!(t0.elapsed(), ADDRESS_STAGGER);
    }

    #[tokio::test(start_paused = true)]
    async fn lost_syn_is_repeated_before_the_dial_times_out() {
        let tries = AtomicUsize::new(0);
        let t0 = Instant::now();
        let won = race_connect(&[addr("192.0.2.1:1")], true, |a| {
            let nth = tries.fetch_add(1, Ordering::Relaxed);
            async move {
                if nth == 0 {
                    std::future::pending::<()>().await;
                }
                Ok(a)
            }
        })
        .await;
        assert!(won.is_ok());
        assert_eq!(t0.elapsed(), REPEAT_STAGGER);
    }

    #[tokio::test(start_paused = true)]
    async fn refused_everywhere_fails_without_waiting() {
        let addrs = ["[2001:db8::1]:1", "192.0.2.1:1"].map(addr);
        let t0 = Instant::now();
        let res: std::io::Result<()> = race_connect(&addrs, false, |_| async {
            Err(Error::from(ErrorKind::ConnectionRefused))
        })
        .await;
        assert!(res.is_err());
        assert_eq!(t0.elapsed(), Duration::ZERO);
    }
}
