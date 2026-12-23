//! How traffic leaves this device.

use super::request::{HttpClient, PlainRequest};
use crate::app_stream::AppStream;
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
