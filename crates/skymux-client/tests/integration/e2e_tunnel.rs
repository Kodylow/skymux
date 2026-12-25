use crate::common::{
    free_addr, http_get_raw, serve, start_engine, start_test_origin, wait_for_carriers,
};
use skymux_client::ClientListenConfig;
use skymux_core::{CarrierPool, PoolConfig};
use skymux_net::{
    build_client_tls_config, build_server_tls_config, generate_mtls_pki, EgressPolicy,
};
use skymux_relay::{run_relay, RelayConfig};

#[tokio::test]
async fn downloads_stay_whole_and_the_local_pages_answer() {
    let tmp = std::env::temp_dir().join(format!("skymux-int-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    generate_mtls_pki(&tmp, &["127.0.0.1".to_string(), "localhost".to_string()]).unwrap();

    let (origin_addr, _) = start_test_origin().await;
    let relay_addr = free_addr().await;
    let socks_addr = free_addr().await;
    let http_addr = free_addr().await;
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
        dns_cache_ttl_secs: 60,
        priority_scheduling: true,
        max_streams_per_carrier: 256,
        zero_knowledge: false,
        ..RelayConfig::default()
    };
    serve(run_relay(relay_cfg, srv_tls)).await;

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
            auth_token: None,
            allow_insecure_ws: false,
            relay_spki_pin_sha256: None,
            relay_ports: Vec::new(),
            sister_of: None,
            relay_addr_file: None,
        },
        cli_tls,
    )
    .unwrap();
    wait_for_carriers(&pool).await;
    start_engine(
        pool.clone(),
        ClientListenConfig {
            socks_listen: socks_addr.to_string(),
            http_listen: http_addr.to_string(),
            control_listen: Some(ctrl_addr.to_string()),
            ..ClientListenConfig::default()
        },
    )
    .await;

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

    // 2) Universal /proxy.pac auto-bypasses airline captive portals & points to HTTP proxy port
    let pac_resp = http_get_raw(
        ctrl_addr,
        "GET /proxy.pac HTTP/1.1\r\nHost: localhost:19840\r\nConnection: close\r\n\r\n",
    )
    .await;
    let pac_str = String::from_utf8_lossy(&pac_resp);
    assert!(pac_str.contains("FindProxyForURL"));
    assert!(pac_str.contains("captive.apple.com"));
    assert!(pac_str.contains("gogoinflight.com"));
    assert!(pac_str.contains(&format!("PROXY localhost:{}", http_addr.port())));

    // 3) The other routes answer too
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
