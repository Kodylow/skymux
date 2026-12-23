use crate::common::{free_addr, http_get_raw, loopback_egress_policy, start_test_pool};
use serde_json::Value;
use skymux_client::direct::DirectAccelerator;
use skymux_client::{ClientListenConfig, Engine, Mode};
use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::TcpListener;

fn on_free_ports() -> ClientListenConfig {
    ClientListenConfig {
        socks_listen: "127.0.0.1:0".to_string(),
        http_listen: "127.0.0.1:0".to_string(),
        accel_listen: None,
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
    let proxy = format!("PROXY 127.0.0.1:{}", engine.proxies().http.port());
    assert!(pac.contains(&proxy), "{pac}");
    let page = get(control, "/").await;
    assert!(page.starts_with("HTTP/1.1 200 OK"), "{page}");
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

#[tokio::test]
async fn the_edge_proxy_needs_a_relay() {
    let cfg = ClientListenConfig {
        accel_listen: Some("127.0.0.1:0".to_string()),
        ..on_free_ports()
    };
    let err = Engine::start(direct(), cfg).await.err().unwrap();
    assert!(err.to_string().contains("needs a relay"), "{err}");
}
