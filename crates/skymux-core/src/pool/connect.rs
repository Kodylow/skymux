//! Dialing a carrier: name lookup, TCP, TLS and the optional WebSocket upgrade.
//!
//! Every step here costs whole round trips, and a round trip is ~600 ms on a
//! geostationary link, so this module avoids the ones that carry no information:
//! the relay's address is remembered between dials, addresses are raced instead of
//! tried one after the other, and lost SYNs are not left to the kernel's exponential
//! retransmit timer.

use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use futures_util::stream::FuturesUnordered;
use futures_util::StreamExt;
use skymux_net::{tune_tcp_stream, DeviceNetwork, PacketSize, RadioNudge, SendQueue};
use skymux_proto::api::{
    tunnel_authorization, EARLY_HEADER, FROM_SISTER_HEADER, PORTS_HEADER, SEALED_HEADER,
    SISTERS_HEADER,
};
use skymux_proto::Network;
use tokio::io::BufReader;
use tokio::time::Instant;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::client::Request;
use tokio_tungstenite::tungstenite::http::{HeaderValue, Uri};
use tokio_tungstenite::MaybeTlsStream;
use zeroize::Zeroize;

use crate::config::{is_plaintext_ws_url, is_ws_url, validate_ws_transport_security};

use crate::ws_io::{to_io_error, WsIo};

use super::addrs::{Candidates, Relay, RelayAddrs};
use super::failure::{find, is_rejection};
use super::link::{Link, LinkIo, Socket};
use super::state::CarrierPool;

/// Read-ahead between the socket and the decoder above it. Without it, tungstenite makes one system
/// call per 4 KiB, and rustls about one per 16 KiB record.
const SOCKET_READ_BUFFER: usize = 256 * 1024;
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);
const TCP_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(12);
/// Longest handshake, beyond four round trips, while other connections to the relay work.
const LATE_HANDSHAKE: Duration = Duration::from_secs(3);
/// Longest wait for a page's first bytes before the opening request leaves without them.
const EARLY_PATIENCE: Duration = Duration::from_millis(50);
/// Head start each address gets over the next one when none is known to work.
const ADDRESS_STAGGER: Duration = Duration::from_millis(300);
/// Head start for an address that worked last time, and the spacing of repeat SYNs.
const REPEAT_STAGGER: Duration = Duration::from_secs(2);
/// Carriers that lose their link together dial together. Each repeats its first SYN at another moment
/// from here on, so that one of them reaches the relay soon after the link is back.
const FIRST_REPEAT: Duration = Duration::from_secs(1);
const TURNS: u32 = 8;
const MAX_ADDRESSES: usize = 4;
const MAX_TCP_ATTEMPTS: usize = 6;

/// A TCP connection to what should be the relay.
struct Dialed {
    tcp: Socket,
    addr: SocketAddr,
    congestion_control: String,
    /// When this connection was begun, name lookup excluded.
    started: Instant,
    packets: PacketSize,
}

impl CarrierPool {
    pub(super) async fn dial_link(self: &Arc<Self>, idx: usize) -> Result<Link> {
        let network = self.network_of(idx);
        self.count_dial(network);
        let (relay, packets) = (self.relay(), self.packet_size(idx));
        if network == Network::Extra {
            let port = relay.ports.own();
            return self.dial(&relay, network, port, packets, true).await;
        }
        let port = relay.ports.pick(idx);
        let dialed = self.dial(&relay, network, port, packets, true).await;
        match &dialed {
            Ok(_) => {}
            Err(e) if is_rejection(e) => relay.ports.opened(port),
            // Without any connection that works, this says nothing about the port.
            Err(_) if !self.is_let_in().await => relay.ports.learned_nothing(port),
            Err(_) => relay.ports.failed(port),
        }
        dialed
    }

