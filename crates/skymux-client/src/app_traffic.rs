//! Chooses how a connection from an app leaves the device: through the relay or directly.

use crate::app_stream::AppStream;
use crate::direct::DirectAccelerator;
use crate::direct_sites::DirectSites;
use crate::nearer::{same_name, Nearer, Trial};
use crate::pac::SIGN_IN_HOSTS;
use crate::proxy::{HttpClient, OneRequest, PlainRequest, Route};
use crate::race::{
    ask_directly, dial_sooner, wait_early_relay, Answer, Dialing, EarlyOutcome, Opened, Race, Won,
};
use anyhow::{anyhow, Result};
use skymux_core::{CallFlow, CarrierPool, MuxStream, StreamEvent, StreamWatch};
use skymux_net::EgressPolicy;
use skymux_proto::calls::is_call_port;
use std::collections::HashSet;
use std::io;
use std::net::{IpAddr, SocketAddrV4};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::oneshot;

/// How long an app waits for the relay before its connection goes directly instead.
const RELAY_WAIT: Duration = Duration::from_secs(2);
/// The same, once a wait has been in vain, so that a dead relay delays only the first connections.
const RELAY_RETRY_WAIT: Duration = Duration::from_millis(50);
/// How long an app may wait for an answer from a relay that is away, before it is told to ask again.
/// Most gaps are shorter, and the relay continues after those.
const LEFT_WAITING: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });
/// The only port a relay allows by default. It refuses others, and an app would see that as the
/// site being down, so they go directly.
const RELAY_PORT: u16 = 443;
const MAX_LEARNED: usize = 256;
/// An app that finishes encryption sends more than this. One that ends the connection with less has
/// turned the site's certificate down, as with a Wi-Fi that answers in the name of a site it blocks,
/// or was cut off.
const TURNED_DOWN: usize = 57;
/// A site that is near answers sooner than this, however slow it is itself and however full the link.
const SLOW_ANSWER: Duration = Duration::from_millis(400);

/// Carries app connections. Sites that are closer than the relay go directly, unless
/// [`always_relay`](Self::always_relay) says otherwise. On a phone SkyMux handles every app and so
/// must never leave them offline: what the relay can't carry, or can't carry right now, goes directly
/// too. Elsewhere it doesn't, see [`without_fallback`](Self::without_fallback).
pub struct AppTraffic {
    relay: Option<Arc<CarrierPool>>,
    direct: Arc<DirectAccelerator>,
    relay_takes_any_port: bool,
    falls_back: bool,
    /// Look a site up on the network after the relay got no answer from it, as it may be on board.
    finds_on_board: bool,
    chosen: Arc<DirectSites>,
    relay_down: AtomicBool,
    /// Hosts found to be on board after the relay could not reach them.
    learned: Mutex<HashSet<String>>,
    calls: Mutex<usize>,
    /// Where the relay steps aside. `None` if everything it can carry has to go through it.
    nearer: Option<Nearer>,
}

/// A call of an app. Until it is dropped, everything SkyMux carries leaves room for it.
pub struct Call(Arc<AppTraffic>);

impl Drop for Call {
    fn drop(&mut self) {
        self.0.count_call(|calls| calls - 1);
    }
}

impl AppTraffic {
    pub fn new(relay: Option<Arc<CarrierPool>>, direct: Arc<DirectAccelerator>) -> Self {
        Self {
            relay,
            direct,
            relay_takes_any_port: false,
            falls_back: true,
            finds_on_board: true,
            chosen: Arc::new(DirectSites::none()),
            relay_down: AtomicBool::new(false),
            learned: Mutex::default(),
            calls: Mutex::default(),
            nearer: Some(Nearer::new()),
        }
    }

    /// For a relay that allows every port. Only for tests, because relays don't say what they allow.
    pub fn relay_any_port(mut self) -> Self {
        self.relay_takes_any_port = true;
        self
    }

    /// Replaces the relay while it is down, and only then. For computers, where the network must not be
    /// able to draw sites away from a relay that works.
    pub fn only_when_down(mut self) -> Self {
        self.finds_on_board = false;
        self.relay_takes_any_port = true;
        self
    }

