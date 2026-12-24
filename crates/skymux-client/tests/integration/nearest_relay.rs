//! Several relays that share a token: a device uses the nearest, and goes back when that one dies.

use crate::common::{free_addr, loopback_egress_policy, serve, start_test_origin};
use skymux_core::{CarrierPool, PoolConfig, StreamEvent};
use skymux_net::{build_client_tls_config, build_server_tls_config, generate_mtls_pki};
use skymux_relay::{run_ws_relay, NoApp, RelayConfig, SisterKey};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;

const TOKEN: &str = "9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e7b0d5a3f";
const KEY: &str = "7d1a9c3e5b8f2046a1c4e7092b6d8f35";

/// HTTPS in front of the relay at `relay`, as far away as `trip`. It goes away when dropped.
fn front(
    listener: TcpListener,
    relay: SocketAddr,
    trip: Duration,
    acceptor: TlsAcceptor,
) -> JoinSet<()> {
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        let mut open = JoinSet::new();
        while let Ok((tcp, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            open.spawn(async move {
                tokio::time::sleep(trip).await;
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let mut tcp = TcpStream::connect(relay).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut tls, &mut tcp).await;
            });
        }
    });
    tasks
}

async fn wait_until_on(pool: &CarrierPool, relay: &str) {
    let arrived = async {
        loop {
            let now = pool.metrics().await;
            if now.relay_addr == relay && now.healthy_carriers == now.target_carriers {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(40), arrived)
        .await
        .unwrap_or_else(|_| panic!("never moved to {relay}"));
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
async fn a_device_uses_the_nearest_relay_and_returns_when_it_dies() {
    let pki = std::env::temp_dir().join(format!("skymux-nearest-relay-{}", std::process::id()));
    generate_mtls_pki(&pki, &["127.0.0.1".to_string()]).unwrap();
    let file = |name: &str| pki.join(name);
    let client_tls =
        build_client_tls_config(&file("ca.crt"), &file("client.crt"), &file("client.key")).unwrap();
    let server_tls =
        build_server_tls_config(&file("ca.crt"), &file("relay.crt"), &file("relay.key")).unwrap();
    std::fs::remove_dir_all(&pki).unwrap();
    let acceptor = TlsAcceptor::from(server_tls);
    let (origin, _) = start_test_origin().await;

    let listeners = [
        TcpListener::bind("127.0.0.1:0").await.unwrap(),
        TcpListener::bind("127.0.0.1:0").await.unwrap(),
    ];
    let [home, sister] = [&listeners[0], &listeners[1]]
        .map(|l| format!("wss://127.0.0.1:{}/mux", l.local_addr().unwrap().port()));
    let mut fronts = Vec::new();
    for (listener, trip) in listeners.into_iter().zip([100, 0]) {
        let relay = free_addr().await;
        let config = RelayConfig {
            listen_addr: relay.to_string(),
            egress_policy: loopback_egress_policy(),
            sister_key: Some(SisterKey::new(KEY.into(), TOKEN).unwrap()),
            sisters: vec![home.clone(), sister.clone()],
            ..RelayConfig::default()
        };
        serve(run_ws_relay(config, TOKEN.into(), Arc::new(NoApp))).await;
        let trip = Duration::from_millis(trip);
        fronts.push(front(listener, relay, trip, acceptor.clone()));
    }

    let mut config = PoolConfig::default();
    config.relay_addr = home.clone();
    config.num_carriers = 2;
    config.optimistic_open = true;
    config.blackhole_watchdog = true;
    config.auth_token = Some(TOKEN.to_string());
    let pool = CarrierPool::start(config, client_tls).unwrap();

    wait_until_on(&pool, &sister).await;
    assert_loads(&pool, origin).await;

    drop(fronts.pop());
    wait_until_on(&pool, &home).await;
    assert_loads(&pool, origin).await;
}
