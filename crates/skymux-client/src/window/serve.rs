//! Answers the requests of the browser window.

use super::ahead::Ahead;
use super::origins::{Body, BoxError, Lane, OriginError, Origins};
use anyhow::Result;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::{Body as _, Incoming};
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::http::request;
use hyper::server::conn::http2;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use std::collections::HashSet;
use std::convert::Infallible;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::Notify;
use tracing::debug;

/// Chrome's own limit for one connection to a site.
const MAX_REQUESTS: u32 = 256;
const UPLOAD_WINDOW: u32 = 1024 * 1024;
/// How long the browser takes to hear that a connection is ending.
const LEAVING: Duration = Duration::from_millis(30);
/// Before the browser is told that the site can't be reached.
const MAX_REDIRECTS: u32 = 3;
const FAILED: &str = "<!doctype html><meta charset=utf-8><meta name=viewport \
    content=\"width=device-width\"><title>Can't reach this site</title>\
    <body style=\"font:16px system-ui;margin:15vh auto;max-width:30em;padding:0 1em\">\
    <h1 style=\"font-size:1.4em\">Can't reach this site</h1>\
    <p>SkyMux couldn't connect to it. Check the address and your connection, then reload.</p>";

/// Between two connections of a request only. HTTP/2 has no such headers.
const HOP_BY_HOP: [HeaderName; 6] = [
    header::CONNECTION,
    header::TRANSFER_ENCODING,
    header::UPGRADE,
    header::PROXY_AUTHENTICATE,
    header::PROXY_AUTHORIZATION,
    // Offers other ways to reach the site, which do not lead through SkyMux.
    header::ALT_SVC,
];

/// What the connections of one window share.
pub(super) struct Sites {
    pub(super) origins: Arc<Origins>,
    pub(super) ahead: Arc<Ahead>,
    /// Hosts that the browser connects to by itself.
    left_alone: Mutex<HashSet<String>>,
}

impl Sites {
    pub(super) fn new(origins: Arc<Origins>) -> Self {
        Self {
            origins,
            ahead: Arc::default(),
            left_alone: Mutex::default(),
        }
    }

    pub(super) fn left_alone(&self) -> MutexGuard<'_, HashSet<String>> {
        let hosts = self.left_alone.lock();
        hosts.unwrap_or_else(PoisonError::into_inner)
    }
}

/// One connection of the browser, to one host.
struct Visit {
    sites: Arc<Sites>,
    host: String,
    /// Asks the browser to connect again.
    leave: Notify,
    redirects: AtomicU32,
}

pub(super) async fn serve(
    sites: Arc<Sites>,
    browser: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    host: String,
) -> Result<()> {
    let visit = Arc::new(Visit {
        sites,
        host,
        leave: Notify::new(),
        redirects: AtomicU32::new(0),
    });
    let answering = visit.clone();
    let answer = service_fn(move |request| {
        let visit = answering.clone();
        async move { Ok::<_, Infallible>(visit.answer(request).await) }
    });
    let connection = http2::Builder::new(TokioExecutor::new())
        .max_concurrent_streams(MAX_REQUESTS)
        .initial_stream_window_size(UPLOAD_WINDOW)
        .initial_connection_window_size(4 * UPLOAD_WINDOW)
        .serve_connection(TokioIo::new(browser), answer);
    tokio::pin!(connection);
    tokio::select! {
        ended = connection.as_mut() => return Ok(ended?),
        () = visit.leave.notified() => connection.as_mut().graceful_shutdown(),
    }
    Ok(connection.await?)
}

fn has(headers: &HeaderMap, name: &str, value: &str) -> bool {
    headers.get(name).is_some_and(|v| v == value)
}

fn page(status: StatusCode, text: &'static str) -> Response<Body> {
    let body = Full::new(Bytes::from_static(text.as_bytes()));
    let mut response = Response::new(body.map_err(|never| match never {}).boxed_unsync());
    *response.status_mut() = status;
    let html = HeaderValue::from_static("text/html; charset=utf-8");
    response.headers_mut().insert(header::CONTENT_TYPE, html);
    response
}

