//! Racing connection attempts, and reusing the loser of a race.

use super::accelerator::{smoothed, DirectAccelerator, Name, NetworkState, Spare};
use super::destination::{embedded_ipv4, is_private_network, is_self_connection};
use anyhow::{anyhow, Result};
use socket2::{SockRef, TcpKeepalive};
use std::collections::VecDeque;
use std::io::ErrorKind;
use std::mem::MaybeUninit;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::task::JoinSet;

/// Shortest wait, so ordinary jitter on a fast link does not trigger extra attempts.
const MIN_HEDGE_DELAY: Duration = Duration::from_millis(150);
const DIAL_TIMEOUT: Duration = Duration::from_secs(12);
/// Attempts to make even when DNS gave a single address.
const MIN_ATTEMPTS: usize = 3;
const MAX_ATTEMPTS: usize = 6;
/// How long to try IPv4 first after IPv6 lost a race it started ahead in.
const PREFER_V4_FOR: Duration = Duration::from_secs(300);

/// How long the losing half of a race stays open for the next connection to the same host.
/// Kept well under common server handshake timeouts.
const SPARE_MAX_AGE: Duration = Duration::from_secs(5);
const MAX_SPARES: usize = 32;
/// Finds connections whose peer vanished. Rare enough not to keep a phone's radio awake.
const KEEPALIVE_IDLE: Duration = Duration::from_secs(300);

pub(super) struct Attempt {
    pub(super) ip: IpAddr,
    pub(super) is_first: bool,
    pub(super) took: Duration,
    pub(super) res: std::io::Result<TcpStream>,
}

struct Dialed {
    stream: TcpStream,
    /// Whether an attempt other than the first won.
    hedge_won: bool,
}

impl DirectAccelerator {
    /// Connect directly to `host:port`, racing further attempts while earlier ones are pending.
    pub async fn dial_hedged(self: &Arc<Self>, host: &str, port: u16) -> Result<TcpStream> {
        let host = host.to_ascii_lowercase();
        if let Some(stream) = self.take_spare(&host, port) {
            self.streams_opened.fetch_add(1, Ordering::Relaxed);
            return Ok(stream);
        }
        match self.resolve_and_race(&host, port).await {
            Ok(dialed) => {
                self.streams_opened.fetch_add(1, Ordering::Relaxed);
                if dialed.hedge_won {
                    self.hedged_wins.fetch_add(1, Ordering::Relaxed);
                }
                Ok(dialed.stream)
            }
            Err(e) => {
                self.failed_dials.fetch_add(1, Ordering::Relaxed);
                Err(e)
            }
        }
    }

    /// The same, but only to a site on the internet. A name that leads to a private address belongs to
    /// a service on this network, or to a site for which the network made an answer up.
    pub(crate) async fn dial_public(self: &Arc<Self>, host: &str, port: u16) -> Result<TcpStream> {
        let host = host.to_ascii_lowercase();
        // Only these addresses, because another look at the name might lead to a private one.
        let addrs = self.look_up_public(&host, port).await?;
        let is_checked = |site: &TcpStream| {
            let peer = site.peer_addr();
            peer.is_ok_and(|peer| addrs.contains(&peer.ip()))
        };
        if let Some(site) = self.take_spare(&host, port).filter(is_checked) {
            self.streams_opened.fetch_add(1, Ordering::Relaxed);
            return Ok(site);
        }
        match self.race(&host, port, &addrs).await {
            Ok(dialed) => {
                self.streams_opened.fetch_add(1, Ordering::Relaxed);
                Ok(dialed.stream)
            }
            Err(e) => {
                self.failed_dials.fetch_add(1, Ordering::Relaxed);
                // The site may have moved since it was looked up.
                self.network().dns.remove(&self.name(&host, port));
                Err(e)
            }
        }
    }