    /// Opens these sites without the relay.
    pub fn with_direct_sites(mut self, sites: Arc<DirectSites>) -> Self {
        self.chosen = sites;
        self
    }

    /// Uses the relay for sites that are closer without it too, for someone who wants sites to see the
    /// relay's address.
    pub fn always_relay(mut self, always: bool) -> Self {
        self.nearer = (!always).then(Nearer::new);
        self
    }

    /// Doesn't replace a relay that is down. For computers whose owner didn't ask for that: a proxy that
    /// quietly left the relay out would show sites an address that the person may have meant to hide.
    pub fn without_fallback(mut self) -> Self {
        self.falls_back = false;
        self.finds_on_board = false;
        self.relay_takes_any_port = true;
        self
    }

    /// Connect an app to `host:port` and copy both ways until they finish.
    pub async fn carry<S: AppStream>(self: Arc<Self>, app: S, host: &str, port: u16) -> Result<()> {
        match self.dial(host, port).await {
            Ok(conn) => self.tunnel(app, Vec::new(), conn, host, port).await,
            Err(e) => {
                let (reader, writer) = app.into_halves();
                S::reset(reader, writer);
                Err(e)
            }
        }
    }

    /// Addresses for `host:port` on the current network, for traffic the relay does not carry.
    /// Names that lead to this device or an unexpected private service are refused.
    pub async fn resolve_direct(&self, host: &str, port: u16) -> Result<Vec<IpAddr>> {
        self.direct.resolve_allowed(host, port).await
    }

    /// A place for an app's UDP socket on the relay's path for calls, if there is one that works.
    pub fn call_flow(&self) -> Option<CallFlow> {
        self.relay.as_ref()?.open_call_flow()
    }

    /// Whether the relay would carry a call to `peer`. Private addresses mean something else there.
    pub fn relay_carries_call_to(&self, peer: SocketAddrV4) -> bool {
        is_call_port(peer.port())
            && (self.relay_takes_any_port
                || EgressPolicy::default().check_addr(peer.into()).is_ok())
    }

    pub fn call_began(self: &Arc<Self>) -> Call {
        self.count_call(|calls| calls + 1);
        Call(self.clone())
    }

    fn count_call(&self, change: impl FnOnce(usize) -> usize) {
        // Held while the pool is told, so that it hears of changes in order.
        let mut calls = self.calls.lock().unwrap_or_else(|e| e.into_inner());
        *calls = change(*calls);
        if let Some(pool) = &self.relay {
            pool.set_call(*calls > 0);
        }
    }

    pub fn uses_relay(&self) -> bool {
        self.relay.is_some()
    }

    /// Called when a relayed connection closed before the server sent anything. If the host turns
    /// out to be on board the plane, the app's next try goes there directly.
    async fn check_if_on_board(&self, host: &str) {
        // An address may be reached by the relay and a private service here, so only names count.
        if host.parse::<IpAddr>().is_ok() || !self.direct.is_on_board(host).await {
            return;
        }
        let mut learned = self.learned.lock().unwrap_or_else(|e| e.into_inner());
        if learned.len() >= MAX_LEARNED {
            learned.clear();
        }
        learned.insert(same_name(host));
    }

    /// Forget what was learned from the previous network. Call it when the device changes network.
    pub fn network_changed(&self) {
        self.learned
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.direct.network_changed();
    }

    /// Whether the relay should carry `host` if it can.
    fn is_for_relay(&self, host: &str, port: u16) -> bool {
        !self.falls_back
            || (self.relay_takes_any_port || port == RELAY_PORT) && !self.goes_direct(host)
    }

    /// Connects through the relay, or directly if that isn't possible and may be.
    async fn dial_relay(&self, pool: &Arc<CarrierPool>, host: &str, port: u16) -> Result<AppConn> {
        let nobody = oneshot::channel().0;
        self.dial_relay_timed(pool, host, port, nobody).await
    }

