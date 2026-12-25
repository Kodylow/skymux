use crate::auth::WindowCounter;
use futures_util::{Sink, Stream};
use std::io::{self, IoSlice};
use std::pin::Pin;
use std::task::{ready, Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

/// Largest WebSocket message the relay emits. A peer only sees a message once all of it has
/// arrived, so larger messages would hold finished mux frames hostage on slow links.
const MAX_WS_MESSAGE: usize = 64 * 1024;

/// Byte-stream view of a WebSocket: binary messages in, binary messages out.
///
/// The carrier reads and writes the socket directly through this, with no pump tasks or
/// intermediate pipe. Text messages and control-frame floods end the stream.
pub(crate) struct WsIo<S> {
    ws: S,
    pending: Vec<u8>,
    consumed: usize,
    ctrl_limiter: WindowCounter,
}

impl<S> WsIo<S> {
    /// `early` holds what arrived ahead of the first message.
    pub(crate) fn new(ws: S, early: Vec<u8>, max_ctrl_per_sec: u32) -> Self {
        Self {
            ws,
            pending: early,
            consumed: 0,
            ctrl_limiter: WindowCounter::new(max_ctrl_per_sec),
        }
    }
}

fn to_io_error(err: WsError) -> io::Error {
    match err {
        WsError::Io(e) => e,
        other => io::Error::other(other),
    }
}

impl<S> AsyncRead for WsIo<S>
where
    S: Stream<Item = Result<Message, WsError>> + Unpin,
{
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        while self.consumed == self.pending.len() {
            self.pending = Vec::new();
            self.consumed = 0;
            match ready!(Pin::new(&mut self.ws).poll_next(cx)) {
                Some(Ok(Message::Binary(data))) => self.pending = data,
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {
                    if !self.ctrl_limiter.check_and_increment() {
                        return Poll::Ready(Err(io::Error::other(
                            "websocket control frame flood limit exceeded",
                        )));
                    }
                }
                Some(Ok(Message::Close(_))) | None => return Poll::Ready(Ok(())),
                Some(Ok(_)) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unexpected non-binary websocket message",
                    )))
                }
                Some(Err(e)) => return Poll::Ready(Err(to_io_error(e))),
            }
        }
        let n = out.remaining().min(self.pending.len() - self.consumed);
        out.put_slice(&self.pending[self.consumed..self.consumed + n]);
        self.consumed += n;
        Poll::Ready(Ok(()))
    }
}

impl<S> AsyncWrite for WsIo<S>
where
    S: Sink<Message, Error = WsError> + Unpin,
{
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.poll_write_vectored(cx, &[IoSlice::new(buf)])
    }

    /// Joins `bufs` into one message, so that a frame's header does not travel alone.
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let total: usize = bufs.iter().map(|b| b.len()).sum();
        let len = total.min(MAX_WS_MESSAGE);
        if len == 0 {
            return Poll::Ready(Ok(0));
        }
        ready!(Pin::new(&mut self.ws).poll_ready(cx)).map_err(to_io_error)?;
        let mut message = Vec::with_capacity(len);
        for buf in bufs {
            let room = len - message.len();
            message.extend_from_slice(&buf[..buf.len().min(room)]);
        }
        Pin::new(&mut self.ws)
            .start_send(Message::Binary(message))
            .map_err(to_io_error)?;
        Poll::Ready(Ok(len))
    }

    fn is_write_vectored(&self) -> bool {
        true
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.ws).poll_flush(cx).map_err(to_io_error)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.ws).poll_close(cx).map_err(to_io_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
    use tokio_tungstenite::tungstenite::protocol::Role;
    use tokio_tungstenite::WebSocketStream;

    async fn pair(
        max_ctrl_per_sec: u32,
    ) -> (
        WebSocketStream<DuplexStream>,
        WsIo<WebSocketStream<DuplexStream>>,
    ) {
        let (a, b) = tokio::io::duplex(1024 * 1024);
        let client = WebSocketStream::from_raw_socket(a, Role::Client, None).await;
        let server = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
        (client, WsIo::new(server, Vec::new(), max_ctrl_per_sec))
    }

    #[tokio::test]
    async fn bytes_survive_message_boundaries_and_large_writes_are_split() {
        let (mut client, mut io) = pair(0).await;
        for part in [&b"hel"[..], b"", b"lo sky"] {
            client.send(Message::Binary(part.to_vec())).await.unwrap();
        }
        let mut got = [0u8; 9];
        io.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"hello sky");

        let sent: Vec<u8> = (0..MAX_WS_MESSAGE * 2 + 7).map(|i| i as u8).collect();
        io.write_all(&sent).await.unwrap();
        io.flush().await.unwrap();
        let mut received = Vec::new();
        while received.len() < sent.len() {
            let msg = client.next().await.unwrap().unwrap().into_data();
            assert!(msg.len() <= MAX_WS_MESSAGE);
            received.extend(msg);
        }
        assert_eq!(received, sent);
    }

    #[tokio::test]
    async fn close_is_eof_and_text_or_ping_flood_is_an_error() {
        let (mut client, mut io) = pair(0).await;
        client.send(Message::Close(None)).await.unwrap();
        assert_eq!(io.read(&mut [0u8; 8]).await.unwrap(), 0);

        let (mut client, mut io) = pair(0).await;
        client.send(Message::Text("hi".into())).await.unwrap();
        assert!(io.read(&mut [0u8; 8]).await.is_err());

        let (mut client, mut io) = pair(2).await;
        for _ in 0..3 {
            client.send(Message::Ping(vec![])).await.unwrap();
        }
        client.send(Message::Binary(vec![1])).await.unwrap();
        assert!(io.read(&mut [0u8; 8]).await.is_err());
    }
}
