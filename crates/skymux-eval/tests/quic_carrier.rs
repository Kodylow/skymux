//! End-to-end tests of the QUIC carrier against an in-process relay.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use skymux_core::{CarrierPool, MuxStream, PoolConfig, StreamEvent};
use skymux_proto::{
    build_client_tls_config, build_server_tls_config, generate_mtls_pki, EgressPolicy,
};
use skymux_quic::{QuicSettings, QuicTuning};
use skymux_relay::{run_quic_relay, run_relay, RelayConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

struct Tls {
    server: Arc<rustls::ServerConfig>,
    client: Arc<rustls::ClientConfig>,
}

fn tls(name: &str) -> Tls {
    let dir = std::env::temp_dir().join(format!("skymux-quic-{name}-{}", std::process::id()));
    generate_mtls_pki(&dir, &["localhost".to_string()]).unwrap();
    let path = |file: &str| dir.join(file);
    let server =
        build_server_tls_config(&path("ca.crt"), &path("relay.crt"), &path("relay.key")).unwrap();
    let client =
        build_client_tls_config(&path("ca.crt"), &path("client.crt"), &path("client.key")).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    Tls { server, client }
}

/// A port that is free for both TCP and UDP.
async fn free_addr() -> SocketAddr {
    loop {
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        if UdpSocket::bind(addr).await.is_ok() {
            return addr;
        }
    }
}

async fn start_tcp_relay(addr: SocketAddr, tls: &Tls) {
    tokio::spawn(run_relay(relay_config(addr), tls.server.clone()));
    while TcpStream::connect(addr).await.is_err() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn start_quic_relay(addr: SocketAddr, tls: &Tls) {
    tokio::spawn(run_quic_relay(
        relay_config(addr),
        tls.server.clone(),
        QuicTuning::default(),
    ));
}

fn relay_config(addr: SocketAddr) -> RelayConfig {
    RelayConfig {
        listen_addr: addr.to_string(),
        egress_policy: EgressPolicy {
            allow_loopback: true,
            allow_private: false,
            allowed_ports: None,
        },
        ..RelayConfig::default()
    }
}

fn start_client(addr: SocketAddr, client_tls: Arc<rustls::ClientConfig>) -> Arc<CarrierPool> {
    let mut config = PoolConfig::default();
    config.relay_addr = addr.to_string();
    config.num_carriers = 4;
    config.optimistic_open = true;
    config.priority_scheduling = true;
    config.blackhole_watchdog = true;
    let settings = QuicSettings {
        relay_addr: addr.to_string(),
        connections: 2,
        tuning: QuicTuning::default(),
    };
    CarrierPool::start_with_quic(config, client_tls, settings).unwrap()
}

/// Wait for `count` live carriers and return their congestion control labels.
async fn carriers(pool: &CarrierPool, count: usize) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let labels: Vec<String> = pool
            .metrics()
            .await
            .carriers
            .into_iter()
            .map(|c| c.congestion_control)
            .collect();
        if labels.len() == count {
            return labels;
        }
        assert!(Instant::now() < deadline, "carriers: {labels:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Echoes everything back, then closes when the client does.
async fn start_echo() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut conn, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut rd, mut wr) = conn.split();
                let _ = tokio::io::copy(&mut rd, &mut wr).await;
                let _ = wr.shutdown().await;
            });
        }
    });
    addr
}

