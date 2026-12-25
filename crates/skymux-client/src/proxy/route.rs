//! How traffic leaves this device.

use super::request::{HttpClient, PlainRequest};
use crate::app_stream::AppStream;
use crate::packages::Dial;
use anyhow::Result;
use std::future::Future;
use std::sync::Arc;

/// How traffic leaves this device: through the relay's carriers, or straight to each site.
pub(crate) trait Route: Send + Sync + 'static {
    type Conn: Send;

    fn dial(
        self: &Arc<Self>,
        host: &str,
        port: u16,
    ) -> impl Future<Output = Result<Self::Conn>> + Send;

    /// Copy both ways until the connection ends. `early` arrived from the app before the reply.
    fn tunnel<S: AppStream>(
        self: Arc<Self>,
        local: S,
        early: Vec<u8>,
        conn: Self::Conn,
        host: &str,
        port: u16,
    ) -> impl Future<Output = Result<()>> + Send;

    /// Serve a plain `http://` request, and any later ones on the same app connection.
    fn plain_http(
        self: Arc<Self>,
        client: HttpClient,
        request: PlainRequest,
        conn: Self::Conn,
    ) -> impl Future<Output = Result<()>> + Send;
}

/// How much a connection of SkyMux's own holds between it and the route.
const PIPE_BYTES: usize = 256 * 1024;

/// Lets SkyMux itself open connections that leave the way an app's do.
pub(crate) fn dialer<R: Route>(route: Arc<R>) -> Dial {
    Arc::new(move |host| {
        let route = route.clone();
        Box::pin(async move {
            let conn = route.dial(host, 443).await?;
            let (near, far) = tokio::io::duplex(PIPE_BYTES);
            tokio::spawn(route.tunnel(far, Vec::new(), conn, host, 443));
            Ok(near)
        })
    })
}
