//! Requests through the relay's local HTTP proxy arrive whole and at the right server.

use crate::common::{free_addr, loopback_egress_policy, start_engine, start_test_pool};
use skymux_client::ClientListenConfig;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Accept one connection and return everything received until `end` shows up.
async fn receive(listener: TcpListener, end: &'static str) -> String {
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut got = Vec::new();
    while !String::from_utf8_lossy(&got).ends_with(end) {
        assert_ne!(stream.read_buf(&mut got).await.unwrap(), 0, "closed early");
    }
    String::from_utf8(got).unwrap()
}

#[tokio::test]
async fn bytes_sent_with_the_request_head_are_not_lost() {
    let (_tmp, pool) = start_test_pool("early-bytes", loopback_egress_policy()).await;
    let http_addr = free_addr().await;
    let listen = ClientListenConfig {
        socks_listen: free_addr().await.to_string(),
        http_listen: http_addr.to_string(),
        accel_listen: None,
        control_listen: None,
        ..ClientListenConfig::default()
    };
    start_engine(pool, listen).await;

    for connect in [true, false] {
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = origin.local_addr().unwrap();
        let request = if connect {
            format!("CONNECT {addr} HTTP/1.1\r\n\r\nearly")
        } else {
            format!("POST http://{addr}/p HTTP/1.1\r\nConnection: keep-alive\r\nContent-Length: 5\r\n\r\nearly")
        };
        let mut client = TcpStream::connect(http_addr).await.unwrap();
        client.write_all(request.as_bytes()).await.unwrap();
        let got = tokio::time::timeout(Duration::from_secs(5), receive(origin, "early"))
            .await
            .expect("early bytes reach the server");
        if !connect {
            // Otherwise the client could reuse this connection for a different host.
            assert!(got.contains("Connection: close\r\n"), "{got}");
            assert!(!got.contains("keep-alive"), "{got}");
        }
    }
}

#[tokio::test]
async fn a_site_neither_gets_nor_answers_a_request_for_another() {
    let (_tmp, pool) = start_test_pool("one-request", loopback_egress_policy()).await;
    let http_addr = free_addr().await;
    let listen = ClientListenConfig {
        socks_listen: free_addr().await.to_string(),
        http_listen: http_addr.to_string(),
        accel_listen: None,
        control_listen: None,
        ..ClientListenConfig::default()
    };
    start_engine(pool, listen).await;

    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = origin.local_addr().unwrap();
    let mut client = TcpStream::connect(http_addr).await.unwrap();
    let first = format!("GET http://{addr}/ HTTP/1.1\r\n\r\n");
    client.write_all(first.as_bytes()).await.unwrap();
    let (mut site, _) = origin.accept().await.unwrap();
    let answer = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
    site.write_all(answer).await.unwrap();
    client.read_exact(&mut [0; 38]).await.unwrap();

    let other = b"GET http://other.example/ HTTP/1.1\r\nCookie: secret=1\r\n\r\n";
    client.write_all(other).await.unwrap();
    let mut got = Vec::new();
    // The end may be a reset.
    let _ = tokio::time::timeout(Duration::from_secs(5), site.read_to_end(&mut got))
        .await
        .expect("the site's connection ends");
    let got = String::from_utf8(got).unwrap();
    assert!(
        got.starts_with("GET / ") && !got.contains("secret"),
        "{got}"
    );
    let _ = site.write_all(b"one more").await;
    drop(site);
    let mut reply = Vec::new();
    let _ = client.read_to_end(&mut reply).await;
    assert_eq!(reply, b"", "the site answered for another");
}
