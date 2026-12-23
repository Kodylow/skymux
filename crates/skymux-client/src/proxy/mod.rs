//! The local proxies that apps connect to. SOCKS5 and HTTP work the same in both modes; a
//! [`Route`] decides how traffic leaves the device.

mod bridge;
pub(crate) mod edge;
pub(crate) mod express;
pub(crate) mod http;
pub(crate) mod socks5;

use crate::app_stream::AppStream;
use crate::auth::ProxyAuth;
use anyhow::Result;
use http::{HttpClient, PlainRequest};
use skymux_core::CarrierPool;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tracing::debug;

/// How traffic leaves this device: through the relay's carriers, or straight to each site.
pub(crate) trait Route: Send + Sync + 'static {
    type Conn: Send;

    /// The carriers to the relay that loads Express pages, if this route has one.
    fn express_pool(self: &Arc<Self>) -> Option<&Arc<CarrierPool>> {
        None
    }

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

/// Total time an app gets to finish the SOCKS5 handshake.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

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

const MAX_PROXY_HEADER_LINE_BYTES: usize = 8 * 1024;
const MAX_PROXY_HEADER_COUNT: usize = 100;
const PROXY_HEADER_LINE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub(crate) enum HeaderReadError {
    Timeout,
    LineTooLong(usize),
    TooManyHeaders(usize),
    InvalidUtf8,
    Io(std::io::Error),
}

impl std::fmt::Display for HeaderReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HeaderReadError::Timeout => f.write_str("timed out reading HTTP header line"),
            HeaderReadError::LineTooLong(max) => {
                write!(f, "HTTP header line exceeded maximum length ({max} bytes)")
            }
            HeaderReadError::TooManyHeaders(max) => {
                write!(f, "HTTP request exceeded maximum header count ({max})")
            }
            HeaderReadError::InvalidUtf8 => f.write_str("invalid UTF-8 in HTTP header line"),
            HeaderReadError::Io(e) => write!(f, "I/O error reading HTTP headers: {e}"),
        }
    }
}

impl std::error::Error for HeaderReadError {}

impl From<std::io::Error> for HeaderReadError {
    fn from(e: std::io::Error) -> Self {
        HeaderReadError::Io(e)
    }
}

impl HeaderReadError {
    pub(crate) fn http_error_response(&self) -> Option<&'static [u8]> {
        match self {
            HeaderReadError::Timeout => {
                Some(b"HTTP/1.1 408 Request Timeout\r\nConnection: close\r\n\r\n")
            }
            HeaderReadError::LineTooLong(_) | HeaderReadError::TooManyHeaders(_) => {
                Some(b"HTTP/1.1 431 Request Header Fields Too Large\r\nConnection: close\r\n\r\n")
            }
            HeaderReadError::InvalidUtf8 => {
                Some(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n")
            }
            HeaderReadError::Io(_) => None,
        }
    }
}

async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
    timeout: Duration,
) -> std::result::Result<Option<String>, HeaderReadError> {
    let mut buf = Vec::with_capacity(256);
    tokio::time::timeout(timeout, async {
        loop {
            let available = reader.fill_buf().await?;
            if available.is_empty() {
                if buf.is_empty() {
                    return Ok(None);
                }
                let s = String::from_utf8(buf).map_err(|_| HeaderReadError::InvalidUtf8)?;
                return Ok(Some(s));
            }
            if let Some(pos) = available.iter().position(|&b| b == b'\n') {
                let take = pos + 1;
                if buf.len() + take > max_bytes {
                    return Err(HeaderReadError::LineTooLong(max_bytes));
                }
                buf.extend_from_slice(&available[..take]);
                reader.consume(take);
                let s = String::from_utf8(buf).map_err(|_| HeaderReadError::InvalidUtf8)?;
                return Ok(Some(s));
            }
            let len = available.len();
            if buf.len() + len > max_bytes {
                return Err(HeaderReadError::LineTooLong(max_bytes));
            }
            buf.extend_from_slice(available);
            reader.consume(len);
        }
    })
    .await
    .map_err(|_| HeaderReadError::Timeout)?
}

async fn read_bounded_http_head<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_line_bytes: usize,
    max_headers: usize,
    line_timeout: Duration,
) -> std::result::Result<Option<(String, Vec<String>)>, HeaderReadError> {
    let Some(req_line) = read_bounded_line(reader, max_line_bytes, line_timeout).await? else {
        return Ok(None);
    };
    let mut headers = Vec::new();
    loop {
        let Some(hl) = read_bounded_line(reader, max_line_bytes, line_timeout).await? else {
            break;
        };
        if hl == "\r\n" || hl == "\n" {
            break;
        }
        if headers.len() >= max_headers {
            return Err(HeaderReadError::TooManyHeaders(max_headers));
        }
        headers.push(hl);
    }
    Ok(Some((req_line, headers)))
}

/// Read a proxy request's head within the limits every local proxy shares. `None` if the app closed
/// the connection first.
pub(crate) async fn read_proxy_head(
    reader: &mut (impl AsyncBufRead + Unpin),
) -> std::result::Result<Option<(String, Vec<String>)>, HeaderReadError> {
    read_bounded_http_head(
        reader,
        MAX_PROXY_HEADER_LINE_BYTES,
        MAX_PROXY_HEADER_COUNT,
        PROXY_HEADER_LINE_TIMEOUT,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn read_bounded_http_head_enforces_line_length_count_and_timeout() {
        let valid = b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\nUser-Agent: test\r\n\r\n";
        let mut rd = BufReader::new(&valid[..]);
        let (req, hdrs) = read_bounded_http_head(&mut rd, 1024, 10, Duration::from_secs(1))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(req, "CONNECT example.com:443 HTTP/1.1\r\n");
        assert_eq!(hdrs.len(), 2);

        // Oversized request line
        let long_req = format!("GET /{} HTTP/1.1\r\n\r\n", "a".repeat(200));
        let mut rd = BufReader::new(long_req.as_bytes());
        let err = read_bounded_http_head(&mut rd, 64, 10, Duration::from_secs(1))
            .await
            .unwrap_err();
        assert!(matches!(err, HeaderReadError::LineTooLong(64)));

        // Oversized header line
        let long_hdr = format!("GET / HTTP/1.1\r\nX-Big: {}\r\n\r\n", "b".repeat(200));
        let mut rd = BufReader::new(long_hdr.as_bytes());
        let err = read_bounded_http_head(&mut rd, 64, 10, Duration::from_secs(1))
            .await
            .unwrap_err();
        assert!(matches!(err, HeaderReadError::LineTooLong(64)));

        // Too many headers
        let mut many_hdrs = String::from("GET / HTTP/1.1\r\n");
        for i in 0..5 {
            many_hdrs.push_str(&format!("X-H-{i}: v\r\n"));
        }
        many_hdrs.push_str("\r\n");
        let mut rd = BufReader::new(many_hdrs.as_bytes());
        let err = read_bounded_http_head(&mut rd, 1024, 3, Duration::from_secs(1))
            .await
            .unwrap_err();
        assert!(matches!(err, HeaderReadError::TooManyHeaders(3)));

        // Slowloris / per-line timeout
        let (mut writer, reader) = tokio::io::duplex(64);
        writer
            .write_all(b"GET / HTTP/1.1\r\nX-Slow: ")
            .await
            .unwrap();
        let mut rd = BufReader::new(reader);
        let err = read_bounded_http_head(&mut rd, 1024, 10, Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(matches!(err, HeaderReadError::Timeout));
        drop(writer);
    }
}
