//! Chooses how a connection from an app leaves the device: through the relay or directly.

use crate::app_stream::AppStream;
use crate::direct::DirectAccelerator;
use crate::direct_sites::DirectSites;
use crate::pac::SIGN_IN_HOSTS;
use crate::proxy::{HttpClient, OneRequest, PlainRequest, Route};
use anyhow::{anyhow, Result};
use skymux_core::{CallFlow, CarrierPool, MuxStream, StreamWatch};
use skymux_net::EgressPolicy;
use skymux_proto::calls::is_call_port;
use std::collections::HashSet;
use std::io;
use std::net::{IpAddr, SocketAddrV4};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::AsyncWrite;
use tokio::net::TcpStream;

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

/// Carries app connections. On a phone SkyMux handles every app and so must never leave them
/// offline: what the relay can't carry, or can't carry right now, goes directly. Elsewhere only the
/// sites that someone chose do, see [`only_chosen_go_direct`](Self::only_chosen_go_direct).
pub struct AppTraffic {
    relay: Option<Arc<CarrierPool>>,
    direct: Arc<DirectAccelerator>,
    relay_takes_any_port: bool,
    falls_back: bool,
    chosen: Arc<DirectSites>,
    relay_down: AtomicBool,
    /// Hosts found to be on board after the relay could not reach them.
    learned: Mutex<HashSet<String>>,
    calls: Mutex<usize>,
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
            chosen: Arc::new(DirectSites::none()),
            relay_down: AtomicBool::new(false),
            learned: Mutex::default(),
            calls: Mutex::default(),
        }
    }

    /// For a relay that allows every port. Only for tests, because relays don't say what they allow.
    pub fn relay_any_port(mut self) -> Self {
        self.relay_takes_any_port = true;
        self
    }

    /// Opens these sites without the relay.
    pub fn with_direct_sites(mut self, sites: Arc<DirectSites>) -> Self {
        self.chosen = sites;
        self
    }

    /// Never connects directly by itself, only to the chosen sites. For computers, where a proxy
    /// that quietly left the relay out would show sites an address that the person meant to hide.
    pub fn only_chosen_go_direct(mut self) -> Self {
        self.falls_back = false;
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
        learned.insert(host.to_string());
    }

    /// Forget what was learned from the previous network. Call it when the device changes network.
    pub fn network_changed(&self) {
        self.learned
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.direct.network_changed();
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
        let signs_in = SIGN_IN_HOSTS.iter().any(|known| {
            host.strip_suffix(known)
                .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
        });
        signs_in
            || self
                .learned
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(host)
    }
}

pub(crate) enum AppConn {
    Relayed(MuxStream),
    Direct(TcpStream),
    /// The same because the person chose this site. It ends when they change their mind.
    Chosen(TcpStream),
}

impl Route for AppTraffic {
    type Conn = AppConn;

