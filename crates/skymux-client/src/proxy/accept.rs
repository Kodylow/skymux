//! Accepts apps for either proxy.

use super::route::Route;
use crate::auth::ProxyAuth;
use anyhow::Result;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tracing::debug;

/// Accept apps and run `handle` for each. At the limit of `slots`, new connections wait in the
/// listen queue instead of being dropped.
pub(crate) async fn accept_loop<R, F, Fut>(
    listener: TcpListener,
    slots: Arc<Semaphore>,
    route: Arc<R>,
    proxy_auth: Option<Arc<ProxyAuth>>,
    handle: F,
) where
    R: Route,
    F: Fn(TcpStream, Arc<R>, Option<Arc<ProxyAuth>>) -> Fut,
    Fut: Future<Output = Result<()>> + Send + 'static,
{
    loop {
        let Ok(slot) = slots.clone().acquire_owned().await else {
            return;
        };
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(e) => {
                debug!(error = %e, "proxy accept failed");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let session = handle(stream, route.clone(), proxy_auth.clone());
        tokio::spawn(async move {
            let _slot = slot;
            if let Err(e) = session.await {
                debug!(error = %e, "proxy session ended");
            }
        });
    }
}