    /// The same. `took` is told how long the relay needed to reach `host`, if it did.
    async fn dial_relay_timed(
        &self,
        pool: &Arc<CarrierPool>,
        host: &str,
        port: u16,
        took: oneshot::Sender<Duration>,
    ) -> Result<AppConn> {
        if !self.falls_back {
            return Ok(AppConn::Relayed(pool.open_timed(host, port, took).await?));
        }
        let wait = if self.relay_down.load(Ordering::Relaxed) {
            RELAY_RETRY_WAIT
        } else {
            RELAY_WAIT
        };
        let deadline = tokio::time::Instant::now() + wait;
        let opened = tokio::time::timeout_at(deadline, pool.open_timed(host, port, took)).await;
        match opened {
            Ok(Ok(stream)) if pool.is_connected().await => {
                self.relay_down.store(false, Ordering::Relaxed);
                Ok(AppConn::Relayed(stream))
            }
            Ok(Ok(stream)) => Ok(AppConn::EarlyRelay(stream, deadline, None)),
            _ => {
                self.relay_down.store(true, Ordering::Relaxed);
                Ok(AppConn::Direct(self.direct.dial(host, port).await?))
            }
        }
    }

    /// Connects both ways if nobody knows whether the site is near, and only directly if it was a
    /// moment ago. The relay takes over as soon as a direct connection would be no quicker.
    async fn dial_nearer(
        &self,
        nearer: &Nearer,
        trial: Trial,
        pool: &Arc<CarrierPool>,
        host: &str,
        port: u16,
    ) -> Result<AppConn> {
        let (direct, name) = (self.direct.clone(), host.to_string());
        let (tell, relay_took) = oneshot::channel();
        #[cfg(test)]
        let (tell, relay_took) = match trial.relay_takes {
            Some(time) => {
                let (pretend, pretended) = oneshot::channel();
                let _ = pretend.send(time);
                (tell, pretended)
            }
            None => (tell, relay_took),
        };
        let mut dialing = Box::pin(async move {
            let look_up = direct.look_up_public(&name, port);
            dial_sooner(look_up, direct.dial_public(&name, port), relay_took).await
        });
        if !trial.was_near {
            let relayed = self.dial_relay_timed(pool, host, port, tell);
            tokio::pin!(relayed);
            tokio::select! {
                biased;
                site = &mut dialing => {
                    if let Some(site) = site {
                        return Ok(AppConn::Near(site, trial));
                    }
                    nearer.note(&trial, false);
                    return relayed.await;
                }
                conn = &mut relayed => match conn {
                    Ok(AppConn::Relayed(relay)) => {
                        let race = Race {
                            relay,
                            direct: dialing,
                            sent: 0,
                        };
                        return Ok(AppConn::Racing(race, trial));
                    }
                    Ok(AppConn::EarlyRelay(relay, deadline, _)) => {
                        return Ok(AppConn::EarlyRelay(relay, deadline, Some((dialing, trial))));
                    }
                    Ok(conn) => return Ok(conn),
                    Err(e) => return match dialing.await {
                        Some(site) => Ok(AppConn::Near(site, trial)),
                        None => Err(e),
                    },
                },
            }
        }
        drop(tell);
        if let Some(site) = dialing.await {
            return Ok(AppConn::Near(site, trial));
        }
        nearer.note(&trial, false);
        self.dial_relay(pool, host, port).await
    }

    /// Carries an app over the better way of the two, once that is known.
    async fn tunnel_race<S: AppStream>(
        self: Arc<Self>,
        mut app: Opened<S>,
        race: Race,
        trial: Trial,
        host: &str,
        port: u16,
    ) -> Result<()> {
        match race.run(&mut app).await? {
            Won::Direct(site) => self.tunnel_near(app, site, trial, host, port).await,
            Won::Relay(stream, sent) => {
                self.note(&trial, false);
                let rest = app.first.split_off(sent);
                self.tunnel_relayed(app, rest, stream, host, port).await
            }
        }
    }

