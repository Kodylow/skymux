//! An app's connection to the HTTP proxy, cut off after one request.
//!
//! The app may send its next request on the same connection, for another host. Asking the server to
//! close after its answer is not enough to keep them apart, because it may not. So whatever follows
//! the request looks like the end of the app's connection. An app then repeats what got no answer on
//! a new one.

use super::body::Rest;
use super::request::{HttpClient, PlainRequest};
use crate::app_stream::AppStream;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{ready, Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, BufReader, ReadBuf};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;

/// Reads as the app's one request, without its head.
pub(crate) struct OneRequest {
    client: HttpClient,
    rest: Rest,
    upgrade: bool,
}

pub(crate) struct RequestReader {
    app: BufReader<OwnedReadHalf>,
    rest: Rest,
    /// Whether the server agreed to speak something else. All that follows is for it then.
    switched: Arc<AtomicBool>,
}

pub(crate) struct ResponseWriter {
    app: OwnedWriteHalf,
    /// How much of `SWITCHED` the response began with, while it may still become all of it.
    matched: Option<usize>,
    switched: Arc<AtomicBool>,
}

/// How a response starts that agrees to an upgrade.
const SWITCHED: &[u8] = b"HTTP/1.1 101";

impl OneRequest {
    /// The head to send to the server, and the connection it came on, with nothing after `request`.
    pub(crate) fn new(client: HttpClient, request: PlainRequest) -> (Vec<u8>, Self) {
        let head = request.head(true).into_bytes();
        let app = Self {
            client,
            rest: request.body,
            upgrade: request.upgrade,
        };
        (head, app)
    }
}

impl AppStream for OneRequest {
    type Reader = RequestReader;
    type Writer = ResponseWriter;

    fn into_halves(self) -> (RequestReader, ResponseWriter) {
        let switched = Arc::new(AtomicBool::new(false));
        let reader = RequestReader {
            app: self.client.reader,
            rest: self.rest,
            switched: switched.clone(),
        };
        let writer = ResponseWriter {
            app: self.client.writer,
            matched: self.upgrade.then_some(0),
            switched,
        };
        (reader, writer)
    }

    fn reset(reader: RequestReader, writer: ResponseWriter) {
        TcpStream::reset(reader.app.into_inner(), writer.app);
    }
}

impl AsyncRead for RequestReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        ready!(Pin::new(&mut this.app).poll_read(cx, buf))?;
        // Asked after the wait, because the app answers only once it was told of the switch.
        if !this.switched.load(Ordering::Relaxed) {
            let ours = this.rest.take(&buf.filled()[before..]);
            buf.set_filled(before + ours);
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for ResponseWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if let Some(matched) = this.matched {
            let left = &SWITCHED[matched..];
            let n = left.len().min(data.len());
            this.matched = (left[..n] == data[..n]).then_some(matched + n);
            if this.matched == Some(SWITCHED.len()) {
                this.matched = None;
                this.switched.store(true, Ordering::Relaxed);
            }
        }
        Pin::new(&mut this.app).poll_write(cx, data)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.app).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.app).poll_shutdown(cx)
    }
}
