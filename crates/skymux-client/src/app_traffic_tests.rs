use super::*;
use crate::proxy::express::LocalPages;
use crate::proxy::http::handle_http;
use skymux_core::PoolConfig;
use skymux_relay::{run_ws_relay, NoApp, RelayConfig};
use std::net::SocketAddr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket};

const TOKEN: &str = "9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e7b0d5a3f";

async fn site() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut app, _)) = listener.accept().await {
            let mut request = [0; 1024];
            let _ = app.read(&mut request).await;
            let _ = app.write_all(b"HTTP/1.1 204 No Content\r\n\r\n").await;
        }
    });
    address
}

async fn through_proxy(traffic: &Arc<AppTraffic>, request: &str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut app = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (proxy_side, _) = listener.accept().await.unwrap();
    tokio::spawn(handle_http(
        proxy_side,
        traffic.clone(),
        LocalPages::default(),
    ));
    app.write_all(request.as_bytes()).await.unwrap();
    let mut reply = String::new();
    app.read_to_string(&mut reply).await.unwrap();
    reply
}

/// The pool keeps calling this address until the test program ends, so the port stays taken.
/// Once free, it could go to a server in another test, which would get those calls.
fn dead_relay() -> Arc<CarrierPool> {
    let nobody = TcpSocket::new_v4().unwrap();
    nobody.bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
    let address = nobody.local_addr().unwrap();
    // It never listens, so every connection is refused.
    std::mem::forget(nobody);
    relay_at(address)
}

fn relay_at(address: SocketAddr) -> Arc<CarrierPool> {
    let relay_addr = format!("ws://{address}/mux");
    CarrierPool::start_ws(PoolConfig {
        relay_addr,
        server_name: "localhost".into(),
        num_carriers: 2,
        optimistic_open: true,
        priority_scheduling: true,
        blackhole_watchdog: true,
        auth_token: Some(TOKEN.into()),
        allow_insecure_ws: true,
        relay_spki_pin_sha256: None,
        relay_ports: Vec::new(),
        sister_of: None,
        relay_addr_file: None,
    })
    .unwrap()
}

/// Stands in front of a relay, as a hosting service does: while the relay is away it still
/// accepts connections, and closes them after a moment.
async fn front_of(relay: SocketAddr, away: tokio::sync::watch::Receiver<bool>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut device, _)) = listener.accept().await {
            let mut away = away.clone();
            tokio::spawn(async move {
                if *away.borrow() {
                    return tokio::time::sleep(Duration::from_millis(300)).await;
                }
                let mut relay = TcpStream::connect(relay).await.unwrap();
                tokio::select! {
                    _ = tokio::io::copy_bidirectional(&mut device, &mut relay) => {}
                    _ = away.wait_for(|away| *away) => {}
                }
            });
        }
    });
    address
}

#[tokio::test]
async fn an_open_site_is_let_go_when_the_relay_goes_away() {
    let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay_addr = relay.local_addr().unwrap();
    drop(relay);
    let config = RelayConfig {
        listen_addr: relay_addr.to_string(),
        egress_policy: EgressPolicy {
            allow_loopback: true,
            allow_private: false,
            allowed_ports: None,
        },
        ..RelayConfig::default()
    };
    let token = TOKEN.to_string();
    tokio::spawn(run_ws_relay(config, token, Arc::new(NoApp)));
    let (go_away, away) = tokio::sync::watch::channel(false);
    let pool = relay_at(front_of(relay_addr, away).await);
    tokio::time::timeout(Duration::from_secs(5), pool.connected())
        .await
        .unwrap();

    // A site that keeps connections and answers every request.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let site = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut app, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = [0; 1024];
                while let Ok(1..) = app.read(&mut request).await {
                    let _ = app.write_all(b"page").await;
                }
            });
        }
    });
    let direct = Arc::new(DirectAccelerator::new().allow_loopback());
    let traffic = Arc::new(AppTraffic::new(Some(pool.clone()), direct).relay_any_port());
    let open = async || {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let app = TcpStream::connect(listener.local_addr().unwrap());
        let (app, accepted) = tokio::join!(app, listener.accept());
        tokio::spawn(
            traffic
                .clone()
                .carry(accepted.unwrap().0, "127.0.0.1", site.port()),
        );
        app.unwrap()
    };
    let ask = async |app: &mut TcpStream| {
        let mut page = [0; 4];
        app.write_all(b"GET").await.unwrap();
        app.read(&mut page).await.unwrap_or(0)
    };
    let (mut asking, mut quiet) = (open().await, open().await);
    assert_eq!(ask(&mut asking).await, 4);
    assert_eq!(ask(&mut quiet).await, 4);

    go_away.send(true).unwrap();
    let told = tokio::time::timeout(Duration::from_secs(10), ask(&mut asking)).await;
    assert_eq!(told, Ok(0), "the app still waits for the relay");
    assert_eq!(
        ask(&mut open().await).await,
        4,
        "asking again goes directly"
    );
    // Nobody waits for this one, so it continues when the relay is back.
    go_away.send(false).unwrap();
    tokio::time::timeout(Duration::from_secs(20), pool.connected())
        .await
        .unwrap();
    let answered = tokio::time::timeout(Duration::from_secs(20), ask(&mut quiet)).await;
    assert_eq!(answered, Ok(4));
}