    /// Carries an app directly, but falls back to the relay if the site can't be used this way.
    async fn tunnel_near<S: AppStream>(
        self: Arc<Self>,
        mut app: Opened<S>,
        mut site: TcpStream,
        trial: Trial,
        host: &str,
        port: u16,
    ) -> Result<()> {
        let count = |bytes| self.direct.count_sent(bytes);
        let answer = tokio::select! {
            answer = ask_directly(&mut app, &mut site, count) => Some(answer?),
            () = self.direct.network_left() => None,
        };
        let answer = match answer {
            Some(answer) => answer,
            // Nothing is lost yet, so the relay can carry on.
            None if app.is_repeatable() => Answer::Refused,
            None => {
                let (reader, writer) = app.into_halves();
                S::reset(reader, writer);
                return Err(anyhow!("the device left the network"));
            }
        };
        if answer == Answer::Refused {
            self.note(&trial, false);
            let pool = self.relay.as_ref().ok_or_else(|| anyhow!("no relay"))?;
            let conn = self.dial_relay(pool, host, port).await;
            return match conn {
                Ok(AppConn::Relayed(stream)) => {
                    let first = std::mem::take(&mut app.first);
                    self.tunnel_relayed(app, first, stream, host, port).await
                }
                Ok(AppConn::EarlyRelay(stream, deadline, near)) => {
                    Box::pin(self.tunnel_early_relay(app, stream, deadline, near, host, port)).await
                }
                Ok(AppConn::Direct(site)) => {
                    let first = std::mem::take(&mut app.first);
                    let direct = self.direct.clone();
                    direct.tunnel(app, first, site, host, port).await
                }
                Ok(_) => unreachable!("the relay or its replacement"),
                Err(e) => {
                    let (reader, writer) = app.into_halves();
                    S::reset(reader, writer);
                    Err(e)
                }
            };
        }
        // Most connections are still open when the next one to the site begins.
        let is_near = match answer {
            Answer::Arrived(took) => took <= SLOW_ANSWER,
            _ => true,
        };
        self.note(&trial, is_near);
        let has_asked = !app.first.is_empty();
        let used = Arc::new(Used::default());
        let app = Watched::new(app, &used);
        let result = tokio::select! {
            result = self.direct.clone().tunnel(app, Vec::new(), site, host, port) => result,
            // Without this the app would wait for a connection that nothing can reach any more.
            () = self.direct.network_left() => Err(anyhow!("the device left the network")),
        };
        let turned_down = match answer {
            Answer::Arrived(_) => used.sent.load(Ordering::Relaxed) <= TURNED_DOWN,
            _ => has_asked && !used.replied.load(Ordering::Relaxed),
        };
        if turned_down {
            self.note(&trial, false);
        }
        result
    }

    fn note(&self, trial: &Trial, is_near: bool) {
        if let Some(nearer) = &self.nearer {
            nearer.note(trial, is_near);
        }
    }

    /// Sends repeatable handshake bytes while the relay's opening handshake is still in flight, so
    /// they travel in the tunnel upgrade request instead of waiting an extra round trip. Falls back
    /// directly and replays the buffered bytes if the relay never lets this device in.
    async fn tunnel_early_relay<S: AppStream>(
        self: Arc<Self>,
        mut app: Opened<S>,
        stream: MuxStream,
        deadline: tokio::time::Instant,
        near: Option<(Dialing, Trial)>,
        host: &str,
        port: u16,
    ) -> Result<()> {
        let pool = self.relay.clone().ok_or_else(|| anyhow!("no relay"))?;
        let (direct, mut trial) = match near {
            Some((direct, trial)) => (Some(direct), Some(trial)),
            None => (None, None),
        };
        let outcome = wait_early_relay(&pool, &mut app, stream, deadline, direct, || {
            if let Some(t) = trial.take() {
                self.note(&t, false);
            }
        })
        .await?;
        match outcome {
            EarlyOutcome::Direct(site) => {
                let trial = trial.ok_or_else(|| anyhow!("missing trial"))?;
                self.tunnel_near(app, site, trial, host, port).await
            }
            EarlyOutcome::Connected(stream, sent, direct) => {
                self.relay_down.store(false, Ordering::Relaxed);
                if let (Some(direct), Some(trial)) = (direct, trial) {
                    let race = Race {
                        relay: stream,
                        direct,
                        sent,
                    };
                    return self.tunnel_race(app, race, trial, host, port).await;
                }
                let rest = app.first.split_off(sent);
                self.tunnel_relayed(app, rest, stream, host, port).await
            }
            EarlyOutcome::Event(mut stream, sent, Some(StreamEvent::Data(data))) => {
                self.relay_down.store(false, Ordering::Relaxed);
                if let Some(trial) = trial {
                    self.note(&trial, false);
                }
                if app.forward_reply(&data).await.is_err() {
                    stream.send_rst();
                    return Ok(());
                }
                let rest = app.first.split_off(sent);
                self.tunnel_relayed(app, rest, stream, host, port).await
            }
            EarlyOutcome::Event(_, _, Some(StreamEvent::Fin)) => {
                self.relay_down.store(false, Ordering::Relaxed);
                let _ = app.close_reply().await;
                Ok(())
            }
            EarlyOutcome::Event(_, _, Some(StreamEvent::Rst) | None) => {
                self.relay_down.store(false, Ordering::Relaxed);
                let (reader, writer) = app.into_halves();
                S::reset(reader, writer);
                if self.finds_on_board {
                    self.check_if_on_board(host).await;
                }
                Ok(())
            }
            EarlyOutcome::Fallback => {
                self.relay_down.store(true, Ordering::Relaxed);
                let site = match self.direct.dial(host, port).await {
                    Ok(site) => site,
                    Err(e) => {
                        let (reader, writer) = app.into_halves();
                        S::reset(reader, writer);
                        return Err(e);
                    }
                };
                let first = std::mem::take(&mut app.first);
                self.direct
                    .clone()
                    .tunnel(app, first, site, host, port)
                    .await
            }
        }
    }

