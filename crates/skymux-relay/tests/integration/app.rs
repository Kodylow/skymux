//! What an app plugged into the relay sees and may decide.

use crate::common::{free_addr, serve};
use futures_util::future::BoxFuture;
use skymux_relay::{
    run_ws_relay, Admission, App, Guest, HttpRequest, HttpResponse, NoApp, RelayConfig,
};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Notify;

const OPERATOR_TOKEN: &str = "9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e7b0d5a3f";

#[derive(Default)]
struct TestApp {
    ended: Arc<Notify>,
}

impl App for TestApp {
    fn operator_only(&self, request: &HttpRequest) -> bool {
        request.path == "/secret"
    }

    fn respond<'a>(&'a self, request: &'a HttpRequest) -> BoxFuture<'a, Option<HttpResponse>> {
        Box::pin(async move {
            matches!(request.path.as_str(), "/secret" | "/health" | "/shop")
                .then(|| HttpResponse::uncached("200 OK", "text/plain", "from the app"))
        })
    }

    fn admit<'a>(&'a self, _peer: IpAddr, token: &'a str) -> BoxFuture<'a, Admission> {
        Box::pin(async move {
            match token {
                "guest" => {
                    let ended = self.ended.clone();
                    Admission::Admitted(Guest {
                        id: "guest".to_string(),
                        ended: Box::pin(async move { ended.notified().await }),
                    })
                }
                "eager" => Admission::Throttled,
                "unlucky" => Admission::Unavailable,
                _ => Admission::Refused,
            }
        })
    }
}

async fn start(app: Arc<dyn App>) -> SocketAddr {
    let addr = free_addr();
    let cfg = RelayConfig {
        listen_addr: addr.to_string(),
        ..RelayConfig::default()
    };
    serve(run_ws_relay(cfg, OPERATOR_TOKEN.to_string(), app)).await;
    addr
}

async fn get(addr: SocketAddr, line: &str, token: &str) -> String {
    let mut socket = TcpStream::connect(addr).await.unwrap();
    let request =
        format!("{line} HTTP/1.1\r\nHost: relay\r\nAuthorization: Bearer {token}\r\n\r\n");
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    socket.read_to_string(&mut response).await.unwrap();
    response
}

/// Asks for a tunnel. Returns the open connection and the status line.
async fn tunnel(addr: SocketAddr, token: &str) -> (TcpStream, String) {
    let mut socket = TcpStream::connect(addr).await.unwrap();
    let request = format!(
        "GET /mux HTTP/1.1\r\nHost: relay\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\
         Authorization: Bearer {token}\r\n\r\n"
    );
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut buf = [0u8; 1024];
    let n = socket.read(&mut buf).await.unwrap();
    let head = String::from_utf8_lossy(&buf[..n]).into_owned();
    (socket, head.lines().next().unwrap().to_string())
}

#[tokio::test]
async fn an_app_answers_only_what_the_relay_leaves_and_never_checks_the_operator_itself() {
    let addr = start(Arc::new(TestApp::default())).await;
    assert!(get(addr, "GET /shop", "").await.ends_with("from the app"));
    assert!(get(addr, "GET /health", "")
        .await
        .contains("skymux-ws-relay"));

    let refused = get(addr, "GET /secret", "wrong").await;
    assert!(refused.starts_with("HTTP/1.1 401 "), "{refused}");
    let shown = get(addr, "GET /secret", OPERATOR_TOKEN).await;
    assert!(shown.ends_with("from the app"), "{shown}");

    let head = get(addr, "HEAD /shop", "").await;
    assert!(head.contains("Content-Length: 12\r\n") && head.ends_with("\r\n\r\n"));
}

#[tokio::test]
async fn an_app_lets_guests_in_and_closes_their_tunnels() {
    let app = Arc::new(TestApp::default());
    let addr = start(app.clone()).await;
    assert!(tunnel(addr, "eager").await.1.contains("429"));
    assert!(tunnel(addr, "unlucky").await.1.contains("503"));
    assert!(tunnel(addr, "stranger").await.1.contains("401"));

    let (mut socket, status) = tunnel(addr, "guest").await;
    assert!(status.contains("101"), "{status}");
    app.ended.notify_one();
    let closed = async { while matches!(socket.read(&mut [0u8; 1024]).await, Ok(n) if n > 0) {} };
    tokio::time::timeout(Duration::from_secs(5), closed)
        .await
        .expect("the tunnel stayed open after the guest's time ended");
}

#[tokio::test]
async fn a_relay_without_an_app_only_carries_tunnels() {
    let addr = start(Arc::new(NoApp)).await;
    for path in ["/", "/health"] {
        let answer = get(addr, &format!("GET {path}"), "").await;
        assert!(answer.contains("skymux-ws-relay"), "{path}: {answer}");
    }
    let missing = get(addr, "GET /pricing", "").await;
    assert!(missing.starts_with("HTTP/1.1 404 "), "{missing}");
    assert!(tunnel(addr, "guest").await.1.contains("401"));
    assert!(tunnel(addr, OPERATOR_TOKEN).await.1.contains("101"));
}
