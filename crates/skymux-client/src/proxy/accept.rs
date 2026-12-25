//! Accepts apps for either proxy.

use super::http::refuse_http;
use super::route::Route;
use super::socks5::refuse_socks5;
use crate::auth::ProxyAuth;
use anyhow::Result;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::time::{timeout, Instant};
use tracing::{debug, error};

/// How many apps at once to tell that there is no room. More are cut off without an answer.
const MAX_REFUSALS: usize = 16;
const REFUSAL_TIME: Duration = Duration::from_secs(1);
/// How often to log that there is no room.
const LOG_EVERY: Duration = Duration::from_secs(60);

/// What apps speak on a listener.
#[derive(Clone, Copy)]
pub(crate) enum Protocol {
    Http,
    Socks5,
}

/// Accept apps and run `handle` for each. At the limit of `slots`, new connections get an error at
/// once. Left waiting in the listen queue, they would look like a dead network.
pub(crate) async fn accept_loop<R, F, Fut>(
    listener: TcpListener,
    protocol: Protocol,
    slots: Arc<Semaphore>,
    route: Arc<R>,
    proxy_auth: Option<Arc<ProxyAuth>>,
    handle: F,
) where
    R: Route,
    F: Fn(TcpStream, Arc<R>, Option<Arc<ProxyAuth>>) -> Fut,
    Fut: Future<Output = Result<()>> + Send + 'static,
{
    let refusals = Arc::new(Semaphore::new(MAX_REFUSALS));
    let mut logged: Option<Instant> = None;
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(e) => {
                debug!(error = %e, "proxy accept failed");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            if logged.is_none_or(|at| at.elapsed() >= LOG_EVERY) {
                logged = Some(Instant::now());
                error!("too many open connections, so new ones are refused until some close");
            }
            if let Ok(place) = refusals.clone().try_acquire_owned() {
                let auth = proxy_auth.clone();
                tokio::spawn(async move {
                    let _place = place;
                    let _ = timeout(REFUSAL_TIME, refuse(stream, protocol, auth)).await;
                });
            }
            continue;
        };
        let session = handle(stream, route.clone(), proxy_auth.clone());
        tokio::spawn(async move {
            let _slot = slot;
            if let Err(e) = session.await {
                debug!(error = %e, "proxy session ended");
            }
        });
    }
}

async fn refuse(app: TcpStream, protocol: Protocol, proxy_auth: Option<Arc<ProxyAuth>>) {
    match protocol {
        Protocol::Http => refuse_http(app).await,
        Protocol::Socks5 => refuse_socks5(app, proxy_auth).await,
    }
}