    async fn tunnel_relayed<S: AppStream>(
        self: Arc<Self>,
        app: S,
        early: Vec<u8>,
        stream: MuxStream,
        host: &str,
        port: u16,
    ) -> Result<()> {
        let pool = self.relay.clone().ok_or_else(|| anyhow!("no relay"))?;
        let used = Arc::new(Used::default());
        let app = Watched::new(app, &used);
        let watch = stream.watch();
        let result = tokio::select! {
            result = pool.clone().tunnel(app, early, stream, host, port) => result,
            // Browsers keep connections, so without this the choice would seem to do nothing.
            () = self.chosen.until(host, true) => return Err(anyhow!("now goes directly")),
            // Browsers also keep using a connection that nobody answers. When it closes, they ask
            // again on a new one.
            () = self.works_directly_instead(&pool, watch, host, port) => {
                return Err(anyhow!("the relay is away"));
            }
        };
        // It asks the Wi-Fi about the site. On a phone nothing else finds what is on board the plane.
        if self.finds_on_board && !used.replied.load(Ordering::Relaxed) {
            self.check_if_on_board(host).await;
        }
        result
    }

    /// Returns once an app has waited in vain for the relay while the site can be reached directly.
    /// Without an internet connection it can't, and then the relay is still the best hope.
    async fn works_directly_instead(
        &self,
        pool: &CarrierPool,
        stream: StreamWatch,
        host: &str,
        port: u16,
    ) {
        if !self.falls_back {
            return std::future::pending().await;
        }
        loop {
            pool.left_waiting(&stream, LEFT_WAITING).await;
            if self.direct.dial(host, port).await.is_ok() {
                return;
            }
        }
    }

    fn goes_direct(&self, host: &str) -> bool {
        let host = same_name(host);
        let signs_in = SIGN_IN_HOSTS.iter().any(|known| {
            host.strip_suffix(known)
                .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
        });
        signs_in
            || self
                .learned
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&host)
    }
}

pub(crate) enum AppConn {
    Relayed(MuxStream),
    /// Through a carrier whose opening handshake is still in flight, with its fallback deadline
    /// and any in-flight direct dial for a nearby-site race.
    EarlyRelay(MuxStream, tokio::time::Instant, Option<(Dialing, Trial)>),
    Direct(TcpStream),
    /// Directly, because that was quicker than the relay can be.
    Near(TcpStream, Trial),
    /// Through the relay, unless the site turns out to be near.
    Racing(Race, Trial),
    /// The same because the person chose this site. It ends when they change their mind.
    Chosen(TcpStream),
}

impl Route for AppTraffic {
    type Conn = AppConn;

