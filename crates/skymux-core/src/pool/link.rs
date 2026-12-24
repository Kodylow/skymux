//! A connected transport that is not carrying frames yet.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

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
    /// Set once the relay has let this device in, as far as the transport can tell.
    pub(super) let_in: Arc<AtomicBool>,
}

pub(super) enum LinkIo {
    Tls(Box<TlsStream<Socket>>),
    Ws(Box<WsIo<MaybeTlsStream<Socket>>>),
}