#[tokio::test]
async fn without_the_fallback_only_a_chosen_site_leaves_the_relay_out() {
    let direct = Arc::new(DirectAccelerator::new().allow_loopback());
    let sites = Arc::new(DirectSites::new(&["127.0.0.1"]).unwrap());
    let traffic = AppTraffic::new(Some(dead_relay()), direct);
    let traffic = Arc::new(traffic.with_direct_sites(sites).without_fallback());
    let site = site().await;
    let chosen = format!("GET http://{site}/ HTTP/1.1\r\n\r\n");
    let other = format!("GET http://localhost:{}/ HTTP/1.1\r\n\r\n", site.port());

    let reply = through_proxy(&traffic, &chosen).await;
    assert_eq!(reply, "HTTP/1.1 204 No Content\r\n\r\n");
    let alone = through_proxy(&traffic, &other);
    if let Ok(reply) = tokio::time::timeout(Duration::from_secs(1), alone).await {
        assert!(!reply.contains("204"), "{reply}");
    }
}

/// What a chosen site gets, and what the app gets, when it sends `first` for that site and then
/// `later`. The site answers `answer` in between. It keeps the connection although it was asked
/// to close it, and once it hears that nothing follows, it sends one more answer.
async fn talk_to_site(first: &str, answer: &str, later: &str) -> (String, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let site = listener.local_addr().unwrap();
    let direct = Arc::new(DirectAccelerator::new().allow_loopback());
    let sites = Arc::new(DirectSites::new(&["127.0.0.1"]).unwrap());
    let traffic = AppTraffic::new(Some(dead_relay()), direct);
    let traffic = Arc::new(traffic.with_direct_sites(sites).without_fallback());

    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut app = TcpStream::connect(proxy.local_addr().unwrap())
        .await
        .unwrap();
    let (proxy_side, _) = proxy.accept().await.unwrap();
    tokio::spawn(handle_http(proxy_side, traffic, LocalPages::default()));
    let first = first.replace("SITE", &format!("http://{site}"));
    app.write_all(first.as_bytes()).await.unwrap();
    let (mut conn, _) = listener.accept().await.unwrap();
    let mut got = vec![0; 4096];
    let n = conn.read(&mut got).await.unwrap();
    got.truncate(n);
    conn.write_all(answer.as_bytes()).await.unwrap();
    let mut reply = vec![0; answer.len()];
    app.read_exact(&mut reply).await.unwrap();

    app.write_all(later.as_bytes()).await.unwrap();
    app.shutdown().await.unwrap();
    conn.read_to_end(&mut got).await.unwrap();
    // Fails if the connection is gone, as it should be when another request followed.
    let _ = conn.write_all(b"one more").await;
    drop(conn);
    let _ = app.read_to_end(&mut reply).await;
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (text(got), text(reply))
}

const KEPT: &str = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
const UPGRADE: &str = "GET SITE/ HTTP/1.1\r\nConnection: Upgrade\r\nUpgrade: h2c\r\n\r\n";

#[tokio::test]
async fn a_site_neither_gets_nor_answers_a_request_for_another() {
    let other = "GET http://other.example/account HTTP/1.1\r\nCookie: secret=1\r\n\r\n";
    for first in [
        "GET SITE/ HTTP/1.1\r\n\r\n",
        "POST SITE/ HTTP/1.1\r\nContent-Length: 2\r\n\r\nhi",
        "POST SITE/ HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nhi\r\n0\r\n\r\n",
        UPGRADE,
    ] {
        let (got, reply) = talk_to_site(first, KEPT, other).await;
        assert!(!got.contains("secret"), "{got}");
        assert_eq!(reply, KEPT);
    }
}

#[tokio::test]
async fn an_app_that_only_stopped_sending_gets_the_whole_answer() {
    // Some apps end a body with a line that they don't count.
    for later in ["", "\r\n"] {
        let first = "POST SITE/ HTTP/1.1\r\nContent-Length: 2\r\n\r\nhi";
        let (got, reply) = talk_to_site(first, KEPT, later).await;
        assert!(got.ends_with("\r\n\r\nhi"), "{got}");
        assert_eq!(reply, format!("{KEPT}one more"));
    }
    let agreed = "HTTP/1.1 101 Switching Protocols\r\n\r\n";
    let (got, reply) = talk_to_site(UPGRADE, agreed, "more").await;
    assert!(got.ends_with("\r\n\r\nmore"), "{got}");
    assert_eq!(reply, format!("{agreed}one more"));
}

async fn assert_online_with(pool: Arc<CarrierPool>) {
    let direct = Arc::new(DirectAccelerator::new().allow_loopback());
    let relay_first = Arc::new(AppTraffic::new(Some(pool), direct).relay_any_port());
    let site = site().await;

    let tunnel = format!("CONNECT {site} HTTP/1.1\r\n\r\nGET / HTTP/1.1\r\n\r\n");
    let reply = through_proxy(&relay_first, &tunnel).await;
    assert!(reply.ends_with("204 No Content\r\n\r\n"), "{reply}");

    let plain = format!("GET http://{site}/ HTTP/1.1\r\nHost: {site}\r\n\r\n");
    let reply = through_proxy(&relay_first, &plain).await;
    assert!(reply.starts_with("HTTP/1.1 204"), "{reply}");
}

#[tokio::test]
async fn apps_that_use_the_proxy_stay_online_without_the_relay() {
    assert_online_with(dead_relay()).await;
}

/// The web server in front of a relay answers even while the relay is down.
#[tokio::test]
async fn apps_that_use_the_proxy_stay_online_while_the_relay_restarts() {
    let front = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = front.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut tunnel, _)) = front.accept().await {
            let _ = tunnel.read(&mut [0; 8192]).await;
            let answer = b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n";
            let _ = tunnel.write_all(answer).await;
        }
    });
    let online = assert_online_with(relay_at(address));
    tokio::time::timeout(Duration::from_secs(10), online)
        .await
        .expect("apps wait for a relay that is down");
}

#[path = "nearer_traffic_tests.rs"]
mod nearer;