    async fn dial(self: &Arc<Self>, host: &str, port: u16) -> Result<AppConn> {
        if self.relay.is_some() && self.chosen.contains(host) {
            return Ok(AppConn::Chosen(self.direct.dial(host, port).await?));
        }
        let for_relay = self.is_for_relay(host, port);
        if let Some(pool) = self.relay.as_ref().filter(|_| for_relay) {
            let nearer = self.nearer.as_ref();
            let trial = nearer.and_then(|nearer| Some((nearer, nearer.trial(pool, host, port)?)));
            return match trial {
                Some((nearer, trial)) => self.dial_nearer(nearer, trial, pool, host, port).await,
                None => self.dial_relay(pool, host, port).await,
            };
        }
        Ok(AppConn::Direct(self.direct.dial(host, port).await?))
    }

    async fn tunnel<S: AppStream>(
        self: Arc<Self>,
        app: S,
        early: Vec<u8>,
        conn: AppConn,
        host: &str,
        port: u16,
    ) -> Result<()> {
        match conn {
            AppConn::Relayed(stream) => self.tunnel_relayed(app, early, stream, host, port).await,
            AppConn::EarlyRelay(stream, deadline, near) => {
                let app = Opened::new(app, early);
                self.tunnel_early_relay(app, stream, deadline, near, host, port)
                    .await
            }
            AppConn::Direct(site) => {
                let direct = self.direct.clone();
                direct.tunnel(app, early, site, host, port).await
            }
            AppConn::Near(site, trial) => {
                let app = Opened::new(app, early);
                self.tunnel_near(app, site, trial, host, port).await
            }
            AppConn::Racing(race, trial) => {
                let app = Opened::new(app, early);
                self.tunnel_race(app, race, trial, host, port).await
            }
            AppConn::Chosen(site) => tokio::select! {
                result = self.direct.clone().tunnel(app, early, site, host, port) => result,
                () = self.chosen.until(host, false) => Err(anyhow!("now goes through the relay")),
            },
        }
    }

    async fn plain_http(
        self: Arc<Self>,
        client: HttpClient,
        request: PlainRequest,
        conn: AppConn,
    ) -> Result<()> {
        match (conn, &self.relay) {
            (AppConn::Relayed(stream), Some(pool)) => {
                pool.clone().plain_http(client, request, stream).await
            }
            (AppConn::Direct(site), _) => {
                self.direct.clone().plain_http(client, request, site).await
            }
            // The app's next request may be for a site that belongs on the relay.
            (conn, _) => {
                let (host, port) = (request.host.clone(), request.port);
                let (head, app) = OneRequest::new(client, request);
                self.tunnel(app, head, conn, &host, port).await
            }
        }
    }
}

/// What went through an app's connection.
#[derive(Default)]
struct Used {
    /// The app was sent something.
    replied: AtomicBool,
    /// How much the app sent.
    sent: AtomicUsize,
}

/// An app's connection that notes how it is used.
struct Watched<S> {
    app: S,
    used: Arc<Used>,
}

struct WatchedReader<R> {
    reader: R,
    used: Arc<Used>,
}

struct WatchedWriter<W> {
    writer: W,
    used: Arc<Used>,
}

impl<S> Watched<S> {
    fn new(app: S, used: &Arc<Used>) -> Self {
        let used = used.clone();
        Self { app, used }
    }
}

impl<S: AppStream> AppStream for Watched<S> {
    type Reader = WatchedReader<S::Reader>;
    type Writer = WatchedWriter<S::Writer>;

    fn into_halves(self) -> (Self::Reader, Self::Writer) {
        let (reader, writer) = self.app.into_halves();
        let used = self.used.clone();
        let reader = WatchedReader { reader, used };
        let used = self.used;
        (reader, WatchedWriter { writer, used })
    }

    fn reset(reader: Self::Reader, writer: Self::Writer) {
        S::reset(reader.reader, writer.writer);
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for WatchedReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.reader).poll_read(cx, buf);
        let read = buf.filled().len() - before;
        self.used.sent.fetch_add(read, Ordering::Relaxed);
        result
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for WatchedWriter<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.used.replied.store(true, Ordering::Relaxed);
        Pin::new(&mut self.writer).poll_write(cx, data)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.writer).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.writer).poll_shutdown(cx)
    }
}

#[cfg(test)]
#[path = "app_traffic_tests.rs"]
mod tests;