    /// Remembers the address for [`dial_public`](Self::dial_public), and fails if that would.
    pub(crate) async fn look_up_public(
        self: &Arc<Self>,
        host: &str,
        port: u16,
    ) -> Result<Vec<IpAddr>> {
        let addrs: Vec<IpAddr> = match host.parse() {
            Ok(ip) => {
                self.check_destination(ip, port, true)?;
                vec![ip]
            }
            Err(_) => {
                let host = host.to_ascii_lowercase();
                self.resolve_allowed(&host, port).await?
            }
        };
        let is_private = |ip| is_private_network(embedded_ipv4(ip));
        if addrs.iter().copied().any(is_private) {
            return Err(anyhow!("{host}:{port} is on this network"));
        }
        Ok(addrs)
    }

    async fn resolve_and_race(self: &Arc<Self>, host: &str, port: u16) -> Result<Dialed> {
        if let Ok(ip) = host.parse::<IpAddr>() {
            self.check_destination(ip, port, true)?;
            return self.race(host, port, &[ip]).await;
        }
        let (addrs, cached) = self.resolve(host, port).await?;
        let addrs = self.allowed_addrs(&addrs, port)?;
        let err = match self.race(host, port, &addrs).await {
            Ok(dialed) => return Ok(dialed),
            Err(e) => e,
        };
        self.network().dns.remove(&self.name(host, port));
        if !cached {
            return Err(err);
        }
        // The host may have moved since the answer was cached.
        let (current, _) = self.resolve(host, port).await?;
        let current = self.allowed_addrs(&current, port)?;
        if current.iter().all(|ip| addrs.contains(ip)) {
            return Err(err);
        }
        self.race(host, port, &current).await
    }

    fn hedge_delay(&self) -> Duration {
        match self.network().connect_ewma {
            Some(rtt) => (rtt * 2).max(MIN_HEDGE_DELAY).min(self.max_hedge_delay),
            None => self.max_hedge_delay,
        }
    }

    async fn race(self: &Arc<Self>, host: &str, port: u16, addrs: &[IpAddr]) -> Result<Dialed> {
        let (prefer_v4, generation) = {
            let net = self.network();
            let prefer = net.prefer_v4_until.is_some_and(|t| t > Instant::now());
            (prefer, net.generation)
        };
        let mut queue = attempt_order(addrs, prefer_v4);
        let first = queue.front().copied();
        let delay = self.hedge_delay();
        let deadline = tokio::time::Instant::now() + DIAL_TIMEOUT;
        let mut attempts: JoinSet<Attempt> = JoinSet::new();
        let mut raced = false;
        let mut last_err = None;

        loop {
            if let Some(ip) = queue.pop_front() {
                let is_first = !raced;
                raced = true;
                self.sent();
                attempts.spawn(async move {
                    let start = Instant::now();
                    let res = TcpStream::connect(SocketAddr::new(ip, port)).await;
                    Attempt {
                        ip,
                        is_first,
                        took: start.elapsed(),
                        res,
                    }
                });
            } else if attempts.is_empty() {
                return Err(match last_err {
                    Some(e) => anyhow!("direct connect to {host}:{port} failed: {e}"),
                    None => anyhow!("no address to connect to for {host}:{port}"),
                });
            }
            let wake = if queue.is_empty() {
                deadline
            } else {
                deadline.min(tokio::time::Instant::now() + delay)
            };
            let finished = tokio::select! {
                biased;
                Some(joined) = attempts.join_next() => joined?,
                _ = tokio::time::sleep_until(wake) => {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(anyhow!("direct connect to {host}:{port} timed out"));
                    }
                    continue;
                }
            };
            let Attempt {
                ip,
                is_first,
                took,
                res,
            } = finished;
            let stream = match res {
                Ok(stream) => stream,
                Err(e) => {
                    // An address that answers with an error will not do better on a retry.
                    queue.retain(|queued| *queued != ip);
                    last_err = Some(e);
                    continue;
                }
            };
            // Connecting to one of this device's own addresses uses that address at both ends.
            if !self.allow_loopback && is_self_connection(&stream) {
                return Err(anyhow!("{host}:{port} is this device; blocked"));
            }
            tune(&stream);
            self.connected(&stream);
            {
                let name = self.name(host, port);
                let mut net = self.network();
                if net.generation == generation {
                    net.won(&name, ip, took, first);
                }
            }
            self.keep_loser(attempts, host, port, generation);
            return Ok(Dialed {
                stream,
                hedge_won: !is_first,
            });
        }
    }

    /// Hold on to one connection that lost the race. Its handshake is already paid for, so the
    /// next connection to this host can skip a round trip.
    pub(super) fn keep_loser(
        self: &Arc<Self>,
        mut attempts: JoinSet<Attempt>,
        host: &str,
        port: u16,
        generation: u64,
    ) {
        if attempts.is_empty() {
            return;
        }
        let (accel, key) = (Arc::downgrade(self), (host.to_string(), port));
        let allow_loopback = self.allow_loopback;
        tokio::spawn(async move {
            let connected = tokio::time::timeout(SPARE_MAX_AGE, async {
                while let Some(joined) = attempts.join_next().await {
                    if let Ok(Attempt {
                        res: Ok(stream), ..
                    }) = joined
                    {
                        if allow_loopback || !is_self_connection(&stream) {
                            return Some(stream);
                        }
                    }
                }
                None
            });
            let Ok(Some(stream)) = connected.await else {
                return;
            };
            drop(attempts);
            tune(&stream);
            let opened_at = Instant::now();
            {
                let Some(accel) = accel.upgrade() else { return };
                let mut net = accel.network();
                if net.generation != generation
                    || net.spares.len() >= MAX_SPARES
                    || net.spares.contains_key(&key)
                {
                    return;
                }
                net.spares.insert(key.clone(), Spare { stream, opened_at });
            }
            tokio::time::sleep(SPARE_MAX_AGE).await;
            if let Some(accel) = accel.upgrade() {
                let mut net = accel.network();
                if net
                    .spares
                    .get(&key)
                    .is_some_and(|s| s.opened_at == opened_at)
                {
                    net.spares.remove(&key);
                }
            }
        });
    }

    fn take_spare(&self, host: &str, port: u16) -> Option<TcpStream> {
        let spare = self.network().spares.remove(&(host.to_string(), port))?;
        if spare.opened_at.elapsed() >= SPARE_MAX_AGE {
            return None;
        }
        // Peeking tells an idle connection (would block) or a waiting greeting (data) from one
        // the server has closed (end of stream or error).
        let mut byte = [MaybeUninit::uninit()];
        match SockRef::from(&spare.stream).peek(&mut byte) {
            Ok(0) => None,
            Ok(_) => Some(spare.stream),
            Err(e) if e.kind() == ErrorKind::WouldBlock => Some(spare.stream),
            Err(_) => None,
        }
    }
}

