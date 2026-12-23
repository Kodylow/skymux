use std::io::{self, IoSlice};
use std::pin::Pin;
use std::task::{ready, Context, Poll};

use bytes::{Buf, Bytes};
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_tungstenite::tungstenite::{Error, Message};
use tokio_tungstenite::WebSocketStream;

/// Largest message sent. The relay cannot act on a message until all of it has arrived, so a small
/// urgent frame should not share one with much bulk data. This matches the TLS record limit.
const MAX_MESSAGE_LEN: usize = 16 * 1024;

/// The byte stream carried by the binary messages of a WebSocket. Message boundaries carry no
/// meaning in either direction.
pub(crate) struct WsIo<S> {
    ws: WebSocketStream<S>,
    unread: Bytes,
}

impl<S> WsIo<S> {
    pub(crate) fn new(ws: WebSocketStream<S>) -> Self {
        Self {
            ws,
            unread: Bytes::new(),
        }
    }
}

fn to_io_error(err: Error) -> io::Error {
    match err {
        Error::Io(err) => err,
        other => io::Error::other(other),
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for WsIo<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        while self.unread.is_empty() {
            match ready!(self.ws.poll_next_unpin(cx)) {
                Some(Ok(Message::Binary(data))) => self.unread = data.into(),
                Some(Ok(Message::Close(_))) | None => return Poll::Ready(Ok(())),
                Some(Ok(_)) => {}
                Some(Err(err)) => return Poll::Ready(Err(to_io_error(err))),
            }
        }
        let n = self.unread.len().min(buf.remaining());
        buf.put_slice(&self.unread[..n]);
        self.unread.advance(n);
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for WsIo<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.poll_write_vectored(cx, &[IoSlice::new(buf)])
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        ready!(self.ws.poll_ready_unpin(cx)).map_err(to_io_error)?;
        let total: usize = bufs.iter().map(|b| b.len()).sum();
        let len = total.min(MAX_MESSAGE_LEN);
        if len == 0 {
            return Poll::Ready(Ok(0));
        }
        let mut message = Vec::with_capacity(len);
        for buf in bufs {
            let room = len - message.len();
            if room == 0 {
                break;
            }
            message.extend_from_slice(&buf[..buf.len().min(room)]);
        }
        self.ws
            .start_send_unpin(Message::Binary(message))
            .map_err(to_io_error)?;
        Poll::Ready(Ok(len))
    }

    fn is_write_vectored(&self) -> bool {
        true
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.ws.poll_flush_unpin(cx).map_err(to_io_error)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.ws.poll_close_unpin(cx).map_err(to_io_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::tungstenite::protocol::Role;

    async fn pair() -> (
        WsIo<tokio::io::DuplexStream>,
        WebSocketStream<tokio::io::DuplexStream>,
    ) {
        let (a, b) = tokio::io::duplex(1 << 20);
        let client = WebSocketStream::from_raw_socket(a, Role::Client, None).await;
        let server = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
        (WsIo::new(client), server)
    }

    #[tokio::test]
    async fn reads_across_messages_and_ends_at_close() {
        let (mut io, mut server) = pair().await;
        for message in [
            Message::Binary(b"hel".to_vec()),
            Message::Binary(Vec::new()),
            Message::Ping(vec![1]),
            Message::Binary(b"lo".to_vec()),
            Message::Close(None),
        ] {
            server.send(message).await.unwrap();
        }
        let mut got = String::new();
        io.read_to_string(&mut got).await.unwrap();
        assert_eq!(got, "hello");
    }

    #[tokio::test]
    async fn splits_large_writes_into_bounded_messages() {
        let (mut io, mut server) = pair().await;
        let sent: Vec<u8> = (0..100_000u32).map(|i| i as u8).collect();
        io.write_all(&sent).await.unwrap();
        io.shutdown().await.unwrap();
        let mut got = Vec::new();
        while let Some(Ok(Message::Binary(data))) = server.next().await {
            assert!(data.len() <= MAX_MESSAGE_LEN);
            got.extend(data);
        }
        assert_eq!(got, sent);
    }
}
