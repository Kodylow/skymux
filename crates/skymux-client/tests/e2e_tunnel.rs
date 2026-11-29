mod common;

use common::{free_addr, http_get_raw, start_test_origin};
use skymux_client::{run_client_listeners, ClientListenConfig};
use skymux_core::{CarrierPool, PoolConfig};
use skymux_proto::{
    build_client_tls_config, build_server_tls_config, generate_mtls_pki, EgressPolicy,
};
use skymux_relay::{run_relay, RelayConfig};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

#[tokio::test]
async fn full_rust_e2e_fifo_zstd_cache_and_pac() {
    let tmp = std::env::temp_dir().join(format!("skymux-int-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    generate_mtls_pki(&tmp, &["127.0.0.1".to_string(), "localhost".to_string()]).unwrap();

    let (origin_addr, origin_hits) = start_test_origin().await;
    let relay_addr = free_addr().await;
    let socks_addr = free_addr().await;
    let http_addr = free_addr().await;
    let accel_addr = free_addr().await;
    let ctrl_addr = free_addr().await;

    let srv_tls = build_server_tls_config(
        &tmp.join("ca.crt"),
        &tmp.join("relay.crt"),
        &tmp.join("relay.key"),
    )
    .unwrap();
    let relay_cfg = RelayConfig {
        listen_addr: relay_addr.to_string(),
        egress_policy: EgressPolicy {
            allow_loopback: true,
            allow_private: false,
            allowed_ports: None,
        },
        mss: Some(1280),
        dns_cache_ttl_secs: 60,
        priority_scheduling: true,
        max_streams_per_carrier: 256,
        edge_ca_cert: None,
        zero_knowledge: false,
        ..RelayConfig::default()
    };
    tokio::spawn(async move {
        let _ = run_relay(relay_cfg, srv_tls).await;
    });
    tokio::time::sleep(Duration::from_millis(120)).await;

    let cli_tls = build_client_tls_config(
        &tmp.join("ca.crt"),
        &tmp.join("client.crt"),
        &tmp.join("client.key"),
    )
    .unwrap();
    let pool = CarrierPool::start(
        PoolConfig {
            relay_addr: relay_addr.to_string(),
            server_name: "localhost".to_string(),
            num_carriers: 4,
            optimistic_open: true,
            priority_scheduling: true,
            blackhole_watchdog: true,
            mss: Some(1280),
            auth_token: None,
            allow_insecure_ws: false,
            relay_spki_pin_sha256: None,
        },
        cli_tls,
    )
    .unwrap();
    let pool_l = pool.clone();
    tokio::spawn(async move {
        let _ = run_client_listeners(
            pool_l,
            ClientListenConfig {
                socks_listen: socks_addr.to_string(),
                http_listen: http_addr.to_string(),
                accel_listen: Some(accel_addr.to_string()),
                control_listen: Some(ctrl_addr.to_string()),
                ..ClientListenConfig::default()
            },
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(350)).await;

    // 1) 256 KiB HTTP proxy stream byte-for-byte FIFO integrity under priority scheduling
    let req_big = format!(
        "GET http://{origin_addr}/big HTTP/1.1\r\nHost: {origin_addr}\r\nConnection: close\r\n\r\n"
    );
    let resp_big = http_get_raw(http_addr, &req_big).await;
    let sep = resp_big.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let body_big = &resp_big[sep + 4..];
    assert_eq!(
        body_big.len(),
        256 * 1024,
        "256 KiB payload must not truncate"
    );
    for (i, &b) in body_big.iter().enumerate() {
        assert_eq!(b, (i % 251) as u8, "FIFO byte mismatch at offset {i}");
    }

    // 2) 1-RTT Zstd Edge Gateway + RFC Cache-Control: max-age=60 hit
    let cache_url = format!("http://{origin_addr}/cacheable");
    let req_edge = format!(
        "GET /fetch?url={cache_url} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    );
    let r1 = http_get_raw(accel_addr, &req_edge).await;
    assert!(String::from_utf8_lossy(&r1).contains("\"flight\":\"SKYMUX\""));
    let hits_after_miss = origin_hits.load(Ordering::Relaxed);

    let t0 = Instant::now();
    let r2 = http_get_raw(accel_addr, &req_edge).await;
    let hit_ms = t0.elapsed().as_millis();
    assert_eq!(r1, r2, "cached response must match verbatim");
    assert_eq!(
        origin_hits.load(Ordering::Relaxed),
        hits_after_miss,
        "fresh cache hit must not touch origin"
    );
    assert!(
        hit_ms < 50,
        "local cache hit should be <50ms, was {hit_ms}ms"
    );

    let metrics = pool.metrics().await;
    assert!(
        metrics.edge_cache_hits >= 1,
        "expected edge_cache_hits >= 1"
    );
    assert!(
        metrics.zstd_wire_bytes < metrics.zstd_raw_bytes / 10,
        "expected >10x Zstd compression on repetitive JSON, got {} -> {}",
        metrics.zstd_raw_bytes,
        metrics.zstd_wire_bytes
    );

    // 3) Cache-Control: no-store must NEVER be cached
    let ns_url = format!("http://{origin_addr}/nostore");
    let req_ns =
        format!("GET /fetch?url={ns_url} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    let ns1 = http_get_raw(accel_addr, &req_ns).await;
    let ns2 = http_get_raw(accel_addr, &req_ns).await;
    assert_ne!(ns1, ns2, "no-store response must never be cached");

    // 4) Universal /proxy.pac auto-bypasses airline captive portals & points to HTTP proxy port
    let pac_resp = http_get_raw(
        ctrl_addr,
        "GET /proxy.pac HTTP/1.1\r\nHost: 192.168.1.42:19840\r\nConnection: close\r\n\r\n",
    )
    .await;
    let pac_str = String::from_utf8_lossy(&pac_resp);
    assert!(pac_str.contains("FindProxyForURL"));
    assert!(pac_str.contains("captive.apple.com"));
    assert!(pac_str.contains("*.gogoinflight.com"));
    assert!(pac_str.contains(&format!("PROXY 192.168.1.42:{}", http_addr.port())));

    // 5) Normal local loopback Flight Deck routes still work without a token
    for route in ["/", "/health", "/status", "/diagnostics/bundle"] {
        let resp = http_get_raw(
            ctrl_addr,
            &format!("GET {route} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"),
        )
        .await;
        let text = String::from_utf8_lossy(&resp);
        assert!(
            text.starts_with("HTTP/1.1 200 OK"),
            "expected local loopback {route} to return 200 OK, got: {}",
            text.lines().next().unwrap_or("")
        );
    }

    let _ = std::fs::remove_dir_all(&tmp);
}