    async fn dial(self: &Arc<Self>, host: &str, port: u16) -> Result<AppConn> {
        if self.relay.is_some() && self.chosen.contains(host) {
            return Ok(AppConn::Chosen(self.direct.dial(host, port).await?));
        }
        if let Some(pool) = self.relay.as_ref().filter(|_| !self.falls_back) {
            return Ok(AppConn::Relayed(pool.dial(host, port).await?));
        }
        let relayed = (port == RELAY_PORT || self.relay_takes_any_port) && !self.goes_direct(host);
        if let Some(pool) = self.relay.as_ref().filter(|_| relayed) {
            let wait = if self.relay_down.load(Ordering::Relaxed) {
                RELAY_RETRY_WAIT
            } else {
                RELAY_WAIT
            };
            let opened = async {
                let stream = pool.dial(host, port).await?;
                // The stream may be ahead of the relay's consent. Without that, go direct.
                pool.connected().await;
                anyhow::Ok(stream)
            };
            let opened = tokio::time::timeout(wait, opened).await;
            self.relay_down
                .store(!matches!(opened, Ok(Ok(_))), Ordering::Relaxed);
            if let Ok(Ok(stream)) = opened {
                return Ok(AppConn::Relayed(stream));
            }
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
        match (conn, &self.relay) {
            (AppConn::Relayed(stream), Some(pool)) => {
                let replied = Arc::new(AtomicBool::new(false));
                let app = Watched {
                    app,
                    replied: replied.clone(),
                };
                let watch = stream.watch();
                let result = tokio::select! {
                    result = pool.clone().tunnel(app, early, stream, host, port) => result,
                    // Browsers keep connections, so without this the choice would seem to do nothing.
                    () = self.chosen.until(host, true) => return Err(anyhow!("now goes directly")),
                    // Browsers also keep using a connection that nobody answers. When it closes,
                    // they ask again on a new one.
                    () = self.works_directly_instead(pool, watch, host, port) => {
                        return Err(anyhow!("the relay is away"));
                    }
                };
                if self.falls_back && !replied.load(Ordering::Relaxed) {
                    self.check_if_on_board(host).await;
                }
                result
            }
            (AppConn::Direct(site), _) => {
                self.direct
                    .clone()
                    .tunnel(app, early, site, host, port)
                    .await
            }
            (AppConn::Chosen(site), _) => tokio::select! {
                result = self.direct.clone().tunnel(app, early, site, host, port) => result,
                () = self.chosen.until(host, false) => Err(anyhow!("now goes through the relay")),
            },
            (AppConn::Relayed(_), None) => unreachable!("only a relay opens relayed connections"),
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
            // The app's next request may be for a site that belongs on the relay.
            (AppConn::Chosen(site), _) => {
                let (host, port) = (request.host.clone(), request.port);
                let (head, app) = OneRequest::new(client, request);
                self.tunnel(app, head, AppConn::Chosen(site), &host, port)
                    .await
            }
            (AppConn::Direct(site), _) => {
                self.direct.clone().plain_http(client, request, site).await
            }
            (AppConn::Relayed(_), None) => unreachable!("only a relay opens relayed connections"),
        }
    }
}

/// An app's connection that remembers whether the app was sent anything.
struct Watched<S> {
    app: S,
    replied: Arc<AtomicBool>,
}

struct WatchedWriter<W> {
    writer: W,
    replied: Arc<AtomicBool>,
}

impl<S: AppStream> AppStream for Watched<S> {
    type Reader = S::Reader;
    type Writer = WatchedWriter<S::Writer>;

    fn into_halves(self) -> (Self::Reader, Self::Writer) {
        let (reader, writer) = self.app.into_halves();
        let replied = self.replied;
        (reader, WatchedWriter { writer, replied })
    }

