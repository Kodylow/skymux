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
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use futures_util::stream::FuturesUnordered;
use futures_util::StreamExt;
use skymux_net::{tune_tcp_stream, DeviceNetwork, PacketSize, SendQueue};
use skymux_proto::api::SEALED_HEADER;
use skymux_proto::Network;
use tokio::io::BufReader;
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderValue, Uri};
use tokio_tungstenite::MaybeTlsStream;
use zeroize::Zeroize;

use crate::config::{is_plaintext_ws_url, is_ws_url, validate_ws_transport_security};

use crate::ws_io::WsIo;

use super::addrs::Candidates;
use super::state::CarrierPool;

/// Read-ahead between the socket and the decoder above it. Without it, tungstenite makes one system
/// call per 4 KiB, and rustls about one per 16 KiB record.
const SOCKET_READ_BUFFER: usize = 256 * 1024;
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);
const TCP_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(12);
/// Longest handshake, beyond four round trips, while other connections to the relay work.
const LATE_HANDSHAKE: Duration = Duration::from_secs(3);
/// The slot whose packets are always small.
pub(super) const SMALL_PACKET_SLOT: usize = 2;
/// Head start each address gets over the next one when none is known to work.
const ADDRESS_STAGGER: Duration = Duration::from_millis(300);
/// Head start for an address that worked last time, and the spacing of repeat SYNs.
const REPEAT_STAGGER: Duration = Duration::from_secs(2);
/// Spacing of repeat name lookups. The system's own repeat comes only after 5 seconds.
const LOOKUP_REPEAT: Duration = Duration::from_secs(1);
const MAX_ADDRESSES: usize = 4;
const MAX_ATTEMPTS: usize = 6;

type Socket = BufReader<TcpStream>;

/// A TCP connection to what should be the relay.
struct Dialed {
    tcp: Socket,
    addr: SocketAddr,
    congestion_control: String,
    /// When this connection was begun, name lookup excluded.
    started: Instant,
}

/// A connected transport that is not carrying frames yet.
pub(super) struct Link {
    io: LinkIo,
    rtt_ms: f64,
    congestion_control: String,
    send_queue: SendQueue,
}

enum LinkIo {
    Tls(Box<TlsStream<Socket>>),
    Ws(Box<WsIo<MaybeTlsStream<Socket>>>),
}

