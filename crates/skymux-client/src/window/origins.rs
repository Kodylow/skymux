//! Connections from this device to websites, encrypted all the way, over the tunnel.

use super::early_hello::{protocols, EarlyHello, EarlyTls};
use crate::proxy::bridge_stream;
use anyhow::{anyhow, Context, Result};
use bytes::Bytes;
use http_body_util::combinators::UnsyncBoxBody;
use hyper::body::Incoming;
use hyper::client::conn::{http1, http2};
use hyper::header::{COOKIE, HOST};
use hyper::http::{HeaderValue, Uri};
use hyper::{Request, Response, Version};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::{ClientConfig, RootCertStore};
use skymux_core::{CarrierPool, MuxStream};
use skymux_net::parse_server_name;
use skymux_proto::MAX_CHUNK_LEN;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, DuplexStream};
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;
use tracing::debug;

pub(super) type BoxError = Box<dyn std::error::Error + Send + Sync>;
pub(super) type Body = UnsyncBoxBody<Bytes, BoxError>;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Bytes that wait between TLS and the tunnel.
const PIPE_BYTES: usize = 4 * MAX_CHUNK_LEN;
/// What a site may send before the browser has taken it, as in Chrome. A satellite link holds up to
/// a few megabytes.
const STREAM_WINDOW: u32 = 6 * 1024 * 1024;
const CONNECTION_WINDOW: u32 = 15 * 1024 * 1024;
/// Browsers open this many to a site that takes one request at a time.
const MAX_HTTP1_CONNECTIONS: usize = 6;
/// How long after a page a site gets a new connection when it closes the old one, so that the next
/// page needs one round trip instead of two.
const KEPT_READY: Duration = Duration::from_secs(10 * 60);
/// Sites to do that for, the latest ones.
const MAX_READY: usize = 4;
const LOOK_EVERY: Duration = Duration::from_secs(3);
const AFTER_FAILURE: Duration = Duration::from_secs(60);
/// More hosts than this, and those that are not in use are forgotten.
const MAX_HOSTS: usize = 512;

#[derive(Debug, Clone)]
pub(super) enum OriginError {
    /// The browser should connect by itself, because it can say what is wrong with the site's
    /// certificate, or ask the person for one.
    LeaveToBrowser,
    Failed(Arc<anyhow::Error>),
}

impl OriginError {
    fn new(error: anyhow::Error) -> Self {
        let is_tls = |e: &(dyn std::error::Error + 'static)| {
            let inner = e.downcast_ref::<std::io::Error>().and_then(|e| e.get_ref());
            e.is::<rustls::Error>() || inner.is_some_and(|e| e.is::<rustls::Error>())
        };
        if error.chain().any(is_tls) {
            Self::LeaveToBrowser
        } else {
            Self::Failed(Arc::new(error))
        }
    }
}

type Http1 = http1::SendRequest<Body>;

/// The first connection to a host, which shows how it wants to be spoken to.
#[derive(Clone)]
enum Link {
    Http2(http2::SendRequest<Body>),
    /// Takes one request at a time. The connection itself is in [`Host::idle`].
    Http1,
}

type Connecting = watch::Receiver<Option<Result<Link, OriginError>>>;

/// Who a connection is for. The relay sends the start of every connection's data first and can't
/// look inside, so on one connection a page would wait behind files that were asked for earlier.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Lane {
    Browser,
    /// Files that the browser has not asked for yet.
    Ahead,
}

struct Host {
    name: String,
    link: Mutex<Option<Connecting>>,
    idle: Mutex<Vec<Http1>>,
    slots: Arc<Semaphore>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) struct Origins {
    pool: Arc<CarrierPool>,
    tls: TlsConnector,
    pub(super) early: EarlyTls,
    hosts: Mutex<HashMap<(String, Lane), Arc<Host>>>,
    /// Sites whose next page is likely, and when their last one was opened.
    ready: Mutex<HashMap<String, Instant>>,
}