/// Collect a stream up to its end. `None` if it was reset.
async fn read_all(stream: &mut MuxStream) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        match stream.recv().await? {
            StreamEvent::Data(data) => out.extend_from_slice(&data),
            StreamEvent::Fin => return Some(out),
            _ => return None,
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_streams_keep_their_bytes_in_order() {
    let tls = tls("order");
    let relay = free_addr().await;
    start_quic_relay(relay, &tls);
    let pool = start_client(relay, tls.client.clone());
    let echo = start_echo().await;
    assert_eq!(
        carriers(&pool, 2).await,
        ["quic-satellite", "quic-satellite"]
    );

    let mut tasks = Vec::new();
    for i in 0..20u32 {
        let pool = pool.clone();
        tasks.push(tokio::spawn(async move {
            // Crosses both the interactive to bulk switch and several frames.
            let sent: Vec<u8> = (0..50_000 + i * 7)
                .flat_map(|n| (n ^ i).to_be_bytes())
                .collect();
            let mut stream = pool.open_stream("127.0.0.1", echo.port()).await.unwrap();
            stream.send_data(&sent).await.unwrap();
            stream.send_fin().await;
            assert_eq!(read_all(&mut stream).await.unwrap(), sent);
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn falls_back_to_tcp_when_udp_is_silently_dropped() {
    let tls = tls("blocked");
    let relay = free_addr().await;
    start_tcp_relay(relay, &tls).await;
    // Accepts packets and never answers, like a firewall that drops UDP.
    let _silent = UdpSocket::bind(relay).await.unwrap();
    let pool = start_client(relay, tls.client.clone());
    let echo = start_echo().await;

    let start = Instant::now();
    let mut stream = pool.open_stream("127.0.0.1", echo.port()).await.unwrap();
    stream.send_data(b"hello").await.unwrap();
    stream.send_fin().await;
    assert_eq!(read_all(&mut stream).await.unwrap(), b"hello");
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "TCP should start after its one second head start, took {:?}",
        start.elapsed()
    );

    let labels = carriers(&pool, 4).await;
    assert!(
        labels.iter().all(|cc| !cc.starts_with("quic")),
        "{labels:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn abandoned_and_refused_streams_are_cleaned_up() {
    let tls = tls("cleanup");
    let relay = free_addr().await;
    start_quic_relay(relay, &tls);
    let pool = start_client(relay, tls.client.clone());

    // An origin that sends forever, and reports when the relay hangs up on it.
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = origin.local_addr().unwrap().port();
    let hung_up = tokio::spawn(async move {
        let (mut conn, _) = origin.accept().await.unwrap();
        while conn.write_all(&[0; 4096]).await.is_ok() {}
    });
    let mut stream = pool.open_stream("127.0.0.1", port).await.unwrap();
    assert!(matches!(stream.recv().await, Some(StreamEvent::Data(_))));
    drop(stream);
    tokio::time::timeout(Duration::from_secs(5), hung_up)
        .await
        .expect("dropping a download must close the origin connection")
        .unwrap();

    // The egress policy still applies: a refused destination resets the stream.
    let mut refused = pool.open_stream("10.0.0.1", 443).await.unwrap();
    assert!(matches!(refused.recv().await, Some(StreamEvent::Rst)));
}

#[tokio::test]
async fn relay_rejects_clients_from_another_ca() {
    let (ours, theirs) = (tls("ours"), tls("theirs"));
    let relay = free_addr().await;
    start_quic_relay(relay, &ours);

    // Trust our relay, but present a certificate signed by the other CA.
    let config = |tls: &Tls| skymux_quic::client_config(&tls.client, &QuicTuning::default());
    let endpoint = skymux_quic::quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    let dial = |cfg| endpoint.connect_with(cfg, relay, "localhost").unwrap();
    assert!(dial(config(&theirs).unwrap()).await.is_err());

    // The relay is reachable and accepts a client from its own CA.
    let conn = dial(config(&ours).unwrap()).await.unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    send.write_all(skymux_proto::PROTO_MAGIC).await.unwrap();
    let ping = skymux_proto::Frame::ping(1, 2);
    send.write_all(&ping.encode()).await.unwrap();
    let mut pong = vec![0; ping.encode().len()];
    AsyncReadExt::read_exact(&mut recv, &mut pong)
        .await
        .unwrap();
    assert_eq!(&pong[9..], &ping.payload[..]);
}