impl CarrierPool {
    pub(super) async fn dial_link(&self, idx: usize) -> Result<Link> {
        let network = self.network_of(idx);
        self.count_dial(network);
        // One carrier always uses small packets, so there is one that works wherever large ones
        // get lost.
        let is_small = network == Network::Main
            && (idx == SMALL_PACKET_SLOT || self.small_packets.load(Ordering::Relaxed));
        let packets = if is_small {
            PacketSize::Small
        } else {
            PacketSize::Full
        };
        let is_ws = is_ws_url(&self.config.relay_addr);
        let target = if is_ws {
            validate_ws_transport_security(&self.config)?;
            ws_dial_target(
                &self.config.relay_addr.parse()?,
                is_plaintext_ws_url(&self.config.relay_addr),
            )?
        } else {
            self.config.relay_addr.clone()
        };
        let dialed = self.dial_tcp(&target, network, packets).await?;
        let addr = dialed.addr;
        // TCP took one round trip. A few lost packets don't make a handshake this late.
        let is_late = 4 * dialed.started.elapsed() + LATE_HANDSHAKE;
        let handshake = async {
            if is_ws {
                self.open_ws(dialed).await
            } else {
                self.open_mtls(dialed).await
            }
        };
        let handshake = tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake);
        tokio::pin!(handshake);
        let done = tokio::select! {
            done = &mut handshake => done,
            () = tokio::time::sleep(is_late) => {
                if packets == PacketSize::Full && self.accepted.load(Ordering::Relaxed) {
                    self.use_small_packets().await;
                    return Err(anyhow!("handshake stalled while another connection works"));
                }
                handshake.await
            }
        };
        let addrs = &self.relay_addrs[network as usize];
        match done {
            Ok(Ok(link)) => {
                addrs.reached(addr);
                Ok(link)
            }
            Ok(Err(e)) => {
                if !answered_as_a_server(&e) {
                    addrs.was_someone_else(addr);
                }
                Err(e)
            }
            Err(_) => Err(anyhow!("handshake with the relay timed out")),
        }
    }

    async fn open_mtls(&self, dialed: Dialed) -> Result<Link> {
        let tls_config = self
            .tls_config
            .clone()
            .ok_or_else(|| anyhow!("missing mTLS client config"))?;
        let send_queue = SendQueue::of(dialed.tcp.get_ref())?;
        let tls = TlsConnector::from(tls_config)
            .connect(self.server_name.clone(), dialed.tcp)
            .await?;
        Ok(Link {
            io: LinkIo::Tls(Box::new(tls)),
            // TCP and TLS 1.3 take one round trip each.
            rtt_ms: rtt_estimate(dialed.started, 2),
            congestion_control: dialed.congestion_control,
            send_queue,
        })
    }

    async fn open_ws(&self, dialed: Dialed) -> Result<Link> {
        let mut req = self.config.relay_addr.as_str().into_client_request()?;
        if let Some(ref token) = self.config.auth_token {
            let mut bearer = format!("Bearer {token}");
            let hv = HeaderValue::from_str(&bearer);
            bearer.zeroize();
            req.headers_mut().insert("Authorization", hv?);
        }
        let plaintext = is_plaintext_ws_url(&self.config.relay_addr);
        // Dialing the socket ourselves, not through `connect_async`, is what turns Nagle off.
        // With Nagle on, a small frame waits for the previous one to be acknowledged,
        // so an OPEN followed by a ClientHello costs one extra round trip per page.
        let send_queue = SendQueue::of(dialed.tcp.get_ref())?;
        let connector = self
            .tls_config
            .clone()
            .map(tokio_tungstenite::Connector::Rustls);
        let (ws, answer) =
            tokio_tungstenite::client_async_tls_with_config(req, dialed.tcp, None, connector)
                .await?;
        if answer.headers().contains_key(SEALED_HEADER) {
            self.offers_sealed_express.send_replace(true);
        }
        Ok(Link {
            io: LinkIo::Ws(Box::new(WsIo::new(ws))),
            // TCP, TLS 1.3 and the HTTP upgrade take one round trip each.
            rtt_ms: rtt_estimate(dialed.started, if plaintext { 2 } else { 3 }),
            congestion_control: "wss-tls13".to_string(),
            send_queue,
        })
    }

    /// Connect to `target` (`host:port`).
    async fn dial_tcp(
        &self,
        target: &str,
        network: Network,
        packets: PacketSize,
    ) -> Result<Dialed> {
        let device_network = match network {
            Network::Main => None,
            Network::Extra => {
                let extra = self.extra.borrow().as_ref().map(|e| e.network.clone());
                Some(extra.ok_or_else(|| anyhow!("the second network is off"))?)
            }
        };
        let through = device_network.as_ref();
        let connect = |addr| async move {
            // Each attempt keeps its own start, because a repeat says nothing about the first.
            let started = Instant::now();
            let tcp = match through {
                Some(network) => network.connect(addr, packets).await?,
                None => skymux_net::connect(addr, packets).await?,
            };
            anyhow::Ok((addr, tcp, started))
        };
        let addrs = &self.relay_addrs[network as usize];
        let looked_up = async {
            let (found, proven) = self.look_up(target, network, through).await?;
            let head_start = if proven {
                REPEAT_STAGGER
            } else {
                ADDRESS_STAGGER
            };
            let race = race(&found, head_start, REPEAT_STAGGER, connect);
            tokio::time::timeout(TCP_TIMEOUT, race)
                .await
                .map_err(|_| anyhow!("relay connect timed out"))?
                .context("relay connect failed")
        };
        let raced = match addrs.candidates() {
            Candidates::LookUp {
                meanwhile: Some(last_good),
            } => {
                let last_good = [last_good];
                let remembered = async {
                    let race = race(&last_good, REPEAT_STAGGER, REPEAT_STAGGER, connect);
                    tokio::time::timeout(TCP_TIMEOUT, race)
                        .await
                        .map_err(|_| anyhow!("relay connect timed out"))?
                };
                first_ok(looked_up, remembered).await
            }
            _ => looked_up.await,
        };
        let (addr, tcp, started) = match raced {
            Ok(won) => won,
            Err(e) => {
                // The relay may have moved: look its name up again next time.
                addrs.forget();
                return Err(e);
            }
        };
        let tune = tune_tcp_stream(&tcp);
        Ok(Dialed {
            tcp: BufReader::with_capacity(SOCKET_READ_BUFFER, tcp),
            addr,
            congestion_control: tune.congestion_control,
            started,
        })
    }

    /// Relay addresses, best first, and whether the first one is known to work.
    async fn look_up(
        &self,
        target: &str,
        network: Network,
        through: Option<&DeviceNetwork>,
    ) -> Result<(Vec<SocketAddr>, bool)> {
        let known = &self.relay_addrs[network as usize];
        // Carriers that start together share one lookup.
        let _only_one = known.lookup.lock().await;
        if let Candidates::Known { addrs, proven } = known.candidates() {
            return Ok((addrs, proven));
        }
        let lookup = async {
            match through {
                Some(network) => network.lookup(target).await,
                None => {
                    race(&[()], LOOKUP_REPEAT, LOOKUP_REPEAT, |()| async {
                        let found = tokio::net::lookup_host(target).await?;
                        Ok(found.collect::<Vec<_>>())
                    })
                    .await
                }
            }
        };
        let found = tokio::time::timeout(LOOKUP_TIMEOUT, lookup)
            .await
            .context("relay name lookup timed out")??;
        let usable = known.found(interleave_families(found.into_iter()));
        if usable.is_empty() {
            return Err(anyhow!("relay name has no usable addresses"));
        }
        Ok((usable, false))
    }

    /// Stop sending large packets on this network, because it loses them.
    pub(super) async fn use_small_packets(&self) {
        if !self.small_packets.swap(true, Ordering::Relaxed) {
            self.record_event("small_packets", None, "this network loses large packets")
                .await;
        }
    }

    /// Carry frames over `link` until it dies.
    pub(super) async fn serve_link(self: &Arc<Self>, idx: usize, link: Link) -> Result<()> {
        let Link {
            io,
            rtt_ms,
            congestion_control,
            send_queue,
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

/// Whether `error` is an answer from a working web server, such as a refused pass or a relay that is
/// starting. A sign-in page can't answer over TLS under the relay's name.
fn answered_as_a_server(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<tungstenite::Error>(),
        Some(tungstenite::Error::Http(_))
    )
}

/// The first of two attempts to succeed, or the first one's error.
async fn first_ok<T>(
    a: impl Future<Output = Result<T>>,
    b: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::pin!(a, b);
    tokio::select! {
        done = &mut a => match done {
            Ok(won) => Ok(won),
            Err(e) => b.await.map_err(|_| e),
        },
        done = &mut b => match done {
            Ok(won) => Ok(won),
            Err(_) => a.await,
        },
    }
}

fn rtt_estimate(t0: Instant, round_trips: u32) -> f64 {
    (t0.elapsed().as_secs_f64() * 1000.0 / f64::from(round_trips)).clamp(10.0, 2000.0)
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

/// Try every candidate, staggered, and return the first success. The first gets `head_start` over
/// the second. Once every candidate has been tried, repeat attempts join the ones still pending
/// every `repeat`, so a packet lost during a handoff is resent that soon.
async fn race<C: Copy, T, E, F, Fut>(
    candidates: &[C],
    head_start: Duration,
    repeat: Duration,
    attempt: F,
) -> std::result::Result<T, E>
where
    F: Fn(C) -> Fut,
    Fut: Future<Output = std::result::Result<T, E>>,
{
    let mut pending = FuturesUnordered::new();
    let mut started = 0;
    loop {
        if started < MAX_ATTEMPTS {
            pending.push(attempt(candidates[started % candidates.len()]));
            started += 1;
        }
        let stagger = match started {
            _ if started >= candidates.len() => repeat,
            1 => head_start,
            _ => ADDRESS_STAGGER,
        };
        let next_start = tokio::time::sleep(stagger);
        tokio::pin!(next_start);
        loop {
            tokio::select! {
                Some(result) = pending.next() => match result {
                    Ok(won) => return Ok(won),
                    // An address refused: move on to the next at once, but leave
                    // repeating a refused address to the caller's backoff.
                    Err(_) if started < candidates.len() => break,
                    Err(e) if pending.is_empty() => return Err(e),
                    Err(_) => {}
                },
                () = &mut next_start, if started < MAX_ATTEMPTS => break,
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
        let won = race(&addrs, ADDRESS_STAGGER, REPEAT_STAGGER, |a| async move {
            if a.is_ipv6() {
                std::future::pending::<()>().await;
            }
            Ok::<_, Error>(a)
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
        let won = race(
            &[addr("192.0.2.1:1")],
            REPEAT_STAGGER,
            REPEAT_STAGGER,
            |a| {
                let nth = tries.fetch_add(1, Ordering::Relaxed);
                async move {
                    if nth == 0 {
                        std::future::pending::<()>().await;
                    }
                    Ok::<_, Error>(a)
                }
            },
        )
        .await;
        assert!(won.is_ok());
        assert_eq!(t0.elapsed(), REPEAT_STAGGER);
    }

    #[tokio::test(start_paused = true)]
    async fn refused_everywhere_fails_without_waiting() {
        let addrs = ["[2001:db8::1]:1", "192.0.2.1:1"].map(addr);
        let t0 = Instant::now();
        let res: std::io::Result<()> = race(&addrs, ADDRESS_STAGGER, REPEAT_STAGGER, |_| async {
            Err(Error::from(ErrorKind::ConnectionRefused))
        })
        .await;
        assert!(res.is_err());
        assert_eq!(t0.elapsed(), Duration::ZERO);
    }
}
