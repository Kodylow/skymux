//! The WebSocket relay path used by hosted relays, end to end.

use crate::common::{
    free_addr, loopback_egress_policy, serve, start_test_origin, wait_for_carriers,
};
use skymux_core::{CarrierPool, PoolConfig, StreamEvent};
use skymux_relay::{run_ws_relay, NoApp, RelayConfig};
use std::sync::Arc;
use std::time::Duration;

const TOKEN: &str = "9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e7b0d5a3f";

fn ws_pool_config(relay_addr: std::net::SocketAddr, token: &str) -> PoolConfig {
    let mut cfg = PoolConfig::default();
    cfg.relay_addr = format!("ws://{relay_addr}/mux");
    cfg.num_carriers = 2;
    cfg.optimistic_open = true;
    cfg.priority_scheduling = true;
    cfg.auth_token = Some(token.to_string());
    cfg.allow_insecure_ws = true;
    cfg
}

#[tokio::test]
async fn ws_relay_carries_concurrent_streams_without_corruption() {
    let (origin_addr, _) = start_test_origin().await;
    let relay_addr = free_addr().await;
    let relay_cfg = RelayConfig {
        listen_addr: relay_addr.to_string(),
        egress_policy: loopback_egress_policy(),
        ..RelayConfig::default()
    };
    serve(run_ws_relay(relay_cfg, TOKEN.to_string(), Arc::new(NoApp))).await;
    let pool = CarrierPool::start_ws(ws_pool_config(relay_addr, TOKEN)).unwrap();
    wait_for_carriers(&pool).await;

    let mut downloads = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let pool = pool.clone();
        downloads.spawn(async move {
            let mut stream = pool
                .open_stream(&origin_addr.ip().to_string(), origin_addr.port())
                .await
                .unwrap();
            stream
                .send_data(b"GET /big HTTP/1.1\r\nHost: origin\r\n\r\n")
                .await
                .unwrap();
            let mut resp = Vec::new();
            loop {
                match stream.recv().await {
                    Some(StreamEvent::Data(d)) => resp.extend_from_slice(&d),
                    Some(StreamEvent::Fin) => break resp,
                    other => panic!("stream ended early with {other:?}"),
                }
            }
        });
    }
    while let Some(resp) = downloads.join_next().await {
        let resp = resp.unwrap();
        let body = resp.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        assert_eq!(resp.len() - body, 256 * 1024);
        assert!(resp[body..]
            .iter()
            .enumerate()
            .all(|(i, &b)| b == (i % 251) as u8));
    }
}

#[tokio::test]
async fn ws_relay_never_admits_a_pool_with_the_wrong_token() {
    let relay_addr = free_addr().await;
    let relay_cfg = RelayConfig {
        listen_addr: relay_addr.to_string(),
        ..RelayConfig::default()
    };
    serve(run_ws_relay(relay_cfg, TOKEN.to_string(), Arc::new(NoApp))).await;
    let pool = CarrierPool::start_ws(ws_pool_config(relay_addr, "wrong-token")).unwrap();

    // Both carriers report a rejected connection, and neither becomes usable.
    let rejected = async {
        loop {
            let bundle = pool.diagnostic_bundle().await;
            let rejections = bundle
                .events
                .iter()
                .filter(|e| e.kind == "carrier_disconnect")
                .count();
            if rejections >= 2 {
                break bundle;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    };
    let bundle = tokio::time::timeout(Duration::from_secs(5), rejected)
        .await
        .expect("relay should reject both carriers");
    assert_eq!(bundle.metrics.live_carriers, 0);
    assert!(
        bundle.events.iter().any(|e| e.detail.contains("401")),
        "expected an HTTP 401 rejection: {:?}",
        bundle.events
    );
}
