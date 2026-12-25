use skymux_net::{
    build_client_tls_config, build_server_tls_config, generate_mtls_pki, parse_server_name,
};
use skymux_proto::PROTO_MAGIC;
use skymux_relay::{run_relay, RelayConfig};
use std::future::{poll_fn, Future};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::task::Poll;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;

static NEXT: AtomicU32 = AtomicU32::new(0);

/// Reserve a loopback address for a listener that the test starts next.
///
/// Ports come from below the kernel's ephemeral range, so an outgoing connection made by another
/// test can never take the port between this check and the real bind.
pub fn free_addr() -> SocketAddr {
    loop {
        let offset = std::process::id()
            .wrapping_mul(101)
            .wrapping_add(NEXT.fetch_add(1, Ordering::Relaxed));
        let port = 10_000 + (offset % 20_000) as u16;
        // Another test program holds the UDP port when its own server is about to use the number.
        if std::net::UdpSocket::bind(("127.0.0.1", port)).is_ok()
            && std::net::TcpListener::bind(("0.0.0.0", port)).is_ok()
        {
            return SocketAddr::from(([127, 0, 0, 1], port));
        }
    }
}

/// Run a relay in the background, returning once its listener is bound.
///
/// Relays bind before they first wait for anything, so polling one once is enough. This avoids a
/// probe connection, which would count against connection caps and auth limits.
pub async fn serve(server: impl Future<Output = anyhow::Result<()>> + Send + 'static) {
    let mut server = Box::pin(server);
    let first_poll = poll_fn(|cx| Poll::Ready(server.as_mut().poll(cx))).await;
    if let Poll::Ready(result) = first_poll {
        panic!("relay stopped during startup: {result:?}");
    }
    tokio::spawn(server);
}

pub struct MtlsRelay {
    pub addr: SocketAddr,
    connector: TlsConnector,
}

impl MtlsRelay {
    /// Start an mTLS relay on a fresh port with its own PKI.
    pub async fn start(cfg: RelayConfig) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "skymux-relay-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        generate_mtls_pki(&dir, &["localhost".to_string()]).unwrap();
        let ca = dir.join("ca.crt");
        let server_tls =
            build_server_tls_config(&ca, &dir.join("relay.crt"), &dir.join("relay.key")).unwrap();
        let client_tls: Arc<rustls::ClientConfig> =
            build_client_tls_config(&ca, &dir.join("client.crt"), &dir.join("client.key")).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();

        let addr = free_addr();
        let cfg = RelayConfig {
            listen_addr: addr.to_string(),
            ..cfg
        };
        serve(run_relay(cfg, server_tls)).await;
        Self {
            addr,
            connector: TlsConnector::from(client_tls),
        }
    }

    pub async fn handshake(&self) -> std::io::Result<TlsStream<TcpStream>> {
        self.handshake_on(TcpStream::connect(self.addr).await?)
            .await
    }

    pub async fn handshake_on(&self, tcp: TcpStream) -> std::io::Result<TlsStream<TcpStream>> {
        self.connector
            .connect(parse_server_name("localhost").unwrap(), tcp)
            .await
    }

    /// Open a carrier that has completed the mTLS handshake and sent the protocol magic.
    pub async fn carrier(&self) -> TlsStream<TcpStream> {
        let mut tls = self.handshake().await.unwrap();
        tls.write_all(PROTO_MAGIC).await.unwrap();
        tls
    }
}
