//! A relay on several ports: a device tries another one by itself, and gets by with either.

use crate::common::{free_addr, loopback_egress_policy, serve, start_test_origin, test_tls};
use skymux_core::{CarrierPool, PoolConfig, StreamEvent};
use skymux_relay::{run_ws_relay, NoApp, RelayConfig};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::TlsAcceptor;

const TOKEN: &str = "9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e7b0d5a3f";
const CARRIERS: usize = 4;

/// One of the relay's ports, with HTTPS in front. It breaks every connection when dropped.
struct Port {
    number: u16,
    open: watch::Receiver<usize>,
    /// Requests that it hung up on because they carried a tunnel's first bytes.
    refused: Arc<AtomicUsize>,
    _forwarding: JoinSet<()>,
}

impl Port {
    async fn to(relay: SocketAddr, acceptor: &TlsAcceptor) -> Self {
        Self::start(relay, acceptor, true).await
    }

    async fn start(relay: SocketAddr, acceptor: &TlsAcceptor, takes_early_bytes: bool) -> Self {
        let refused = Arc::new(AtomicUsize::new(0));
        let refusals = refused.clone();
        let acceptor = acceptor.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let number = listener.local_addr().unwrap().port();
        let (count, open) = watch::channel(0);
        let mut forwarding = JoinSet::new();
        forwarding.spawn(async move {
            let mut connections = JoinSet::new();
            while let Ok((device, _)) = listener.accept().await {
                let (count, refusals) = (count.clone(), refusals.clone());
                let acceptor = acceptor.clone();
                connections.spawn(async move {
                    let Ok(mut device) = acceptor.accept(device).await else {
                        return;
                    };
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        match device.read_u8().await {
                            Ok(byte) => request.push(byte),
                            Err(_) => return,
                        }
                    }
                    if !takes_early_bytes && has_early_bytes(&request) {
                        refusals.fetch_add(1, Ordering::Relaxed);
                        return;
                    }
                    let mut relay = TcpStream::connect(relay).await.unwrap();
                    relay.write_all(&request).await.unwrap();
                    count.send_modify(|n| *n += 1);
                    let _ = tokio::io::copy_bidirectional(&mut device, &mut relay).await;
                    count.send_modify(|n| *n -= 1);
                });
            }
        });
        Self {
            number,
            open,
            refused,
            _forwarding: forwarding,
        }
    }

    async fn wait_for(&self, connections: usize) {
        let mut open = self.open.clone();
        let reached = open.wait_for(|n| *n == connections);
        let reached = tokio::time::timeout(Duration::from_secs(20), reached).await;
        assert!(
            reached.is_ok(),
            "port has {} connections, not {connections}",
            *self.open.borrow()
        );
    }
}

/// Whether `Authorization: Bearer token` has a third word.
fn has_early_bytes(request: &[u8]) -> bool {
    let request = String::from_utf8_lossy(request).to_ascii_lowercase();
    let mut lines = request.lines();
    let pass = lines.find_map(|line| line.strip_prefix("authorization:"));
    pass.is_some_and(|pass| pass.split_whitespace().count() > 2)
}

async fn start_relay(public_ports: Vec<u16>, listen: SocketAddr) {
    let config = RelayConfig {
        listen_addr: listen.to_string(),
        egress_policy: loopback_egress_policy(),
        public_ports,
        ..RelayConfig::default()
    };
    serve(run_ws_relay(config, TOKEN.into(), Arc::new(NoApp))).await;
}

fn start_pool(port: u16, relay_ports: Vec<u16>, tls: Arc<ClientConfig>) -> Arc<CarrierPool> {
    let mut config = PoolConfig::default();
    config.relay_addr = format!("wss://127.0.0.1:{port}/mux");
    config.relay_ports = relay_ports;
    config.num_carriers = CARRIERS;
    config.optimistic_open = true;
    config.blackhole_watchdog = true;
    config.auth_token = Some(TOKEN.to_string());
    CarrierPool::start(config, tls).unwrap()
}

async fn assert_loads(pool: &CarrierPool, origin: SocketAddr) {
    let host = origin.ip().to_string();
    let mut stream = pool.open_stream(&host, origin.port()).await.unwrap();
    let request = b"GET /big HTTP/1.1\r\nHost: origin\r\n\r\n";
    stream.send_data(request).await.unwrap();
    let mut len = 0;
    loop {
        match stream.recv().await {
            Some(StreamEvent::Data(data)) => len += data.len(),
            Some(StreamEvent::Fin) => break,
            other => panic!("stream ended early with {other:?}"),
        }
    }
    assert!(len > 256 * 1024, "only {len} bytes arrived");
}

#[tokio::test]
async fn one_connection_moves_to_a_port_that_the_relay_names() {
    let (origin, _) = start_test_origin().await;
    let relay = free_addr().await;
    let (tls, acceptor) = test_tls("named-port");
    let (usual, other) = (
        Port::to(relay, &acceptor).await,
        Port::to(relay, &acceptor).await,
    );
    start_relay(vec![usual.number, other.number], relay).await;
    let pool = start_pool(usual.number, Vec::new(), tls);

    other.wait_for(1).await;
    usual.wait_for(1).await;
    assert_loads(&pool, origin).await;
    // The download was fast, so the link takes them all.
    usual.wait_for(CARRIERS - 1).await;

    drop(usual);
    other.wait_for(CARRIERS).await;
    assert_loads(&pool, origin).await;
}

#[tokio::test]
async fn a_network_that_blocks_the_usual_port_costs_nothing_but_that_port() {
    let (origin, _) = start_test_origin().await;
    let relay = free_addr().await;
    let (tls, acceptor) = test_tls("blocked-port");
    let open = Port::to(relay, &acceptor).await;
    let blocked = free_addr().await.port();
    start_relay(vec![blocked, open.number], relay).await;
    let pool = start_pool(blocked, vec![open.number], tls);

    open.wait_for(2).await;
    assert_loads(&pool, origin).await;
}

#[tokio::test]
async fn a_port_is_not_blamed_for_a_lost_early_try() {
    let (origin, _) = start_test_origin().await;
    let relay = free_addr().await;
    let (tls, acceptor) = test_tls("early-try");
    let usual = Port::start(relay, &acceptor, false).await;
    let other = Port::to(relay, &acceptor).await;
    start_relay(vec![usual.number, other.number], relay).await;
    let pool = start_pool(usual.number, vec![other.number], tls);

    let mut open = usual.open.clone();
    let opened = open.wait_for(|connections| *connections > 0);
    // Keeping what it returns would lock the count, and the next connection would wait forever.
    let opened = tokio::time::timeout(Duration::from_secs(10), opened)
        .await
        .is_ok();
    assert!(opened, "nobody tried the usual port again");
    assert!(usual.refused.load(Ordering::Relaxed) > 0);
    assert_loads(&pool, origin).await;
}
