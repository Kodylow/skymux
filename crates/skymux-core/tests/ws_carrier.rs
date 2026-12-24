use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use skymux_core::{CarrierPool, PoolConfig, StreamEvent};
use skymux_net::{build_client_tls_config, build_server_tls_config, generate_mtls_pki};
use skymux_proto::session::is_counted;
use skymux_proto::{Frame, FrameReader, FrameType};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

/// Serves one carrier over WebSocket, echoing the data of every stream. It never confirms an open.
fn spawn_echo_relay<S>(stream: S)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let (mut ws_tx, mut ws_rx) = ws.split();
        let (mut pipe_tx, mut pipe_rx) = tokio::io::duplex(1 << 20);
        tokio::spawn(async move {
            while let Some(Ok(Message::Binary(data))) = ws_rx.next().await {
                pipe_tx.write_all(&data).await.unwrap();
            }
        });
        let mut magic = [0; 4];
        pipe_rx.read_exact(&mut magic).await.unwrap();
        assert_eq!(&magic, skymux_proto::PROTO_MAGIC);
        let mut frames = FrameReader::new(pipe_rx);
        let mut lane = 0;
        let mut received = 0;
        while let Ok(frame) = frames.read_frame().await {
            if frame.frame_type == FrameType::Join {
                lane = frame.parse_join().unwrap().lane;
            }
            if is_counted(frame.frame_type) {
                received += 1;
                let ack = Frame::ack(lane, received).encode();
                ws_tx.send(Message::Binary(ack.to_vec())).await.unwrap();
            }
            if !matches!(frame.frame_type, FrameType::Data | FrameType::Fin) {
                continue;
            }
            // Split at an odd size: message boundaries must not matter to the client.
            for part in frame.encode().chunks(1021) {
                ws_tx.send(Message::Binary(part.to_vec())).await.unwrap();
            }
        }
    });
}

fn config(relay_addr: String) -> PoolConfig {
    let mut config = PoolConfig::default();
    config.relay_addr = relay_addr;
    config.num_carriers = 1;
    config.optimistic_open = true;
    config
}

async fn ws_pool() -> Arc<CarrierPool> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { spawn_echo_relay(listener.accept().await.unwrap().0) });
    wait_until_connected(CarrierPool::start_ws(config(format!("ws://{addr}/mux"))).unwrap()).await
}

async fn wss_pool() -> Arc<CarrierPool> {
    let pki = std::env::temp_dir().join(format!("skymux-wss-carrier-{}", std::process::id()));
    generate_mtls_pki(&pki, &["localhost".to_string()]).unwrap();
    let file = |name: &str| pki.join(name);
    let server_tls =
        build_server_tls_config(&file("ca.crt"), &file("relay.crt"), &file("relay.key")).unwrap();
    let client_tls =
        build_client_tls_config(&file("ca.crt"), &file("client.crt"), &file("client.key")).unwrap();
    std::fs::remove_dir_all(&pki).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(server_tls);
        spawn_echo_relay(acceptor.accept(tcp).await.unwrap());
    });
    let config = config(format!("wss://localhost:{port}/mux"));
    wait_until_connected(CarrierPool::start(config, client_tls).unwrap()).await
}

async fn wait_until_connected(pool: Arc<CarrierPool>) -> Arc<CarrierPool> {
    while pool.metrics().await.healthy_carriers == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    pool
}

async fn assert_echoes_in_order(pool: Arc<CarrierPool>) {
    let mut stream = pool.open_stream("echo", 1).await.unwrap();
    let sent: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    stream.send_data(&sent).await.unwrap();
    stream.send_fin();

    let mut got = Vec::new();
    while let Some(StreamEvent::Data(data)) = stream.recv().await {
        got.extend_from_slice(&data);
    }
    assert!(
        got == sent,
        "echoed bytes differ from the {} sent",
        sent.len()
    );
}

#[tokio::test]
async fn data_survives_the_ws_round_trip_in_order() {
    assert_echoes_in_order(ws_pool().await).await;
}

#[tokio::test]
async fn data_survives_the_wss_round_trip_in_order() {
    assert_echoes_in_order(wss_pool().await).await;
}

/// A web server that treats requests with long headers as `on_long` says, in front of a relay.
async fn assert_connects_past(on_long: &'static str) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = config(format!("ws://{}/mux", listener.local_addr().unwrap()));
    config.auth_token = Some("a-token".to_string());
    config.allow_insecure_ws = true;
    config.blackhole_watchdog = true;
    tokio::spawn(async move {
        let mut ignored = Vec::new();
        loop {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let mut head = [0; 4096];
            let n = tcp.peek(&mut head).await.unwrap();
            if String::from_utf8_lossy(&head[..n]).contains("Bearer a-token\r\n") {
                spawn_echo_relay(tcp);
            } else if on_long == "silence" {
                ignored.push(tcp);
            } else {
                tcp.read_exact(&mut head[..n]).await.unwrap();
                let answer = format!("HTTP/1.1 {on_long}\r\nContent-Length: 0\r\n\r\n");
                let answer = if on_long == "hang up" { "" } else { &answer };
                tcp.write_all(answer.as_bytes()).await.unwrap();
            }
        }
    });
    let pool = CarrierPool::start_ws(config).unwrap();
    let connected = tokio::time::timeout(Duration::from_secs(15), wait_until_connected(pool));
    let pool = connected.await.unwrap_or_else(|_| panic!("{on_long}"));
    assert_echoes_in_order(pool).await;
}

#[tokio::test]
async fn a_web_server_that_dislikes_long_headers_gets_short_ones() {
    tokio::join!(
        assert_connects_past("431 Too Large"),
        assert_connects_past("403 Forbidden"),
        assert_connects_past("401 Unauthorized"),
        assert_connects_past("hang up"),
        assert_connects_past("silence"),
    );
}

#[tokio::test]
async fn abandoned_streams_stop_counting_as_unanswered_opens() {
    let pool = ws_pool().await;
    let mut reset = pool.open_stream("silent", 1).await.unwrap();
    let dropped = pool.open_stream("silent", 1).await.unwrap();
    assert_eq!(pool.metrics().await.unanswered_streams, 2);

    reset.send_rst();
    drop(dropped);
    tokio::time::timeout(Duration::from_secs(5), async {
        while pool.metrics().await.unanswered_streams != 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("both opens are forgotten");
}
