//! What browsers and the operator get from the relay's plain HTTP side.

use skymux_relay::{run_ws_relay, RelayConfig};
use skymux_service::Service;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const OPERATOR_TOKEN: &str = "9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e7b0d5a3f";

async fn start() -> SocketAddr {
    // Reserved by binding, then released for the relay.
    let addr = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap();
    let cfg = RelayConfig {
        listen_addr: addr.to_string(),
        ..RelayConfig::default()
    };
    let relay = run_ws_relay(cfg, OPERATOR_TOKEN.to_string(), Service::from_env());
    tokio::spawn(async move { relay.await.unwrap() });
    while TcpStream::connect(addr).await.is_err() {
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    addr
}

/// Sends one request and returns the response head and body.
async fn send(addr: SocketAddr, line: &str, headers: &str, body: &str) -> (String, Vec<u8>) {
    let mut socket = TcpStream::connect(addr).await.unwrap();
    let request = format!(
        "{line} HTTP/1.1\r\nHost: relay\r\n{headers}Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    socket.read_to_end(&mut response).await.unwrap();
    let end = response.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8(response[..end].to_vec()).unwrap();
    (head, response[end + 4..].to_vec())
}

#[tokio::test]
async fn unknown_addresses_are_not_found_for_people_and_programs() {
    let addr = start().await;
    for path in ["/pricng", "/health/x", "/mux"] {
        let (head, body) = send(addr, &format!("GET {path}"), "Accept: text/html\r\n", "").await;
        assert!(head.starts_with("HTTP/1.1 404 "), "{path}: {head}");
        assert!(head.contains("Content-Type: text/html"), "{path}: {head}");
        assert!(head.contains("no-store"), "{path}: {head}");
        assert!(String::from_utf8(body).unwrap().contains("href=\"/\""));

        let (head, body) = send(addr, &format!("GET {path}"), "", "").await;
        assert!(head.starts_with("HTTP/1.1 404 "), "{path}: {head}");
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["ok"], false, "{path}");
    }
    for path in ["/", "/health"] {
        let (head, body) = send(addr, &format!("GET {path}"), "", "").await;
        assert!(head.starts_with("HTTP/1.1 200 "), "{path}: {head}");
        assert!(head.contains("no-store"), "{path}: {head}");
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["service"], "skymux-ws-relay", "{path}");
    }
}

#[tokio::test]
async fn public_pages_are_compressed_and_cached_but_payment_answers_are_not() {
    let addr = start().await;
    let browser = "Accept: text/html\r\nAccept-Encoding: gzip, br\r\n";
    for path in ["/", "/pricing"] {
        let (plain_head, plain) =
            send(addr, &format!("GET {path}"), "Accept: text/html\r\n", "").await;
        let (head, packed) = send(addr, &format!("GET {path}"), browser, "").await;
        assert!(!plain_head.contains("Content-Encoding"), "{path}");
        for head in [&plain_head, &head] {
            assert!(head.contains("Cache-Control: public, max-age=600"));
            assert!(head.contains("Vary: Accept, Accept-Encoding"));
        }
        assert!(head.contains("Content-Encoding: gzip"), "{path}: {head}");
        let mut unpacked = Vec::new();
        std::io::Read::read_to_end(
            &mut flate2::read::GzDecoder::new(&packed[..]),
            &mut unpacked,
        )
        .unwrap();
        assert_eq!(unpacked, plain, "{path}");
        assert!(packed.len() * 2 < plain.len(), "{path}: {}", packed.len());
    }
    for path in ["/checkout/success", "/api/billing/status"] {
        let (head, _) = send(addr, &format!("GET {path}"), browser, "").await;
        assert!(head.contains("Cache-Control: no-store"), "{path}: {head}");
        assert!(!head.contains("Content-Encoding"), "{path}: {head}");
    }
}

#[tokio::test]
async fn only_the_operator_can_read_or_delete_a_report() {
    let addr = start().await;
    for path in ["/debug/reports", "/debug/latest"] {
        let (head, _) = send(addr, &format!("GET {path}"), "", "").await;
        assert!(head.starts_with("HTTP/1.1 401 "), "{path}: {head}");
    }
    let operator = format!("Authorization: Bearer {OPERATOR_TOKEN}\r\n");
    let (_, body) = send(addr, "POST /debug/report", "", r#"{"note":"slow"}"#).await;
    let sent: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let delete = format!(
        "DELETE /debug/reports/{}",
        sent["report_id"].as_str().unwrap()
    );

    let (head, _) = send(addr, &delete, "", "").await;
    assert!(head.starts_with("HTTP/1.1 401 "), "{head}");
    let (_, body) = send(addr, "GET /debug/latest", &operator, "").await;
    let latest: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(latest["report"]["report_id"], sent["report_id"]);
    assert_eq!(latest["report"]["payload"]["note"], "slow");

    let (head, _) = send(addr, &delete, &operator, "").await;
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    let (head, _) = send(addr, &delete, &operator, "").await;
    assert!(head.starts_with("HTTP/1.1 404 "), "{head}");
}

#[tokio::test]
async fn an_unknown_pass_opens_no_tunnel_and_leaves_the_site_open() {
    let addr = start().await;
    let upgrade = "Accept: text/html\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
                   Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\
                   Authorization: Bearer SKYMUX-1234-5678-9ABC-DEF0-1234-5678-9ABC-0001\r\n";
    for _ in 0..20 {
        let (head, _) = send(addr, "GET /mux", upgrade, "").await;
        assert!(head.starts_with("HTTP/1.1 401 "), "{head}");
    }
    let (head, _) = send(addr, "GET /pricing", "", "").await;
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
}

#[tokio::test]
async fn visual_assets_arrive_intact_and_cacheable() {
    let addr = start().await;
    for (path, mime, magic, limit) in [
        ("/alpine.webp", "image/webp", b"RIFF".as_slice(), 125_000),
        ("/archivo.woff2", "font/woff2", b"wOF2", 36_000),
        ("/alpine.css", "text/css", b"", 14_000),
        ("/ticket.css", "text/css", b"", 3_000),
    ] {
        let (head, data) = send(addr, &format!("GET {path}"), "", "").await;
        assert!(head.starts_with("HTTP/1.1 200 "));
        assert!(head.contains(&format!("Content-Type: {mime}")));
        assert!(head.contains("Cache-Control: public"));
        assert!(data.starts_with(magic) && !data.is_empty() && data.len() <= limit);
        if mime == "text/css" {
            let css = String::from_utf8(data).unwrap();
            assert!(!css.contains("@import"));
            assert!(!css.replace(r#"url("/archivo.woff2")"#, "").contains("url("));
        }
    }
}
