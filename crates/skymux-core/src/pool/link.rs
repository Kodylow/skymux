//! A connected transport that is not carrying frames yet.

use std::sync::Arc;

use skymux_net::SendQueue;
use tokio::io::BufReader;
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_tungstenite::MaybeTlsStream;

use crate::ws_io::WsIo;

use super::relay::Relay;

pub(super) type Socket = BufReader<TcpStream>;

pub(super) struct Link {
    pub(super) relay: Arc<Relay>,
    /// The port of the relay that it goes to.
    pub(super) port: u16,
    pub(super) io: LinkIo,
    pub(super) rtt_ms: f64,
    pub(super) congestion_control: String,
    pub(super) send_queue: SendQueue,
}

pub(super) enum LinkIo {
    Tls(Box<TlsStream<Socket>>),
    Ws(Box<WsIo<MaybeTlsStream<Socket>>>),
}