    fn reset(reader: Self::Reader, writer: Self::Writer) {
        S::reset(reader, writer.writer);
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for WatchedWriter<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.replied.store(true, Ordering::Relaxed);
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
mod tests {
    use super::*;
    use crate::proxy::express::LocalPages;
    use crate::proxy::http::handle_http;
    use skymux_core::PoolConfig;
    use skymux_relay::{run_ws_relay, NoApp, RelayConfig};
    use std::net::SocketAddr;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpSocket};

    async fn site() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut app, _)) = listener.accept().await {
                let mut request = [0; 1024];
                let _ = app.read(&mut request).await;
                let _ = app.write_all(b"HTTP/1.1 204 No Content\r\n\r\n").await;
            }
        });
        address
    }

    async fn through_proxy(traffic: &Arc<AppTraffic>, request: &str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut app = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (proxy_side, _) = listener.accept().await.unwrap();
        tokio::spawn(handle_http(
            proxy_side,
            traffic.clone(),
            None,
            LocalPages::default(),
        ));
        app.write_all(request.as_bytes()).await.unwrap();
        let mut reply = String::new();
        app.read_to_string(&mut reply).await.unwrap();
        reply
    }

    /// The pool keeps calling this address until the test program ends, so the port stays taken.
    /// Once free, it could go to a server in another test, which would get those calls.
    fn dead_relay() -> Arc<CarrierPool> {
        let nobody = TcpSocket::new_v4().unwrap();
        nobody.bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let address = nobody.local_addr().unwrap();
        // It never listens, so every connection is refused.
        std::mem::forget(nobody);
        relay_at(address)
    }

    fn relay_at(address: SocketAddr) -> Arc<CarrierPool> {
        let relay_addr = format!("ws://{address}/mux");
        CarrierPool::start_ws(PoolConfig {
            relay_addr,
            server_name: "localhost".into(),
            num_carriers: 2,
            optimistic_open: true,
            priority_scheduling: true,
            blackhole_watchdog: true,
            auth_token: Some("a-token-for-this-test-of-32-or-more".into()),
            allow_insecure_ws: true,
            relay_spki_pin_sha256: None,
            relay_ports: Vec::new(),
            sister_of: None,
            relay_addr_file: None,
        })
        .unwrap()
    }

    /// Stands in front of a relay, as a hosting service does: while the relay is away it still
    /// accepts connections, and closes them after a moment.
    async fn front_of(relay: SocketAddr, away: tokio::sync::watch::Receiver<bool>) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut device, _)) = listener.accept().await {
                let mut away = away.clone();
                tokio::spawn(async move {
                    if *away.borrow() {
                        return tokio::time::sleep(Duration::from_millis(300)).await;
                    }
                    let mut relay = TcpStream::connect(relay).await.unwrap();
                    tokio::select! {
                        _ = tokio::io::copy_bidirectional(&mut device, &mut relay) => {}
                        _ = away.wait_for(|away| *away) => {}
                    }
                });
            }
        });
        address
    }

    #[tokio::test]
    async fn an_open_site_is_let_go_when_the_relay_goes_away() {
        let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_addr = relay.local_addr().unwrap();
        drop(relay);
        let config = RelayConfig {
            listen_addr: relay_addr.to_string(),
            egress_policy: EgressPolicy {
                allow_loopback: true,
                allow_private: false,
                allowed_ports: None,
            },
            ..RelayConfig::default()
        };
        let token = "a-token-for-this-test-of-32-or-more".to_string();
        tokio::spawn(run_ws_relay(config, token, Arc::new(NoApp)));
        let (go_away, away) = tokio::sync::watch::channel(false);
        let pool = relay_at(front_of(relay_addr, away).await);
        tokio::time::timeout(Duration::from_secs(5), pool.connected())
            .await
            .unwrap();

        // A site that keeps connections and answers every request.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let site = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut app, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut request = [0; 1024];
                    while let Ok(1..) = app.read(&mut request).await {
                        let _ = app.write_all(b"page").await;
                    }
                });
            }
        });
        let direct = Arc::new(DirectAccelerator::new().allow_loopback());
        let traffic = Arc::new(AppTraffic::new(Some(pool.clone()), direct).relay_any_port());
        let open = async || {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let app = TcpStream::connect(listener.local_addr().unwrap());
            let (app, accepted) = tokio::join!(app, listener.accept());
            tokio::spawn(
                traffic
                    .clone()
                    .carry(accepted.unwrap().0, "127.0.0.1", site.port()),
            );
            app.unwrap()
        };
        let ask = async |app: &mut TcpStream| {
            let mut page = [0; 4];
            app.write_all(b"GET").await.unwrap();
            app.read(&mut page).await.unwrap_or(0)
        };
        let (mut asking, mut quiet) = (open().await, open().await);
        assert_eq!(ask(&mut asking).await, 4);
        assert_eq!(ask(&mut quiet).await, 4);

        go_away.send(true).unwrap();
        let told = tokio::time::timeout(Duration::from_secs(10), ask(&mut asking)).await;
        assert_eq!(told, Ok(0), "the app still waits for the relay");
        assert_eq!(
            ask(&mut open().await).await,
            4,
            "asking again goes directly"
        );
        // Nobody waits for this one, so it continues when the relay is back.
        go_away.send(false).unwrap();
        tokio::time::timeout(Duration::from_secs(20), pool.connected())
            .await
            .unwrap();
        let answered = tokio::time::timeout(Duration::from_secs(20), ask(&mut quiet)).await;
        assert_eq!(answered, Ok(4));
    }

    #[tokio::test]
    async fn without_the_fallback_only_a_chosen_site_leaves_the_relay_out() {
        let direct = Arc::new(DirectAccelerator::new().allow_loopback());
        let sites = Arc::new(DirectSites::new(&["127.0.0.1"]).unwrap());
        let traffic = AppTraffic::new(Some(dead_relay()), direct);
        let traffic = Arc::new(traffic.with_direct_sites(sites).only_chosen_go_direct());
        let site = site().await;
        let chosen = format!("GET http://{site}/ HTTP/1.1\r\n\r\n");
        let other = format!("GET http://localhost:{}/ HTTP/1.1\r\n\r\n", site.port());

        let reply = through_proxy(&traffic, &chosen).await;
        assert_eq!(reply, "HTTP/1.1 204 No Content\r\n\r\n");
        let alone = through_proxy(&traffic, &other);
        if let Ok(reply) = tokio::time::timeout(Duration::from_secs(1), alone).await {
            assert!(!reply.contains("204"), "{reply}");
        }
    }

    /// What a chosen site gets, and what the app gets, when it sends `first` for that site and then
    /// `later`. The site answers `answer` in between. It keeps the connection although it was asked
    /// to close it, and once it hears that nothing follows, it sends one more answer.
    async fn talk_to_site(first: &str, answer: &str, later: &str) -> (String, String) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let site = listener.local_addr().unwrap();
        let direct = Arc::new(DirectAccelerator::new().allow_loopback());
        let sites = Arc::new(DirectSites::new(&["127.0.0.1"]).unwrap());
        let traffic = AppTraffic::new(Some(dead_relay()), direct);
        let traffic = Arc::new(traffic.with_direct_sites(sites).only_chosen_go_direct());

        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut app = TcpStream::connect(proxy.local_addr().unwrap())
            .await
            .unwrap();
        let (proxy_side, _) = proxy.accept().await.unwrap();
        tokio::spawn(handle_http(
            proxy_side,
            traffic,
            None,
            LocalPages::default(),
        ));
        let first = first.replace("SITE", &format!("http://{site}"));
        app.write_all(first.as_bytes()).await.unwrap();
        let (mut conn, _) = listener.accept().await.unwrap();
        let mut got = vec![0; 4096];
        let n = conn.read(&mut got).await.unwrap();
        got.truncate(n);
        conn.write_all(answer.as_bytes()).await.unwrap();
        let mut reply = vec![0; answer.len()];
        app.read_exact(&mut reply).await.unwrap();

        app.write_all(later.as_bytes()).await.unwrap();
        app.shutdown().await.unwrap();
        conn.read_to_end(&mut got).await.unwrap();
        // Fails if the connection is gone, as it should be when another request followed.
        let _ = conn.write_all(b"one more").await;
        drop(conn);
        let _ = app.read_to_end(&mut reply).await;
        let text = |bytes| String::from_utf8(bytes).unwrap();
        (text(got), text(reply))
    }

    const KEPT: &str = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
    const UPGRADE: &str = "GET SITE/ HTTP/1.1\r\nConnection: Upgrade\r\nUpgrade: h2c\r\n\r\n";

    #[tokio::test]
    async fn a_site_neither_gets_nor_answers_a_request_for_another() {
        let other = "GET http://other.example/account HTTP/1.1\r\nCookie: secret=1\r\n\r\n";
        for first in [
            "GET SITE/ HTTP/1.1\r\n\r\n",
            "POST SITE/ HTTP/1.1\r\nContent-Length: 2\r\n\r\nhi",
            "POST SITE/ HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nhi\r\n0\r\n\r\n",
            UPGRADE,
        ] {
            let (got, reply) = talk_to_site(first, KEPT, other).await;
            assert!(!got.contains("secret"), "{got}");
            assert_eq!(reply, KEPT);
        }
    }

    #[tokio::test]
    async fn an_app_that_only_stopped_sending_gets_the_whole_answer() {
        // Some apps end a body with a line that they don't count.
        for later in ["", "\r\n"] {
            let first = "POST SITE/ HTTP/1.1\r\nContent-Length: 2\r\n\r\nhi";
            let (got, reply) = talk_to_site(first, KEPT, later).await;
            assert!(got.ends_with("\r\n\r\nhi"), "{got}");
            assert_eq!(reply, format!("{KEPT}one more"));
        }
        let agreed = "HTTP/1.1 101 Switching Protocols\r\n\r\n";
        let (got, reply) = talk_to_site(UPGRADE, agreed, "more").await;
        assert!(got.ends_with("\r\n\r\nmore"), "{got}");
        assert_eq!(reply, format!("{agreed}one more"));
    }

    async fn assert_online_with(pool: Arc<CarrierPool>) {
        let direct = Arc::new(DirectAccelerator::new().allow_loopback());
        let relay_first = Arc::new(AppTraffic::new(Some(pool), direct).relay_any_port());
        let site = site().await;

        let tunnel = format!("CONNECT {site} HTTP/1.1\r\n\r\nGET / HTTP/1.1\r\n\r\n");
        let reply = through_proxy(&relay_first, &tunnel).await;
        assert!(reply.ends_with("204 No Content\r\n\r\n"), "{reply}");

        let plain = format!("GET http://{site}/ HTTP/1.1\r\nHost: {site}\r\n\r\n");
        let reply = through_proxy(&relay_first, &plain).await;
        assert!(reply.starts_with("HTTP/1.1 204"), "{reply}");
    }

    #[tokio::test]
    async fn apps_that_use_the_proxy_stay_online_without_the_relay() {
        assert_online_with(dead_relay()).await;
    }

    /// The web server in front of a relay answers even while the relay is down.
    #[tokio::test]
    async fn apps_that_use_the_proxy_stay_online_while_the_relay_restarts() {
        let front = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = front.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut tunnel, _)) = front.accept().await {
                let _ = tunnel.read(&mut [0; 8192]).await;
                let answer = b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n";
                let _ = tunnel.write_all(answer).await;
            }
        });
        let online = assert_online_with(relay_at(address));
        tokio::time::timeout(Duration::from_secs(10), online)
            .await
            .expect("apps wait for a relay that is down");
    }
}
