//! The plain HTTP requests that share a port with tunnels.

use crate::auth::{Handshake, Handshakes};
use bytes::Bytes;
use serde::Serialize;
use skymux_net::Head;
use std::any::Any;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const MAX_REQUEST_BYTES: usize = 128 * 1024;
/// Few requests are larger than this. More would let strangers fill the memory with half-sent ones.
const LARGE_REQUEST_BYTES: usize = 16 * 1024;
const MAX_LARGE_REQUESTS: usize = 512;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// Total time a client gets to send one request. The per-read timeout alone would let an
/// unauthenticated peer hold a connection slot for hours by sending a byte at a time.
const REQUEST_DEADLINE: Duration = Duration::from_secs(30);
const CHUNK_BYTES: usize = 64 * 1024;
pub(crate) const CHUNK_TIMEOUT: Duration = Duration::from_secs(60);

/// Places for large requests, from when they are read until they are answered. When there is none left,
/// the oldest one that is still being read makes room.
pub(crate) struct LargeRequests(Arc<Handshakes>);

impl Default for LargeRequests {
    fn default() -> Self {
        Self::with_places(MAX_LARGE_REQUESTS)
    }
}

impl LargeRequests {
    fn with_places(places: usize) -> Self {
        Self(Arc::new(Handshakes::new(Arc::new(Semaphore::new(places)))))
    }
}

/// What a client sends, as far as it has arrived.
struct Reader<'a> {
    tcp: &'a mut TcpStream,
    peer: IpAddr,
    large: &'a LargeRequests,
    place: Option<Handshake>,
}

impl Reader<'_> {
    /// Adds to `buf`. `None` when the client is too slow or has to make room for another.
    async fn more(&mut self, buf: &mut Vec<u8>) -> Option<usize> {
        if self.place.is_none() && buf.len() >= LARGE_REQUEST_BYTES {
            self.place = Some(self.large.0.begin(self.peer)?);
        }
        let read = tokio::time::timeout(READ_TIMEOUT, self.tcp.read_buf(buf));
        let read = match &mut self.place {
            Some(place) => tokio::select! {
                read = read => read,
                () = place.evicted() => return None,
            },
            None => read.await,
        };
        read.ok()?.ok()
    }
}

pub struct HttpRequest {
    /// The client's address, behind any trusted proxy.
    pub peer: IpAddr,
    /// Upper case.
    pub method: String,
    /// Without the query.
    pub path: String,
    /// What follows the `?`, or an empty string.
    pub query: String,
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

    /// `None` when the client sent something malformed, too large or too slow. A large request comes
    /// with its place, to be kept until the answer is ready.
    pub(crate) async fn read(
        tcp: &mut TcpStream,
        peer: IpAddr,
        large: &LargeRequests,
    ) -> Option<(Self, Option<OwnedSemaphorePermit>)> {
        let mut reader = Reader {
            tcp,
            peer,
            large,
            place: None,
        };
        let read = Self::read_bounded(&mut reader);
        let request = tokio::time::timeout(REQUEST_DEADLINE, read).await.ok()??;
        let place = match reader.place {
            Some(place) => Some(place.finish()?),
            None => None,
        };
        Some((request, place))
    }

    async fn read_bounded(reader: &mut Reader<'_>) -> Option<Self> {
        let mut buf = Vec::with_capacity(1024);
        let head = loop {
            if let Some(head) = Head::parse(&buf) {
                break head;
            }
            if buf.len() > MAX_REQUEST_BYTES || reader.more(&mut buf).await? == 0 {
                return None;
            }
        };
        let (method, target) = head.request()?;
        let method = method.to_ascii_uppercase();
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let (path, query) = (path.to_string(), query.to_string());
        let headers: Vec<(String, String)> = head
            .headers()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.to_string()))
            .collect();
        let mut body = buf.split_off(head.body_start());
        let mut length = 0;
        for (_, value) in headers.iter().filter(|(k, _)| k == "content-length") {
            length = value.parse::<usize>().ok()?;
            if length > MAX_REQUEST_BYTES {
                return None;
            }
        }
        while body.len() < length {
            if reader.more(&mut body).await? == 0 {
                break;
            }
        }
        body.truncate(length);
        Some(Self {
            peer: reader.peer,
            method,
            path,
            query,
            headers,
            body,
        })
    }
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
            "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; font-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'"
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    async fn send(listener: &TcpListener, bytes: usize) -> (TcpStream, TcpStream) {
        let addr = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(addr).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();
        let head = "POST /x HTTP/1.1\r\nContent-Length: 40000\r\n\r\n";
        client.write_all(head.as_bytes()).await.unwrap();
        client.write_all(&vec![b'a'; bytes]).await.unwrap();
        (client, server)
    }

    #[tokio::test]
    async fn half_sent_large_requests_make_room_for_whole_ones() {
        const PLACES: usize = 40;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let large = Arc::new(LargeRequests::with_places(PLACES));
        let mut slow = Vec::new();
        for i in 0..PLACES {
            let (client, mut server) = send(&listener, 30_000).await;
            let peer = IpAddr::from([192, 0, 2, i as u8]);
            let large = large.clone();
            let read = tokio::spawn(async move {
                HttpRequest::read(&mut server, peer, &large).await.is_some()
            });
            slow.push((client, read));
        }
        while large.0.free() > 0 {
            tokio::task::yield_now().await;
        }
        let me = IpAddr::from([198, 51, 100, 1]);
        let (_client, mut server) = send(&listener, 40_000).await;
        let whole = HttpRequest::read(&mut server, me, &large).await;
        let (request, place) = whole.expect("room for a whole request");
        assert_eq!(request.body.len(), 40_000);
        assert!(place.is_some());

        let (_client, read) = slow.swap_remove(0);
        assert!(!read.await.unwrap(), "the oldest one ended");
        let ended = slow.iter().filter(|(_, read)| read.is_finished());
        assert_eq!(ended.count(), 0);
    }
}
