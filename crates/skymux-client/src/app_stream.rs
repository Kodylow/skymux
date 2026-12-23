//! What the engine needs from an app's connection, however that connection reached it.

use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, ReadHalf, WriteHalf};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;

pub trait AppStream: Send + 'static {
    type Reader: AsyncRead + Unpin + Send;
    type Writer: AsyncWrite + Unpin + Send;

    fn into_halves(self) -> (Self::Reader, Self::Writer);

    /// Close the app's connection with a reset. An ordinary close would make a download that
    /// was cut off look complete.
    fn reset(reader: Self::Reader, writer: Self::Writer);
}

impl AppStream for TcpStream {
    type Reader = OwnedReadHalf;
    type Writer = OwnedWriteHalf;

    fn into_halves(self) -> (Self::Reader, Self::Writer) {
        self.into_split()
    }

    fn reset(reader: Self::Reader, writer: Self::Writer) {
        if let Ok(stream) = reader.reunite(writer) {
            let _ = stream.set_zero_linger();
        }
    }
}

/// A connection that SkyMux makes itself.
impl AppStream for DuplexStream {
    type Reader = ReadHalf<DuplexStream>;
    type Writer = WriteHalf<DuplexStream>;

    fn into_halves(self) -> (Self::Reader, Self::Writer) {
        tokio::io::split(self)
    }

    /// Such a connection carries TLS, which tells a reset from a proper end.
    fn reset(_reader: Self::Reader, _writer: Self::Writer) {}
}