    /// Opens a tunnel to `port` of `relay`. With `may_send_early` it may return before the relay has
    /// let this device in, so that what is sent first arrives sooner.
    pub(super) async fn dial(
        self: &Arc<Self>,
        relay: &Relay,
        network: Network,
        port: u16,
        packets: PacketSize,
        may_send_early: bool,
    ) -> Result<Link> {
        let is_ws = is_ws_url(&relay.name);
        let target = if is_ws {
            validate_ws_transport_security(&self.config)?;
            ws_dial_target(&relay.name.parse()?, is_plaintext_ws_url(&relay.name))?
        } else {
            relay.name.to_string()
        };
        let addrs = relay.addrs(network);
        let dialed = self
            .dial_tcp(&target, port, addrs, network, packets)
            .await?;
        let addr = dialed.addr;
        // TCP took one round trip. A few lost packets don't make a handshake this late.
        let is_late = 4 * dialed.started.elapsed() + LATE_HANDSHAKE;
        let handshake = async {
            if is_ws {
                self.open_ws(relay, port, dialed, may_send_early).await
            } else {
                self.open_mtls(relay, port, dialed).await
            }
        };
        let handshake = tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake);
        tokio::pin!(handshake);
        let done = tokio::select! {
            done = &mut handshake => done,
            () = tokio::time::sleep(is_late) => {
                let is_in_use = relay.name == self.relay().name;
                if packets == PacketSize::Full
                    && is_in_use
                    && self.accepted.load(Ordering::Relaxed)
                {
                    self.use_small_packets().await;
                    return Err(anyhow!("handshake stalled while another connection works"));
                }
                handshake.await
            }
        };
        match done {
            Ok(Ok(link)) => {
                relay.reached(network, addr);
                Ok(link)
            }
            Ok(Err(e)) => {
                // If other connections work, only this port is at fault.
                if !answered_as_a_server(&e) && !self.is_let_in().await {
                    addrs.was_someone_else(addr);
                }
                Err(e)
            }
            Err(_) => Err(anyhow!("handshake with the relay timed out")),
        }
    }

    async fn open_mtls(&self, relay: &Relay, port: u16, dialed: Dialed) -> Result<Link> {
        let tls_config = self
            .tls_config
            .clone()
            .ok_or_else(|| anyhow!("missing mTLS client config"))?;
        let send_queue = SendQueue::of(dialed.tcp.get_ref())?;
        let tls = TlsConnector::from(tls_config)
            .connect(self.server_name.clone(), dialed.tcp)
            .await?;
        relay.ports.opened(port);
        Ok(Link {
            relay: relay.clone(),
            port,
            packets: dialed.packets,
            io: LinkIo::Tls(Box::new(tls)),
            // TCP and TLS 1.3 take one round trip each.
            rtt_ms: rtt_estimate(dialed.started, 2),
            congestion_control: dialed.congestion_control,
            send_queue,
            // A relay can still refuse the certificate, but there is nothing to wait for.
            let_in: Arc::new(AtomicBool::new(true)),
        })
    }

    async fn open_ws(
        self: &Arc<Self>,
        relay: &Relay,
        port: u16,
        dialed: Dialed,
        may_send_early: bool,
    ) -> Result<Link> {
        let send_queue = SendQueue::of(dialed.tcp.get_ref())?;
        let uri: Uri = relay.name.parse()?;
        let stream = if is_plaintext_ws_url(&relay.name) {
            MaybeTlsStream::Plain(dialed.tcp)
        } else {
            let tls_config = self
                .tls_config
                .clone()
                .ok_or_else(|| anyhow!("missing TLS client config"))?;
            let host = uri.host().unwrap_or_default();
            let tls = TlsConnector::from(tls_config)
                .connect(skymux_net::parse_server_name(host)?, dialed.tcp)
                .await?;
            MaybeTlsStream::Rustls(tls)
        };
        let has_tls = matches!(stream, MaybeTlsStream::Rustls(_));
        // TCP and TLS 1.3 take one round trip each.
        let rtt_ms = rtt_estimate(dialed.started, if has_tls { 2 } else { 1 });
        let let_in = Arc::new(AtomicBool::new(false));
        let (pool, tells, to) = (self.clone(), let_in.clone(), relay.clone());
        let open = async move |early: Vec<u8>| {
            let request = pool
                .opening_request(&to.name, &early)
                .map_err(io::Error::other)?;
            let mut early_try = (!early.is_empty()).then(|| pool.early.try_out());
            let opening = tokio_tungstenite::client_async(request, stream);
            let opened = tokio::time::timeout(HANDSHAKE_TIMEOUT, opening)
                .await
                .map_err(|_| io::ErrorKind::TimedOut)?;
            let answer = match &opened {
                Ok((_, answer)) => Some(answer),
                Err(tungstenite::Error::Http(refusal)) => Some(refusal),
                Err(_) => None,
            };
            if let (Some(early_try), Some(answer)) = (&mut early_try, answer) {
                early_try.arrived = answer.headers().contains_key(EARLY_HEADER);
                if !early_try.arrived {
                    // Whoever answered may not be the relay, so this says nothing about the pass.
                    return Err(io::Error::other(format!(
                        "answer {} does not confirm the tunnel's first bytes",
                        answer.status()
                    )));
                }
            }
            let (ws, answer) = opened.map_err(to_io_error)?;
            tells.store(true, Ordering::Relaxed);
            to.ports.opened(port);
            let sisters = answer.headers().get(SISTERS_HEADER);
            let sisters = sisters.and_then(|s| s.to_str().ok()).unwrap_or_default();
            pool.note_sisters(&to.name, sisters);
            if let Some(named) = answer.headers().get(PORTS_HEADER) {
                let named = named.to_str().unwrap_or_default().split(',');
                let named = named.filter_map(|port| port.trim().parse().ok());
                if to.learn_ports(named) {
                    pool.ports_learned.notify_one();
                }
            }
            pool.relay_let_us_in(answer.headers().contains_key(SEALED_HEADER));
            io::Result::Ok(ws)
        };
        let sends_early =
            may_send_early && self.config.auth_token.is_some() && self.early.are_welcome();
        // Pages can't wait for the relay's answer when there is no other way to send them.
        let io = if !sends_early || self.is_let_in().await {
            WsIo::new(open(Vec::new()).await?)
        } else {
            let patience = Duration::from_secs_f64(rtt_ms / 1000.0 / 10.0).min(EARLY_PATIENCE);
            WsIo::opening(patience, Box::new(|early| Box::pin(open(early))))
        };
        Ok(Link {
            relay: relay.clone(),
            port,
            packets: dialed.packets,
            io: LinkIo::Ws(Box::new(io)),
            rtt_ms,
            congestion_control: "wss-tls13".to_string(),
            send_queue,
            let_in,
        })
    }

    /// Asks the relay to open a tunnel that begins with `early`. Sending `early` right after the
    /// request would do too, but web servers in front of a relay may drop what comes too soon.
    fn opening_request(&self, relay: &str, early: &[u8]) -> Result<Request> {
        let mut req = relay.into_client_request()?;
        if let Some(token) = &self.config.auth_token {
            let mut bearer = tunnel_authorization(token, early);
            let value = HeaderValue::from_str(&bearer);
            bearer.zeroize();
            let mut value = value?;
            value.set_sensitive(true);
            req.headers_mut().insert("Authorization", value);
        }
        if let Some(address) = &self.config.sister_of {
            let address = HeaderValue::from_str(address)?;
            req.headers_mut().insert(FROM_SISTER_HEADER, address);
        }
        Ok(req)
    }

    /// How long one round trip to `relay` takes. Times the TLS handshake, which only the relay itself
    /// can answer. The satellite modem on a plane may answer TCP in its place.
    pub(super) async fn time_to(&self, relay: &Relay) -> Result<Duration> {
        let uri: Uri = relay.name.parse()?;
        let plaintext = is_plaintext_ws_url(&relay.name);
        let target = ws_dial_target(&uri, plaintext)?;
        let addrs = relay.addrs(Network::Main);
        // Handshakes with large packets may never end on some networks.
        let packets = PacketSize::Small;
        let dialed = self
            .dial_tcp(&target, relay.ports.usual(), addrs, Network::Main, packets)
            .await?;
        let Some(tls_config) = self.tls_config.clone().filter(|_| !plaintext) else {
            return Ok(dialed.started.elapsed());
        };
        let name = skymux_net::parse_server_name(uri.host().unwrap_or_default())?;
        let t0 = Instant::now();
        let handshake = TlsConnector::from(tls_config).connect(name, dialed.tcp);
        match tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake).await? {
            Ok(_) => {
                relay.reached(Network::Main, dialed.addr);
                Ok(t0.elapsed())
            }
            Err(e) => {
                addrs.was_someone_else(dialed.addr);
                Err(e.into())
            }
        }
    }

    /// Connect to `port` of the host in `target` (`host:port`), whose addresses are kept in `addrs`
    /// with the port in `target`.
    async fn dial_tcp(
        &self,
        target: &str,
        port: u16,
        addrs: &RelayAddrs,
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
        let first_repeat = first_repeat(self.dials.fetch_add(1, Ordering::Relaxed));
        let connect = |addr: SocketAddr| async move {
            // Each attempt keeps its own start, because a repeat says nothing about the first.
            let started = Instant::now();
            let door = SocketAddr::new(addr.ip(), port);
            let tcp = match through {
                Some(network) => network.connect(door, packets).await?,
                None => skymux_net::connect(door, packets).await?,
            };
            anyhow::Ok((addr, tcp, started))
        };
        let looked_up = async {
            let (found, proven) = self.look_up(target, addrs, through).await?;
            let race = race_connect(&found, proven, first_repeat, connect);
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
                    let race = race_connect(&last_good, true, first_repeat, connect);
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
                // The relay may have moved: look its name up again next time. If other connections
                // work, only this port is out of reach.
                if !self.is_let_in().await {
                    addrs.forget();
                }
                return Err(e);
            }
        };
        if network == Network::Main {
            // Without it, answers may come a little later.
            let nudge = RadioNudge::new(tcp.local_addr()?.ip(), addr.ip()).unwrap_or_default();
            self.radio.set_network(nudge);
        }
        let tune = tune_tcp_stream(&tcp);
        Ok(Dialed {
            tcp: BufReader::with_capacity(SOCKET_READ_BUFFER, tcp),
            addr,
            congestion_control: tune.congestion_control,
            started,
            packets,
        })
    }

    /// Relay addresses, best first, and whether the first one is known to work.
    async fn look_up(
        &self,
        target: &str,
        known: &RelayAddrs,
        through: Option<&DeviceNetwork>,
    ) -> Result<(Vec<SocketAddr>, bool)> {
        // Carriers that start together share one lookup.
        let _only_one = known.lookup.lock().await;
        if let Candidates::Known { addrs, proven } = known.candidates() {
            return Ok((addrs, proven));
        }
        let lookup = async {
            match through {
                Some(network) => network.lookup(target).await,
                None => skymux_net::lookup(target.to_string()).await,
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

    /// Carry frames over `link` until it dies.
    pub(super) async fn serve_link(self: &Arc<Self>, idx: usize, link: Link) -> Result<()> {
        let Link {
            io,
            rtt_ms,
            congestion_control,
            send_queue,
            let_in,
            ..
        } = link;
        match io {
            LinkIo::Tls(tls) => {
                self.run_carrier_io(idx, *tls, rtt_ms, congestion_control, send_queue, let_in)
                    .await
            }
            LinkIo::Ws(ws) => {
                self.run_carrier_io(idx, *ws, rtt_ms, congestion_control, send_queue, let_in)
                    .await
            }
        }
    }
}

/// Whether `error` is an answer from a working web server, such as a refused pass or a relay that is
/// starting. A sign-in page can't answer over TLS under the relay's name.
fn answered_as_a_server(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| matches!(find(cause), Some(tungstenite::Error::Http(_))))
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

/// When the `dial`th dial repeats its first SYN.
fn first_repeat(dial: u32) -> Duration {
    FIRST_REPEAT + REPEAT_STAGGER * (dial % TURNS) / TURNS
}

/// Start a connection attempt per address, staggered, and return the first to succeed.
/// Once every address has been tried, repeat attempts join the ones still pending: the first after
/// `first_repeat`, and then one each `REPEAT_STAGGER`, so a SYN lost during a handoff is soon resent.
async fn race_connect<T, E, F, Fut>(
    addrs: &[SocketAddr],
    proven: bool,
    first_repeat: Duration,
    connect: F,
) -> std::result::Result<T, E>
where
    F: Fn(SocketAddr) -> Fut,
    Fut: Future<Output = std::result::Result<T, E>>,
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
        } else if started == addrs.len() {
            first_repeat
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
        let won = race_connect(&addrs, false, FIRST_REPEAT, |a| async move {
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
        let won = race_connect(&[addr("192.0.2.1:1")], true, FIRST_REPEAT, |a| {
            let nth = tries.fetch_add(1, Ordering::Relaxed);
            async move {
                if nth == 0 {
                    std::future::pending::<()>().await;
                }
                Ok::<_, Error>(a)
            }
        })
        .await;
        assert!(won.is_ok());
        assert_eq!(t0.elapsed(), FIRST_REPEAT);
    }

    #[test]
    fn carriers_that_dial_together_repeat_evenly_spread() {
        let repeats: Vec<_> = (0..=TURNS).map(first_repeat).collect();
        let between = |pair: &[Duration]| pair[1].checked_sub(pair[0]);
        let spacing = Some(REPEAT_STAGGER / TURNS);
        let once_around = &repeats[..TURNS as usize];
        assert!(once_around.windows(2).all(|pair| between(pair) == spacing));
        assert_eq!(repeats[TURNS as usize], FIRST_REPEAT);
    }

    #[tokio::test(start_paused = true)]
    async fn refused_everywhere_fails_without_waiting() {
        let addrs = ["[2001:db8::1]:1", "192.0.2.1:1"].map(addr);
        let t0 = Instant::now();
        let res: std::io::Result<()> = race_connect(&addrs, false, FIRST_REPEAT, |_| async {
            Err(Error::from(ErrorKind::ConnectionRefused))
        })
        .await;
        assert!(res.is_err());
        assert_eq!(t0.elapsed(), Duration::ZERO);
    }
}
