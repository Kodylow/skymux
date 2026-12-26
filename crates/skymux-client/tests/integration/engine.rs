use crate::common::{free_addr, http_get_raw, loopback_egress_policy, start_test_pool};
use serde_json::Value;
use skymux_client::direct::DirectAccelerator;
use skymux_client::{ClientListenConfig, Engine, Mode};
use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{timeout, Instant};

fn on_free_ports() -> ClientListenConfig {
    ClientListenConfig {
        socks_listen: "127.0.0.1:0".to_string(),
        http_listen: "127.0.0.1:0".to_string(),
        control_listen: None,
        ..ClientListenConfig::default()
    }
}

fn direct() -> Mode {
    Arc::new(DirectAccelerator::new()).into()
}

async fn get(control: SocketAddr, path: &str) -> String {
    let request = format!("GET {path} HTTP/1.1\r\nHost: {control}\r\nConnection: close\r\n\r\n");
    String::from_utf8(http_get_raw(control, &request).await).unwrap()
}

fn fields(value: impl serde::Serialize) -> BTreeSet<String> {
    let Value::Object(map) = serde_json::to_value(value).unwrap() else {
        panic!("expected an object");
    };
    map.into_iter().map(|(name, _)| name).collect()
}

#[tokio::test]
async fn both_modes_report_the_same_fields() {
    let (tmp, pool) = start_test_pool("engine-status", loopback_egress_policy()).await;
    let relay = Engine::start(pool, on_free_ports()).await.unwrap();
    let direct = Engine::start(direct(), on_free_ports()).await.unwrap();

    let only_direct = ["dns_cache_hits", "dns_cache_misses", "failed_dials"];
    let mut expected = fields(relay.status().await);
    expected.extend(only_direct.map(String::from));
    assert_eq!(fields(direct.status().await), expected);
    assert_eq!(
        fields(direct.diagnostics().await),
        fields(relay.diagnostics().await)
    );
    assert_eq!(relay.status().await.mode, "relay");
    assert_eq!(direct.status().await.mode, "direct");
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn direct_mode_has_the_dashboard_and_the_proxy_file() {
    let control = free_addr().await;
    let cfg = ClientListenConfig {
        control_listen: Some(control.to_string()),
        ..on_free_ports()
    };
    let engine = Engine::start(direct(), cfg).await.unwrap();

    let status = get(control, "/status").await;
    assert!(status.contains(r#""mode": "direct""#), "{status}");
    let pac = get(control, "/proxy.pac").await;
    let proxy = format!("PROXY 127.0.0.1:{}", engine.proxies().optional.port());
    assert!(pac.contains(&proxy), "{pac}");
    // The extension reads what browsers fetch, so with it they stay however far the internet is.
    let status = get(control, "/status?from=extension").await;
    assert!(status.contains(r#""mode": "direct""#), "{status}");
    let page = get(control, "/").await;
    assert!(page.starts_with("HTTP/1.1 200 OK"), "{page}");
}

/// A browser keeps the proxy file for hours. If the port in it were closed with a relay, the browser
/// would go around the relay.
#[tokio::test]
async fn a_browser_with_an_old_proxy_file_stays_on_skymux_in_the_other_mode() {
    let control = free_addr().await;
    let cfg = || ClientListenConfig {
        control_listen: Some(control.to_string()),
        always_relay: true,
        ..on_free_ports()
    };
    let engine = Engine::start(direct(), cfg()).await.unwrap();
    let before = engine.proxies().optional;
    assert_ne!(before, engine.proxies().http);
    drop(engine);
    // The servers are cancelled the next time the runtime runs.
    tokio::task::yield_now().await;

    let (_tmp, pool) = start_test_pool("engine-switch", loopback_egress_policy()).await;
    let engine = Engine::start(pool.clone(), cfg()).await.unwrap();
    assert_eq!(engine.proxies().optional, engine.proxies().http);
    let site = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = site.local_addr().unwrap();
    let request = format!("CONNECT {at} HTTP/1.1\r\nHost: {at}\r\n\r\n");
    let (answer, _) = tokio::join!(ask(before, request.as_bytes()), async {
        drop(site.accept().await)
    });
    assert!(answer.starts_with(b"HTTP/1.1 200 "), "{answer:?}");
    assert_eq!(pool.metrics().await.total_streams_opened, 1);
}

#[tokio::test]
async fn a_failed_start_names_the_address_and_leaves_nothing_open() {
    let holder = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let taken = holder.local_addr().unwrap();
    let socks = free_addr().await;
    let cfg = ClientListenConfig {
        socks_listen: socks.to_string(),
        http_listen: taken.to_string(),
        ..on_free_ports()
    };
    let err = Engine::start(direct(), cfg).await.err().unwrap();
    assert_eq!(err.to_string(), format!("cannot listen on {taken}"));
    TcpListener::bind(socks).await.unwrap();
}

#[tokio::test]
async fn dropping_the_engine_closes_its_ports() {
    let engine = Engine::start(direct(), on_free_ports()).await.unwrap();
    let ports = [engine.proxies().socks, engine.proxies().http];
    drop(engine);
    // The servers are cancelled the next time the runtime runs.
    tokio::task::yield_now().await;
    for port in ports {
        TcpListener::bind(port).await.unwrap();
    }
}

/// What the proxy at `addr` answers to `request` before it closes the connection.
async fn ask(addr: SocketAddr, request: &[u8]) -> Vec<u8> {
    let mut app = TcpStream::connect(addr).await.unwrap();
    app.write_all(request).await.unwrap();
    let mut answer = Vec::new();
    let read = timeout(Duration::from_secs(5), app.read_to_end(&mut answer));
    read.await.expect("the app was left waiting").unwrap();
    answer
}

#[tokio::test]
async fn a_full_proxy_says_so_at_once_and_recovers() {
    let cfg = ClientListenConfig {
        // Room for a single connection beside what the dashboard needs.
        open_files: Some(66),
        control_listen: Some(free_addr().await.to_string()),
        ..on_free_ports()
    };
    let control = cfg.control_listen.clone().unwrap().parse().unwrap();
    let engine = Engine::start(direct(), cfg).await.unwrap();
    let (http, socks) = (engine.proxies().http, engine.proxies().socks);
    // Direct Mode refuses this device, so a request that got in is answered with 502.
    let request = b"CONNECT 127.0.0.1:9 HTTP/1.1\r\nHost: x\r\n\r\n";

    let first = TcpStream::connect(http).await.unwrap();
    let refused = ask(http, request).await;
    assert!(refused.starts_with(b"HTTP/1.1 503 "), "{refused:?}");
    let refused = ask(
        socks,
        b"\x05\x01\x00\x05\x01\x00\x01\x7f\x00\x00\x01\x00\x09",
    )
    .await;
    assert_eq!(refused, [5, 0, 5, 1, 0, 1, 0, 0, 0, 0, 0, 0]);
    assert!(get(control, "/status").await.contains("direct"));

    drop(first);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ask(http, request).await.starts_with(b"HTTP/1.1 502 ") {
        assert!(
            Instant::now() < deadline,
            "the closed connection still counts"
        );
    }
}