impl Origins {
    pub(super) fn new(pool: Arc<CarrierPool>, roots: RootCertStore) -> Result<Arc<Self>> {
        let roots = Arc::new(roots);
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut tls = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots.clone())
            .with_no_client_auth();
        tls.alpn_protocols = protocols();
        Ok(Arc::new(Self {
            pool,
            tls: TlsConnector::from(Arc::new(tls)),
            early: EarlyTls::new(roots)?,
            hosts: Mutex::default(),
            ready: Mutex::default(),
        }))
    }

    pub(super) fn pool(&self) -> &Arc<CarrierPool> {
        &self.pool
    }

    fn host(&self, name: &str, lane: Lane) -> Arc<Host> {
        let mut hosts = lock(&self.hosts);
        if hosts.len() >= MAX_HOSTS {
            hosts.retain(|_, host| Arc::strong_count(host) > 1);
        }
        let new = || {
            Arc::new(Host {
                name: name.to_string(),
                link: Mutex::default(),
                idle: Mutex::default(),
                slots: Arc::new(Semaphore::new(MAX_HTTP1_CONNECTIONS)),
            })
        };
        let key = (name.to_string(), lane);
        hosts.entry(key).or_insert_with(new).clone()
    }

    /// Starts connecting to a host that will soon be needed.
    pub(super) fn prepare(self: &Arc<Self>, name: &str, lane: Lane) {
        self.link(&self.host(name, lane));
    }

    /// Keeps a connection to a site open for a while after a page of it.
    pub(super) fn keep_ready(self: &Arc<Self>, name: &str) {
        let mut ready = lock(&self.ready);
        if ready.insert(name.to_string(), Instant::now()).is_some() {
            return;
        }
        if ready.len() > MAX_READY {
            let oldest = ready.iter().min_by_key(|(_, since)| **since);
            if let Some(oldest) = oldest.map(|(name, _)| name.clone()) {
                ready.remove(&oldest);
            }
        }
        drop(ready);
        let (origins, name) = (Arc::downgrade(self), name.to_string());
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(LOOK_EVERY).await;
                let Some(origins) = origins.upgrade() else {
                    return;
                };
                {
                    let mut ready = lock(&origins.ready);
                    let Some(since) = ready.get(&name) else {
                        return;
                    };
                    if since.elapsed() > KEPT_READY {
                        ready.remove(&name);
                        return;
                    }
                }
                let host = origins.host(&name, Lane::Browser);
                if origins.usable_link(&host).await.is_err() {
                    drop(origins);
                    tokio::time::sleep(AFTER_FAILURE).await;
                }
            }
        });
    }

    /// Waits until files can be asked for ahead.
    pub(super) async fn connected(self: &Arc<Self>, name: &str) -> Result<(), OriginError> {
        let host = self.host(name, Lane::Ahead);
        self.usable_link(&host).await.map(|_| ())
    }

    /// Uses a connection that the relay started to ask ahead, unless there is one already.
    pub(super) fn adopt(self: &Arc<Self>, name: &str, hello: EarlyHello, tunnel: DuplexStream) {
        let host = self.host(name, Lane::Ahead);
        let mut link = lock(&host.link);
        if link.is_some() {
            return;
        }
        let (origins, to) = (self.clone(), host.clone());
        *link = Some(connecting(async move {
            let tls = origins.early.finish(hello, &to.name, tunnel).await;
            match tls {
                Ok(tls) => to.speak(tls).await,
                Err(e) => {
                    // It may only speak an older TLS, so ask again in the ordinary way.
                    debug!("a connection started ahead failed: {e:#}");
                    origins.connect(&to).await
                }
            }
        }));
    }

    /// The connection being used or made. Starts one if there is none.
    fn link(self: &Arc<Self>, host: &Arc<Host>) -> Connecting {
        let mut link = lock(&host.link);
        if let Some(link) = &*link {
            let is_over = match &*link.borrow() {
                Some(Ok(Link::Http2(sender))) => sender.is_closed(),
                Some(Ok(Link::Http1)) | None => false,
                Some(Err(_)) => true,
            };
            if !is_over {
                return link.clone();
            }
        }
        let (origins, to) = (self.clone(), host.clone());
        let new = connecting(async move { origins.connect(&to).await });
        link.insert(new).clone()
    }

    async fn usable_link(self: &Arc<Self>, host: &Arc<Host>) -> Result<Link, OriginError> {
        let mut link = self.link(host);
        let link = link.wait_for(Option::is_some).await;
        let gone = || OriginError::Failed(Arc::new(anyhow!("SkyMux is stopping")));
        link.ok().and_then(|link| link.clone()).ok_or_else(gone)?
    }

    async fn connect(&self, host: &Host) -> Result<Link> {
        let tunnel = self.pool.open_stream(&host.name, 443).await?;
        let name = parse_server_name(&host.name)?;
        let tls = self.tls.connect(name, pipe(tunnel)).await?;
        host.speak(tls).await
    }

    /// Asks `name` for something. The address in `request` has no host.
    pub(super) async fn send(
        self: &Arc<Self>,
        name: &str,
        lane: Lane,
        request: Request<Body>,
    ) -> Result<Response<Body>, OriginError> {
        use http_body_util::BodyExt;
        let mut host = self.host(name, lane);
        if lane == Lane::Browser && !host.is_ready() {
            // Better behind other files than after another round trip.
            let other = lock(&self.hosts)
                .get(&(name.to_string(), Lane::Ahead))
                .cloned();
            host = other.filter(|other| other.is_ready()).unwrap_or(host);
        }
        let answered = match self.usable_link(&host).await? {
            Link::Http2(mut sender) => {
                let sent = async {
                    sender.ready().await?;
                    sender
                        .send_request(for_http2(request, name)?)
                        .await
                        .map_err(anyhow::Error::from)
                };
                sent.await.map_err(OriginError::new)?
            }
            Link::Http1 => {
                let sent = self.send_http1(&host, request).await;
                return sent.map_err(OriginError::new);
            }
        };
        Ok(answered.map(|body| body.map_err(BoxError::from).boxed_unsync()))
    }

    async fn send_http1(&self, host: &Arc<Host>, request: Request<Body>) -> Result<Response<Body>> {
        let slot = host.slots.clone().acquire_owned().await?;
        let idle = std::iter::from_fn(|| lock(&host.idle).pop()).find(|c| c.is_ready());
        let mut connection = match idle {
            Some(connection) => connection,
            None => {
                self.connect(host).await?;
                let new = lock(&host.idle).pop();
                new.context("the site changed how it speaks")?
            }
        };
        let answer = connection
            .send_request(for_http1(request, &host.name)?)
            .await?;
        Ok(answer.map(|body| {
            use http_body_util::BodyExt;
            Http1Body {
                body,
                back: Some((connection, host.clone(), slot)),
            }
            .boxed_unsync()
        }))
    }
}

