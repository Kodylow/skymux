mod common;

use bytes::Bytes;
use common::{free_addr, loopback_egress_policy, start_test_pool};
use skymux_client::{run_client_listeners, ClientListenConfig};
use skymux_core::{CarrierPool, PoolConfig};
use skymux_proto::{
    build_client_tls_config, build_server_tls_config, generate_mtls_pki, write_frame, Frame,
    FrameType, PROTO_MAGIC,
};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;

const MIB: usize = 1024 * 1024;

/// An echo server stops reading while its replies are stuck, so a proxy that stops receiving
/// while it waits to send would leave both sides waiting forever.
#[tokio::test]
async fn upload_and_download_on_one_stream_do_not_deadlock() {
    const TOTAL: usize = 24 * MIB;
    let echo = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let echo_addr = echo.local_addr().unwrap();
    tokio::spawn(async move {
        let (sock, _) = echo.accept().await.unwrap();
        let (mut rd, mut wr) = sock.into_split();
        tokio::io::copy(&mut rd, &mut wr).await.unwrap();
    });

    let (tmp, pool) = start_test_pool("echo", loopback_egress_policy()).await;
    let http_addr = free_addr().await;
    let config = ClientListenConfig {
        socks_listen: free_addr().await.to_string(),
        http_listen: http_addr.to_string(),
        ..ClientListenConfig::default()
    };
    tokio::spawn(async move { run_client_listeners(pool, config).await.unwrap() });
    tokio::time::sleep(Duration::from_millis(350)).await;

    let mut sock = TcpStream::connect(http_addr).await.unwrap();
    let connect = format!("CONNECT {echo_addr} HTTP/1.1\r\nHost: {echo_addr}\r\n\r\n");
    sock.write_all(connect.as_bytes()).await.unwrap();
    let mut reply = Vec::new();
    while !reply.ends_with(b"\r\n\r\n") {
        reply.push(sock.read_u8().await.unwrap());
    }
    assert!(reply.starts_with(b"HTTP/1.1 200"));

    let (mut rd, mut wr) = sock.into_split();
    tokio::spawn(async move {
        wr.write_all(&vec![0x5A; TOTAL]).await.unwrap();
        std::future::pending::<()>().await;
    });
    // Start reading late, so that both directions fill up first.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mut echoed = vec![0; TOTAL];
    tokio::time::timeout(Duration::from_secs(15), rd.read_exact(&mut echoed))
        .await
        .expect("echo stalled")
        .unwrap();
    assert!(echoed.iter().all(|&b| b == 0x5A));
    let _ = std::fs::remove_dir_all(tmp);
}

#[tokio::test]
async fn relay_on_another_version_is_reported_clearly() {
    let pki = std::env::temp_dir().join(format!("skymux-version-{}", std::process::id()));
    generate_mtls_pki(&pki, &["localhost".to_string()]).unwrap();
    let file = |name: &str| pki.join(name);
    let server_tls =
        build_server_tls_config(&file("ca.crt"), &file("relay.crt"), &file("relay.key")).unwrap();
    let client_tls =
        build_client_tls_config(&file("ca.crt"), &file("client.crt"), &file("client.key")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = PoolConfig::default();
    config.relay_addr = listener.local_addr().unwrap().to_string();
    config.num_carriers = 1;
    let pool = CarrierPool::start(config, client_tls).unwrap();

    let (tcp, _) = listener.accept().await.unwrap();
    let mut io = TlsAcceptor::from(server_tls).accept(tcp).await.unwrap();
    let mut magic = [0; 4];
    io.read_exact(&mut magic).await.unwrap();
    assert_eq!(&magic, PROTO_MAGIC);
    let reply = Frame::new(FrameType::WrongVersion, 0, Bytes::from_static(b"SKM9"));
    write_frame(&mut io, &reply).await.unwrap();
    io.flush().await.unwrap();

    let reported = async {
        loop {
            let events = pool.diagnostic_bundle().await.events;
            if let Some(event) = events.first() {
                return event.detail.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let detail = tokio::time::timeout(Duration::from_secs(5), reported).await;
    let detail = detail.expect("the mismatch must be reported");
    assert!(detail.contains("SKM9"), "{detail}");
    assert!(detail.contains("same Skymux version"), "{detail}");
    let _ = std::fs::remove_dir_all(pki);
}
