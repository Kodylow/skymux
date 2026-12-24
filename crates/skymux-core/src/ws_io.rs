use std::future::Future;
use std::io::{self, IoSlice};
use std::pin::Pin;
use std::task::{ready, Context, Poll, Waker};
use std::time::Duration;

use bytes::{Buf, Bytes};
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::Sleep;
use tokio_tungstenite::tungstenite::{Error, Message};
use tokio_tungstenite::WebSocketStream;

/// Largest message sent. The relay cannot act on a message until all of it has arrived, so a small
/// urgent frame should not share one with much bulk data. This matches the TLS record limit.
const MAX_MESSAGE_LEN: usize = 16 * 1024;

/// Most bytes sent along with the opening request. Web servers in front of a relay may refuse
/// requests with headers of 8 KB, and this grows by a third on the way into one.
const MAX_EARLY_LEN: usize = 4 * 1024;

type Opening<S> = Pin<Box<dyn Future<Output = io::Result<WebSocketStream<S>>> + Send>>;
/// Sends the opening request with these first bytes, and waits for the answer.
type Open<S> = Box<dyn FnOnce(Vec<u8>) -> Opening<S> + Send>;

/// The byte stream carried by the binary messages of a WebSocket. Message boundaries carry no
/// meaning in either direction.
pub(crate) struct WsIo<S> {
    state: State<S>,
    unread: Bytes,
    /// Waits to write until the WebSocket is open.
    writer: Option<Waker>,
}

enum State<S> {
    /// Collecting the first bytes, because they can save a round trip.
    Collecting {
        open: Option<Open<S>>,
        early: Vec<u8>,
        patience: Pin<Box<Sleep>>,
        reader: Option<Waker>,
    },
    /// Reading drives this. Whoever writes meanwhile waits.
    Opening(Opening<S>),
    Open(Box<WebSocketStream<S>>),
}

impl<S> WsIo<S> {
    pub(crate) fn new(ws: WebSocketStream<S>) -> Self {
        Self {
            state: State::Open(Box::new(ws)),
            unread: Bytes::new(),
            writer: None,
        }
    }

    /// A WebSocket that is not open yet. `open` gets what is written within `patience`. Something
    /// has to keep reading, or it never opens.
    pub(crate) fn opening(patience: Duration, open: Open<S>) -> Self {
        Self {
            state: State::Collecting {
                open: Some(open),
                early: Vec::new(),
                patience: Box::pin(tokio::time::sleep(patience)),
                reader: None,
            },
            unread: Bytes::new(),
            writer: None,
        }
    }
}

/// Appends the first `len` bytes of `bufs` to `out`.
fn gather(bufs: &[IoSlice<'_>], len: usize, out: &mut Vec<u8>) {
    let end = out.len() + len;
    for buf in bufs {
        let room = end - out.len();
        out.extend_from_slice(&buf[..buf.len().min(room)]);
    }
}

pub(crate) fn to_io_error(err: Error) -> io::Error {
    match err {
        Error::Io(err) => err,
        other => io::Error::other(other),
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> WsIo<S> {
    /// For the reader: the WebSocket, once it is open.
    fn poll_open(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<&mut WebSocketStream<S>>> {
        if let State::Collecting {
            open,
            early,
            patience,
            reader,
        } = &mut self.state
        {
            if early.len() < MAX_EARLY_LEN && patience.as_mut().poll(cx).is_pending() {
                *reader = Some(cx.waker().clone());
                return Poll::Pending;
            }
            let open = open.take().expect("the state changes right after");
            self.state = State::Opening(open(std::mem::take(early)));
        }
        if let State::Opening(opening) = &mut self.state {
            let opened = ready!(opening.as_mut().poll(cx));
            self.writer.take().into_iter().for_each(Waker::wake);
            self.state = State::Open(Box::new(opened?));
        }
        match &mut self.state {
            State::Open(ws) => Poll::Ready(Ok(ws)),
            _ => unreachable!("opened above"),
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for WsIo<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        while self.unread.is_empty() {
            match ready!(ready!(self.poll_open(cx))?.poll_next_unpin(cx)) {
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
        let total: usize = bufs.iter().map(|b| b.len()).sum();
        let (ws, len) = match &mut self.state {
            State::Collecting { early, reader, .. } if early.len() < MAX_EARLY_LEN => {
                let len = total.min(MAX_EARLY_LEN - early.len());
                gather(bufs, len, early);
                if early.len() == MAX_EARLY_LEN {
                    reader.take().into_iter().for_each(Waker::wake);
                }
                return Poll::Ready(Ok(len));
            }
            State::Collecting { .. } | State::Opening(_) => {
                self.writer = Some(cx.waker().clone());
                return Poll::Pending;
            }
            State::Open(ws) => (ws, total.min(MAX_MESSAGE_LEN)),
        };
        if len == 0 {
            return Poll::Ready(Ok(0));
        }
        ready!(ws.poll_ready_unpin(cx)).map_err(to_io_error)?;
        let mut message = Vec::with_capacity(len);
        gather(bufs, len, &mut message);
        ws.start_send_unpin(Message::Binary(message))
            .map_err(to_io_error)?;
        Poll::Ready(Ok(len))
    }

    fn is_write_vectored(&self) -> bool {
        true
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.state {
            State::Open(ws) => ws.poll_flush_unpin(cx).map_err(to_io_error),
            // What was taken goes out with the opening request.
            _ => Poll::Ready(Ok(())),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.state {
            State::Open(ws) => ws.poll_close_unpin(cx).map_err(to_io_error),
            _ => Poll::Ready(Ok(())),
        }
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

    #[tokio::test(start_paused = true)]
    async fn the_first_bytes_travel_with_the_opening_request() {
        let (a, b) = tokio::io::duplex(1 << 20);
        let mut server = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
        let (sent, early) = tokio::sync::oneshot::channel();
        let (answer, answered) = tokio::sync::oneshot::channel::<()>();
        let io = WsIo::opening(
            Duration::from_millis(50),
            Box::new(move |first| {
                Box::pin(async move {
                    sent.send(first).unwrap();
                    answered.await.unwrap();
                    Ok(WebSocketStream::from_raw_socket(a, Role::Client, None).await)
                })
            }),
        );
        let (mut rd, mut wr) = tokio::io::split(io);
        let reading = tokio::spawn(async move {
            let mut got = [0; 2];
            rd.read_exact(&mut got).await.unwrap();
            got
        });
        wr.write_all(b"one").await.unwrap();
        wr.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        wr.write_all(b"two").await.unwrap();
        assert_eq!(early.await.unwrap(), b"onetwo");

        // Later bytes wait for the answer.
        let writing = tokio::spawn(async move {
            wr.write_all(b"three").await.unwrap();
            wr.flush().await.unwrap();
            wr
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!writing.is_finished());
        answer.send(()).unwrap();
        let _wr = writing.await.unwrap();
        let three = server.next().await.unwrap().unwrap();
        assert_eq!(three, Message::Binary(b"three".to_vec()));
        server.send(Message::Binary(b"ok".to_vec())).await.unwrap();
        assert_eq!(&reading.await.unwrap(), b"ok");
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
