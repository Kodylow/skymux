//! A connected transport that is not carrying frames yet.

use skymux_net::{PacketSize, SendQueue};
use tokio::io::BufReader;
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_tungstenite::MaybeTlsStream;

use crate::ws_io::WsIo;

use super::addrs::Relay;

pub(super) type Socket = BufReader<TcpStream>;

pub(super) struct Link {
    pub(super) relay: Relay,
    /// The port of the relay that it goes to.
    pub(super) port: u16,
    pub(super) io: LinkIo,
    pub(super) rtt_ms: f64,
    pub(super) congestion_control: String,
    pub(super) send_queue: SendQueue,
    pub(super) packets: PacketSize,
}

pub(super) enum LinkIo {
    Tls(Box<TlsStream<Socket>>),
    Ws(Box<WsIo<MaybeTlsStream<Socket>>>),
}