impl Visit {
    async fn answer(&self, request: Request<Incoming>) -> Response<Body> {
        if request.uri().host() != Some(&self.host) || request.method() == Method::CONNECT {
            return page(StatusCode::MISDIRECTED_REQUEST, "");
        }
        let (mut head, body) = request.into_parts();
        for name in HOP_BY_HOP {
            head.headers.remove(name);
        }
        let is_page = head.method == Method::GET
            && has(&head.headers, "sec-fetch-mode", "navigate")
            && has(&head.headers, "sec-fetch-dest", "document");
        let sites = &self.sites;
        if is_page {
            let (ahead, origins) = (&sites.ahead, &sites.origins);
            ahead.page_opened(&self.host, &head.headers, origins);
        } else if head.method == Method::GET {
            if let Some(answer) = sites.ahead.take(&head.uri.to_string(), &head.headers).await {
                return for_browser(answer);
            }
        }
        // A site may close a connection just as it is used. Browsers ask again too.
        let again = (head.method == Method::GET && body.is_end_stream()).then(|| head.clone());
        let body = body.map_err(BoxError::from).boxed_unsync();
        let url = head.uri.clone();
        let answered = match (self.ask(head, body).await, again) {
            (Err(OriginError::Failed(e)), Some(head)) => {
                debug!("asking a site again: {e:#}");
                let nothing = http_body_util::Empty::new();
                let nothing = nothing.map_err(|never| match never {}).boxed_unsync();
                self.ask(head, nothing).await
            }
            (answered, _) => answered,
        };
        match answered {
            // The site wants to see for itself which browser this is.
            Ok(answer) if is_page && has(answer.headers(), "cf-mitigated", "challenge") => {
                self.leave_alone(&url).await
            }
            Ok(answer) if is_page && answer.status().is_success() => {
                self.sites.origins.keep_ready(&self.host);
                let arrived = Arrived(self.sites.ahead.clone(), self.host.clone());
                for_browser(answer.map(|body| {
                    let whole = body.map_frame(move |frame| {
                        let _ = &arrived;
                        frame
                    });
                    whole.boxed_unsync()
                }))
            }
            Ok(answer) => for_browser(answer),
            Err(OriginError::LeaveToBrowser) if is_page => self.leave_alone(&url).await,
            Err(e) => {
                debug!("a site did not answer: {e:?}");
                if matches!(e, OriginError::LeaveToBrowser) {
                    self.leave();
                }
                page(StatusCode::BAD_GATEWAY, FAILED)
            }
        }
    }

    async fn ask(&self, head: request::Parts, body: Body) -> Result<Response<Body>, OriginError> {
        let request = Request::from_parts(head, body);
        self.sites
            .origins
            .send(&self.host, Lane::Browser, request)
            .await
    }

    fn leave(&self) {
        debug!("leaving a site to the browser");
        self.sites.left_alone().insert(self.host.clone());
        self.leave.notify_one();
    }

    /// Has the browser open `url` again over a connection of its own.
    async fn leave_alone(&self, url: &hyper::Uri) -> Response<Body> {
        self.leave();
        let to = HeaderValue::try_from(url.to_string());
        let is_again = self.redirects.fetch_add(1, Ordering::Relaxed) >= MAX_REDIRECTS;
        let (false, Ok(to)) = (is_again, to) else {
            return page(StatusCode::BAD_GATEWAY, FAILED);
        };
        // It would ask over this same connection if it did not know yet that this one is ending.
        tokio::time::sleep(LEAVING).await;
        let mut response = page(StatusCode::TEMPORARY_REDIRECT, "");
        response.headers_mut().insert(header::LOCATION, to);
        let forget = HeaderValue::from_static("no-store");
        response.headers_mut().insert(header::CACHE_CONTROL, forget);
        response
    }
}

/// Says that a page has arrived when it is dropped, along with the page's last byte.
struct Arrived(Arc<Ahead>, String);

impl Drop for Arrived {
    fn drop(&mut self) {
        self.0.page_arrived(&self.1);
    }
}

fn for_browser(mut answer: Response<Body>) -> Response<Body> {
    for name in HOP_BY_HOP {
        answer.headers_mut().remove(name);
    }
    *answer.version_mut() = hyper::Version::HTTP_2;
    answer
}
