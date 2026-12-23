//! The plain HTTP requests that share a port with tunnels.

use bytes::Bytes;
use serde::Serialize;
use std::any::Any;
use std::net::IpAddr;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const MAX_REQUEST_BYTES: usize = 128 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// Total time a client gets to send one request. The per-read timeout alone would let an
/// unauthenticated peer hold a connection slot for hours by sending a byte at a time.
const REQUEST_DEADLINE: Duration = Duration::from_secs(30);
const CHUNK_BYTES: usize = 64 * 1024;
const CHUNK_TIMEOUT: Duration = Duration::from_secs(60);

pub struct HttpRequest {
    /// The client's address, behind any trusted proxy.
    pub peer: IpAddr,
    /// Upper case.
    pub method: String,
    /// Without the query.
    pub path: String,
    /// Names are lower case.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpRequest {
    /// The first header with this lower-case name, or an empty string.
    pub fn header(&self, name: &str) -> &str {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map_or("", |(_, v)| v.as_str())
    }

    pub fn is_read(&self) -> bool {
        self.method == "GET" || self.method == "HEAD"
    }

    /// `None` when the client sent something malformed, too large or too slow.
    pub(crate) async fn read(tcp: &mut TcpStream, peer: IpAddr) -> Option<Self> {
        tokio::time::timeout(REQUEST_DEADLINE, Self::read_bounded(tcp, peer))
            .await
            .ok()?
    }

    async fn read_bounded(tcp: &mut TcpStream, peer: IpAddr) -> Option<Self> {
        let mut buf = Vec::with_capacity(1024);
        let head_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            if buf.len() > MAX_REQUEST_BYTES || read_more(tcp, &mut buf).await? == 0 {
                return None;
            }
        };
        let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
        let mut lines = head.split("\r\n");
        let mut request_line = lines.next()?.split_whitespace();
        let method = request_line.next()?.to_ascii_uppercase();
        let target = request_line.next()?;
        let path = target.split('?').next()?.to_string();
        let headers: Vec<(String, String)> = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
            .collect();
        let mut body = buf.split_off(head_end);
        let mut length = 0;
        for (_, value) in headers.iter().filter(|(k, _)| k == "content-length") {
            length = value.parse::<usize>().ok()?;
            if length > MAX_REQUEST_BYTES {
                return None;
            }
        }
        while body.len() < length {
            if read_more(tcp, &mut body).await? == 0 {
                break;
            }
        }
        body.truncate(length);
        Some(Self {
            peer,
            method,
            path,
            headers,
            body,
        })
    }
}

async fn read_more(tcp: &mut TcpStream, buf: &mut Vec<u8>) -> Option<usize> {
    tokio::time::timeout(READ_TIMEOUT, tcp.read_buf(buf))
        .await
        .ok()?
        .ok()
}

pub struct HttpResponse {
    pub status: &'static str,
    pub content_type: &'static str,
    /// Must say how the answer may be cached. Each line ends in CRLF.
    pub headers: String,
    /// A `HEAD` request gets its length only.
    pub body: Bytes,
    /// Dropped once the answer is sent, such as a slot in a limit on large downloads.
    pub hold: Option<Box<dyn Any + Send>>,
}

impl HttpResponse {
    /// An answer that nothing may keep a copy of.
    pub fn uncached(
        status: &'static str,
        content_type: &'static str,
        body: impl Into<Bytes>,
    ) -> Self {
        Self {
            status,
            content_type,
            headers: "Cache-Control: no-store\r\n".to_string(),
            body: body.into(),
            hold: None,
        }
    }

    pub fn json(status: &'static str, body: &impl Serialize) -> Self {
        // Fails only for a map whose keys aren't strings, and no answer has one.
        let body = serde_json::to_string(body).expect("answers are valid JSON");
        Self::uncached(status, "application/json", format!("{body}\n"))
    }

    pub fn error(status: &'static str, message: &str) -> Self {
        Self::json(
            status,
            &serde_json::json!({ "ok": false, "error": message }),
        )
    }

    /// A failed write means the client left, so there is nobody to tell.
    pub(crate) async fn write(self, tcp: &mut TcpStream, is_head: bool) {
        let csp = if self.content_type.starts_with("text/html") {
            "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"
        } else {
            "default-src 'none'; frame-ancestors 'none'"
        };
        let head = format!(
            "HTTP/1.1 {}\r\nContent-Type: {}\r\n{}X-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: {csp}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            self.status,
            self.content_type,
            self.headers,
            self.body.len()
        );
        let body = if is_head { &[][..] } else { &self.body[..] };
        for chunk in std::iter::once(head.as_bytes()).chain(body.chunks(CHUNK_BYTES)) {
            match tokio::time::timeout(CHUNK_TIMEOUT, tcp.write_all(chunk)).await {
                Ok(Ok(())) => {}
                _ => return,
            }
        }
    }
}