impl NetworkState {
    /// Learn from a finished race: the winning address goes first next time.
    fn won(&mut self, name: &Name, winner: IpAddr, took: Duration, first: Option<IpAddr>) {
        self.connect_ewma = Some(smoothed(self.connect_ewma, took));
        if winner.is_ipv4() && first.is_some_and(|ip| ip.is_ipv6()) {
            self.prefer_v4_until = Some(Instant::now() + PREFER_V4_FOR);
        }
        if let Some(entry) = self.dns.get_mut(name) {
            if let Some(pos) = entry.addrs.iter().position(|ip| *ip == winner) {
                entry.addrs[..=pos].rotate_right(1);
            }
        }
    }
}

/// Order addresses for racing: alternate IPv6 and IPv4, starting with the resolver's first
/// choice, and repeat short lists because a lone SYN may simply have been lost.
pub(super) fn attempt_order(addrs: &[IpAddr], prefer_v4: bool) -> VecDeque<IpAddr> {
    let v4_first = prefer_v4 || addrs.first().is_some_and(|ip| ip.is_ipv4());
    let (a, b): (Vec<IpAddr>, Vec<IpAddr>) = addrs.iter().partition(|ip| ip.is_ipv4() == v4_first);
    let mut order = VecDeque::new();
    for i in 0..a.len().max(b.len()) {
        order.extend(a.get(i));
        order.extend(b.get(i));
    }
    order.truncate(MAX_ATTEMPTS);
    let distinct = order.len();
    for i in 0..MIN_ATTEMPTS.saturating_sub(distinct) {
        order.extend(order.get(i).copied());
    }
    order
}

fn tune(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
    let _ = SockRef::from(stream).set_tcp_keepalive(&TcpKeepalive::new().with_time(KEEPALIVE_IDLE));
}