/// Runs `connect` whether or not anyone still waits for it.
fn connecting(
    connect: impl std::future::Future<Output = Result<Link>> + Send + 'static,
) -> Connecting {
    let (tx, rx) = watch::channel(None);
    tokio::spawn(async move {
        let connected = tokio::time::timeout(CONNECT_TIMEOUT, connect).await;
        let connected = connected.unwrap_or_else(|_| Err(anyhow!("the site took too long")));
        tx.send_replace(Some(connected.map_err(OriginError::new)));
    });
    rx
}

/// The two ends of a tunnel that TLS can read and write.
pub(super) fn pipe(tunnel: MuxStream) -> DuplexStream {
    let (near, far) = tokio::io::duplex(PIPE_BYTES);
    tokio::spawn(bridge_stream(far, tunnel, None));
    near
}

impl Host {
    /// Whether a request can go out at once.
    fn is_ready(&self) -> bool {
        let link = lock(&self.link);
        link.as_ref().is_some_and(|link| match &*link.borrow() {
            Some(Ok(Link::Http2(sender))) => !sender.is_closed(),
            Some(Ok(Link::Http1)) => true,
            _ => false,
        })
    }

    async fn speak<S>(&self, tls: TlsStream<S>) -> Result<Link>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let is_http2 = tls.get_ref().1.alpn_protocol() == Some(b"h2");
        let io = TokioIo::new(tls);
        if is_http2 {
            let (sender, connection) = http2::Builder::new(TokioExecutor::new())
                .initial_stream_window_size(STREAM_WINDOW)
                .initial_connection_window_size(CONNECTION_WINDOW)
                .handshake(io)
                .await?;
            tokio::spawn(async move {
                if let Err(e) = connection.await {
                    debug!(error = %e, "connection to a site ended");
                }
            });
            return Ok(Link::Http2(sender));
        }
        let (sender, connection) = http1::handshake(io).await?;
        tokio::spawn(async move {
            if let Err(e) = connection.await {
                debug!(error = %e, "connection to a site ended");
            }
        });
        lock(&self.idle).push(sender);
        Ok(Link::Http1)
    }
}

fn for_http2(mut request: Request<Body>, host: &str) -> Result<Request<Body>> {
    let path = request.uri().path_and_query().map_or("/", |p| p.as_str());
    let uri = Uri::builder()
        .scheme("https")
        .authority(host)
        .path_and_query(path);
    *request.uri_mut() = uri.build()?;
    *request.version_mut() = Version::HTTP_2;
    request.headers_mut().remove(HOST);
    Ok(request)
}

fn for_http1(mut request: Request<Body>, host: &str) -> Result<Request<Body>> {
    *request.version_mut() = Version::HTTP_11;
    let headers = request.headers_mut();
    headers.insert(HOST, HeaderValue::from_str(host)?);
    // HTTP/2 allows several, and HTTP/1.1 only one.
    let cookies: Vec<&[u8]> = headers
        .get_all(COOKIE)
        .iter()
        .map(|c| c.as_bytes())
        .collect();
    if cookies.len() > 1 {
        let joined = HeaderValue::from_bytes(&cookies.join(&b"; "[..]))?;
        headers.insert(COOKIE, joined);
    }
    Ok(request)
}

/// An answer that gives its connection back when it has been read to the end.
struct Http1Body {
    body: Incoming,
    back: Option<(Http1, Arc<Host>, OwnedSemaphorePermit)>,
}

impl hyper::body::Body for Http1Body {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Bytes>, BoxError>>> {
        let frame = std::task::ready!(std::pin::Pin::new(&mut self.body).poll_frame(cx));
        if frame.is_none() {
            if let Some((mut connection, host, slot)) = self.back.take() {
                tokio::spawn(async move {
                    if connection.ready().await.is_ok() {
                        lock(&host.idle).push(connection);
                    }
                    drop(slot);
                });
            }
        }
        std::task::Poll::Ready(frame.map(|f| f.map_err(BoxError::from)))
    }

    fn is_end_stream(&self) -> bool {
        // Reading to the end is what gives the connection back.
        self.back.is_none() && self.body.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.body.size_hint()
    }
}
