mod common;

use common::{free_addr, http_get_raw, https_request_raw, start_test_pool, status_line};
use skymux_client::{run_client_listeners, ClientListenConfig};
use skymux_core::{CarrierPool, PoolConfig};
use skymux_proto::{
    build_client_tls_config, build_https_client_tls_config, build_https_server_tls_config,
    build_server_tls_config, generate_mtls_pki, EgressPolicy,
};
use skymux_relay::{run_relay, RelayConfig};
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[tokio::test]
async fn control_api_enforces_bearer_auth_and_scrubs_diagnostic_bundle() {
    let tmp = std::env::temp_dir().join(format!("skymux-auth-int-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    generate_mtls_pki(&tmp, &["127.0.0.1".to_string(), "localhost".to_string()]).unwrap();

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
            num_carriers: 2,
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
    pool.record_event(
        "carrier_disconnect",
        Some(1),
        "failed to connect to secret-relay.internal:8443 (10.20.30.40)",
    )
    .await;

    let pool_l = pool.clone();
    tokio::spawn(async move {
        let _ = run_client_listeners(
            pool_l,
            ClientListenConfig {
                socks_listen: socks_addr.to_string(),
                http_listen: http_addr.to_string(),
                accel_listen: None,
                control_listen: Some(ctrl_addr.to_string()),
                control_auth_token: Some("ctrl-secret-token".to_string()),
                ..ClientListenConfig::default()
            },
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(250)).await;

    // Non-sensitive endpoints stay accessible without auth.
    let health = String::from_utf8_lossy(
        &http_get_raw(
            ctrl_addr,
            "GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await,
    )
    .into_owned();
    assert!(health.starts_with("HTTP/1.1 200 OK"));

    // Sensitive endpoints reject missing or wrong Bearer token with 401.
    for path in ["/status", "/metrics", "/diagnostics/bundle"] {
        let unauth = String::from_utf8_lossy(
            &http_get_raw(
                ctrl_addr,
                &format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"),
            )
            .await,
        )
        .into_owned();
        assert!(
            unauth.starts_with("HTTP/1.1 401 Unauthorized"),
            "{path} without token should return 401, got: {unauth}"
        );

        let wrong = String::from_utf8_lossy(
            &http_get_raw(
                ctrl_addr,
                &format!(
                    "GET {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer wrong\r\nConnection: close\r\n\r\n"
                ),
            )
            .await,
        )
        .into_owned();
        assert!(
            wrong.starts_with("HTTP/1.1 401 Unauthorized"),
            "{path} with wrong token should return 401, got: {wrong}"
        );
    }

    // Valid Bearer token succeeds and returns scrubbed diagnostic events + redacted relay_addr.
    let bundle_resp = String::from_utf8_lossy(
        &http_get_raw(
            ctrl_addr,
            "GET /diagnostics/bundle HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer ctrl-secret-token\r\nConnection: close\r\n\r\n",
        )
        .await,
    )
    .into_owned();
    assert!(bundle_resp.starts_with("HTTP/1.1 200 OK"));
    assert!(!bundle_resp.contains(&relay_addr.to_string()));
    assert!(!bundle_resp.contains("secret-relay.internal"));
    assert!(!bundle_resp.contains("10.20.30.40"));
    assert!(bundle_resp.contains("<redacted-endpoint>"));
    assert!(bundle_resp.contains("<redacted-ip>"));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn control_server_requires_auth_for_public_bind_and_protects_sensitive_routes() {
    let (tmp, pool) = start_test_pool("ctrl-auth", EgressPolicy::default()).await;

    // 1) Refuses to bind non-loopback control address without control_auth_token
    let err = run_client_listeners(
        pool.clone(),
        ClientListenConfig {
            socks_listen: "127.0.0.1:0".to_string(),
            http_listen: "127.0.0.1:0".to_string(),
            accel_listen: None,
            control_listen: Some("0.0.0.0:0".to_string()),
            control_auth_token: None,
            ..ClientListenConfig::default()
        },
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("control_auth_token"),
        "expected missing control_auth_token error, got: {err}"
    );

    // 2) Refuses empty/whitespace control_auth_token
    let err_empty = run_client_listeners(
        pool.clone(),
        ClientListenConfig {
            socks_listen: "127.0.0.1:0".to_string(),
            http_listen: "127.0.0.1:0".to_string(),
            accel_listen: None,
            control_listen: Some("127.0.0.1:0".to_string()),
            control_auth_token: Some("   ".to_string()),
            ..ClientListenConfig::default()
        },
    )
    .await
    .unwrap_err();
    assert!(err_empty.to_string().contains("must not be empty"));

    // 3) Start control server with explicit Bearer token
    let socks_addr = free_addr().await;
    let http_addr = free_addr().await;
    let ctrl_addr = free_addr().await;
    let token = "test-control-secret-token-42";
    let pool_l = pool.clone();
    tokio::spawn(async move {
        let _ = run_client_listeners(
            pool_l,
            ClientListenConfig {
                socks_listen: socks_addr.to_string(),
                http_listen: http_addr.to_string(),
                accel_listen: None,
                control_listen: Some(ctrl_addr.to_string()),
                control_auth_token: Some(token.to_string()),
                ..ClientListenConfig::default()
            },
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Public routes remain accessible without auth
    for route in ["/", "/health", "/proxy.pac"] {
        let resp = http_get_raw(
            ctrl_addr,
            &format!("GET {route} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(
            status_line(&resp).starts_with("HTTP/1.1 200 OK"),
            "public route {route} failed: {}",
            status_line(&resp)
        );
    }

    // Sensitive routes reject missing or wrong Bearer token with 401
    for (method, route) in [
        ("GET", "/status"),
        ("GET", "/metrics"),
        ("GET", "/diagnostics/bundle"),
        ("POST", "/diagnostics/probe?rounds=1"),
    ] {
        let no_auth = http_get_raw(
            ctrl_addr,
            &format!("{method} {route} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(
            status_line(&no_auth).starts_with("HTTP/1.1 401 Unauthorized"),
            "expected 401 without auth for {method} {route}, got {}",
            status_line(&no_auth)
        );

        let bad_auth = http_get_raw(
            ctrl_addr,
            &format!(
                "{method} {route} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer wrong-token\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(
            status_line(&bad_auth).starts_with("HTTP/1.1 401 Unauthorized"),
            "expected 401 with wrong auth for {method} {route}, got {}",
            status_line(&bad_auth)
        );
    }

    // Valid Bearer token grants access to telemetry/diagnostics
    for route in ["/status", "/metrics", "/diagnostics/bundle"] {
        let ok = http_get_raw(
            ctrl_addr,
            &format!(
                "GET {route} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(
            status_line(&ok).starts_with("HTTP/1.1 200 OK"),
            "expected 200 with valid Bearer token for {route}, got {}",
            status_line(&ok)
        );
    }

    // GET /diagnostics/probe is rejected with 405 Method Not Allowed
    let get_probe = http_get_raw(
        ctrl_addr,
        &format!(
            "GET /diagnostics/probe HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(
        status_line(&get_probe).starts_with("HTTP/1.1 405 Method Not Allowed"),
        "expected 405 for GET /diagnostics/probe, got {}",
        status_line(&get_probe)
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn control_server_blocks_dns_rebinding_hosts_and_cross_site_csrf() {
    let (tmp, pool) = start_test_pool("ctrl-csrf", EgressPolicy::default()).await;
    let socks_addr = free_addr().await;
    let http_addr = free_addr().await;
    let ctrl_addr = free_addr().await;
    let pool_l = pool.clone();
    tokio::spawn(async move {
        let _ = run_client_listeners(
            pool_l,
            ClientListenConfig {
                socks_listen: socks_addr.to_string(),
                http_listen: http_addr.to_string(),
                accel_listen: None,
                control_listen: Some(ctrl_addr.to_string()),
                control_auth_token: None,
                ..ClientListenConfig::default()
            },
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(200)).await;

    let assert_sec_headers = |raw: &[u8], label: &str| {
        let resp = String::from_utf8_lossy(raw);
        assert!(
            resp.contains("X-Content-Type-Options: nosniff\r\n"),
            "{label}: missing nosniff"
        );
        assert!(
            resp.contains("X-Frame-Options: DENY\r\n"),
            "{label}: missing X-Frame-Options"
        );
        assert!(
            resp.contains("Referrer-Policy: no-referrer\r\n"),
            "{label}: missing Referrer-Policy"
        );
        assert!(
            resp.contains("Cache-Control: no-store\r\n"),
            "{label}: missing Cache-Control"
        );
        assert!(
            resp.contains("Content-Security-Policy: default-src 'none';"),
            "{label}: missing CSP"
        );
    };

    // 1) DNS-rebinding / untrusted Host headers are rejected on all routes
    for bad_req in [
        "GET / HTTP/1.1\r\nHost: evil.com\r\nConnection: close\r\n\r\n",
        "GET /health HTTP/1.1\r\nHost: evil.com:19840\r\nConnection: close\r\n\r\n",
        "GET /status HTTP/1.1\r\nHost: 192.168.1.99:19840\r\nConnection: close\r\n\r\n",
        "GET /status HTTP/1.1\r\nConnection: close\r\n\r\n",
        "GET /status HTTP/1.1\r\nHost: 127.0.0.1\r\nHost: evil.com\r\nConnection: close\r\n\r\n",
    ] {
        let resp = http_get_raw(ctrl_addr, bad_req).await;
        assert!(
            status_line(&resp).starts_with("HTTP/1.1 403 Forbidden"),
            "expected 403 for untrusted Host request {bad_req:?}, got {}",
            status_line(&resp)
        );
        assert_sec_headers(&resp, "untrusted host 403");
    }

    // 2) Cross-site Origin and Sec-Fetch-Site are rejected on sensitive routes
    let host_port = ctrl_addr.port();
    for bad_csrf in [
        format!(
            "GET /status HTTP/1.1\r\nHost: 127.0.0.1:{host_port}\r\nOrigin: https://evil.com\r\nConnection: close\r\n\r\n"
        ),
        format!(
            "GET /metrics HTTP/1.1\r\nHost: 127.0.0.1:{host_port}\r\nOrigin: null\r\nConnection: close\r\n\r\n"
        ),
        format!(
            "GET /diagnostics/bundle HTTP/1.1\r\nHost: 127.0.0.1:{host_port}\r\nOrigin: http://127.0.0.1:9999\r\nConnection: close\r\n\r\n"
        ),
        format!(
            "POST /diagnostics/probe?rounds=1 HTTP/1.1\r\nHost: 127.0.0.1:{host_port}\r\nSec-Fetch-Site: cross-site\r\nConnection: close\r\n\r\n"
        ),
        format!(
            "GET /status HTTP/1.1\r\nHost: 127.0.0.1:{host_port}\r\nSec-Fetch-Site: same-site\r\nConnection: close\r\n\r\n"
        ),
    ] {
        let resp = http_get_raw(ctrl_addr, &bad_csrf).await;
        assert!(
            status_line(&resp).starts_with("HTTP/1.1 403 Forbidden"),
            "expected 403 for cross-site request {bad_csrf:?}, got {}",
            status_line(&resp)
        );
        assert_sec_headers(&resp, "cross-site 403");
    }

    // 3) Same-origin request to /status succeeds with strict security headers
    let ok_resp = http_get_raw(
        ctrl_addr,
        &format!(
            "GET /status HTTP/1.1\r\nHost: 127.0.0.1:{host_port}\r\nOrigin: http://127.0.0.1:{host_port}\r\nSec-Fetch-Site: same-origin\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(
        status_line(&ok_resp).starts_with("HTTP/1.1 200 OK"),
        "expected 200 for same-origin /status, got {}",
        status_line(&ok_resp)
    );
    assert_sec_headers(&ok_resp, "same-origin /status 200");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn control_server_enforces_rate_limit_connection_cap_and_total_header_deadline() {
    let (tmp, pool) = start_test_pool("ctrl-flood", EgressPolicy::default()).await;
    let socks_addr = free_addr().await;
    let http_addr = free_addr().await;
    let ctrl_addr = free_addr().await;
    let pool_l = pool.clone();
    tokio::spawn(async move {
        let _ = run_client_listeners(
            pool_l,
            ClientListenConfig {
                socks_listen: socks_addr.to_string(),
                http_listen: http_addr.to_string(),
                accel_listen: None,
                control_listen: Some(ctrl_addr.to_string()),
                control_auth_token: Some("direct-secret-token".to_string()),
                control_max_concurrent_connections: 2,
                control_rate_limit_max_requests: 3,
                control_rate_limit_window: Duration::from_secs(10),
                control_header_timeout: Duration::from_millis(250),
                ..ClientListenConfig::default()
            },
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(200)).await;

    let assert_sec_headers = |raw: &[u8], label: &str| {
        let resp = String::from_utf8_lossy(raw);
        assert!(
            resp.contains("X-Content-Type-Options: nosniff\r\n"),
            "{label}: missing nosniff"
        );
        assert!(
            resp.contains("X-Frame-Options: DENY\r\n"),
            "{label}: missing X-Frame-Options"
        );
        assert!(
            resp.contains("Referrer-Policy: no-referrer\r\n"),
            "{label}: missing Referrer-Policy"
        );
        assert!(
            resp.contains("Cache-Control: no-store\r\n"),
            "{label}: missing Cache-Control"
        );
        assert!(
            resp.contains("Content-Security-Policy: default-src 'none';"),
            "{label}: missing CSP"
        );
    };

    // 1) Trickling headers (Slowloris) must hit the single total header deadline,
    //    NOT reset a per-read timeout on every trickled byte.
    let trickle_start = Instant::now();
    let mut slow_client = TcpStream::connect(ctrl_addr).await.unwrap();
    let partial = b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Slow: ";
    let mut disconnected = false;
    for &b in partial {
        if slow_client.write_all(&[b]).await.is_err() {
            disconnected = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
        if trickle_start.elapsed() > Duration::from_millis(900) {
            break;
        }
    }
    if !disconnected {
        let mut drain = [0u8; 64];
        let rd = tokio::time::timeout(Duration::from_millis(400), slow_client.read(&mut drain))
            .await
            .expect("trickling client should be closed promptly by total header deadline");
        assert!(
            matches!(rd, Ok(0) | Err(_)),
            "expected server to close trickling connection, got {rd:?}"
        );
    }
    assert!(
        trickle_start.elapsed() < Duration::from_millis(1200),
        "trickling header connection stayed open too long: {:?}",
        trickle_start.elapsed()
    );
    drop(slow_client);
    tokio::time::sleep(Duration::from_millis(50)).await;

    // 2) Concurrent connection cap rejects excess connections with 503 and recovers cleanly
    let hold1 = TcpStream::connect(ctrl_addr).await.unwrap();
    let hold2 = TcpStream::connect(ctrl_addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let overflow = http_get_raw(
        ctrl_addr,
        "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(
        status_line(&overflow).starts_with("HTTP/1.1 503 Service Unavailable"),
        "3rd concurrent control connection must return 503, got {}",
        status_line(&overflow)
    );
    assert_sec_headers(&overflow, "direct control conn-cap 503");

    drop(hold1);
    drop(hold2);
    tokio::time::sleep(Duration::from_millis(50)).await;

    // 3) Unauthenticated per-IP flood is throttled with 429 + Retry-After + strict headers
    for i in 0..3 {
        let resp = http_get_raw(
            ctrl_addr,
            "GET /status HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(
            status_line(&resp).starts_with("HTTP/1.1 401 Unauthorized"),
            "unauthenticated request #{i} should reach 401 before limit, got {}",
            status_line(&resp)
        );
    }

    let throttled = http_get_raw(
        ctrl_addr,
        "GET /status HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(
        status_line(&throttled).starts_with("HTTP/1.1 429 Too Many Requests"),
        "4th unauthenticated control flood request must return 429, got {}",
        status_line(&throttled)
    );
    assert!(String::from_utf8_lossy(&throttled).contains("Retry-After: "));
    assert_sec_headers(&throttled, "direct control rate-limit 429");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn control_server_https_tls_protects_authenticated_endpoints_and_requires_tls_on_non_loopback(
) {
    let (tmp, pool) = start_test_pool("ctrl-tls", EgressPolicy::default()).await;
    let token = "wifi-cabin-hub-secret-token";

    // 1) Refuses non-loopback control bind with token but without TLS unless allow_insecure_control_http is set
    let err = run_client_listeners(
        pool.clone(),
        ClientListenConfig {
            socks_listen: "127.0.0.1:0".to_string(),
            http_listen: "127.0.0.1:0".to_string(),
            accel_listen: None,
            control_listen: Some("0.0.0.0:0".to_string()),
            control_auth_token: Some(token.to_string()),
            control_tls: None,
            allow_insecure_control_http: false,
            ..ClientListenConfig::default()
        },
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("control_tls"),
        "expected missing control_tls error for non-loopback bind, got: {err}"
    );

    // 2) Start non-loopback control listener with TLS + Bearer token
    let ctrl_srv_tls =
        build_https_server_tls_config(&tmp.join("relay.crt"), &tmp.join("relay.key")).unwrap();
    let ctrl_cli_tls = build_https_client_tls_config(&tmp.join("ca.crt")).unwrap();
    let socks_addr = free_addr().await;
    let http_addr = free_addr().await;
    let ctrl_port = free_addr().await.port();
    let ctrl_bind = format!("0.0.0.0:{ctrl_port}");
    let ctrl_connect: SocketAddr = format!("127.0.0.1:{ctrl_port}").parse().unwrap();

    pool.record_event(
        "carrier_disconnect",
        Some(2),
        "failed to connect to cabin-relay.internal:8444 (192.168.10.20)",
    )
    .await;

    let pool_l = pool.clone();
    tokio::spawn(async move {
        let _ = run_client_listeners(
            pool_l,
            ClientListenConfig {
                socks_listen: socks_addr.to_string(),
                http_listen: http_addr.to_string(),
                accel_listen: None,
                control_listen: Some(ctrl_bind),
                control_auth_token: Some(token.to_string()),
                control_tls: Some(ctrl_srv_tls),
                allow_insecure_control_http: false,
                ..ClientListenConfig::default()
            },
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(250)).await;

    // 3) Plaintext HTTP request to TLS control listener must NOT yield a valid HTTP response
    let plain_resp = http_get_raw(
        ctrl_connect,
        "GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(
        !String::from_utf8_lossy(&plain_resp).starts_with("HTTP/1.1 "),
        "plaintext HTTP must not be served on a TLS control listener"
    );

    // 4) Public route /health works over HTTPS without auth
    let health = https_request_raw(
        ctrl_connect,
        ctrl_cli_tls.clone(),
        "localhost",
        "GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(
        status_line(&health).starts_with("HTTP/1.1 200 OK"),
        "expected HTTPS /health 200 OK, got {}",
        status_line(&health)
    );

    // 5) Authenticated control endpoints reject missing or wrong Bearer token over HTTPS
    for (method, route) in [
        ("GET", "/status"),
        ("GET", "/metrics"),
        ("GET", "/diagnostics/bundle"),
        ("POST", "/diagnostics/probe?rounds=1"),
    ] {
        let unauth = https_request_raw(
            ctrl_connect,
            ctrl_cli_tls.clone(),
            "localhost",
            &format!("{method} {route} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(
            status_line(&unauth).starts_with("HTTP/1.1 401 Unauthorized"),
            "expected HTTPS 401 without token for {method} {route}, got {}",
            status_line(&unauth)
        );

        let wrong = https_request_raw(
            ctrl_connect,
            ctrl_cli_tls.clone(),
            "localhost",
            &format!(
                "{method} {route} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer wrong-token\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(
            status_line(&wrong).starts_with("HTTP/1.1 401 Unauthorized"),
            "expected HTTPS 401 with wrong token for {method} {route}, got {}",
            status_line(&wrong)
        );
    }

    // 6) Valid Bearer token over HTTPS succeeds for /status, /metrics, and /diagnostics/bundle
    for route in ["/status", "/metrics", "/diagnostics/bundle"] {
        let resp = https_request_raw(
            ctrl_connect,
            ctrl_cli_tls.clone(),
            "localhost",
            &format!(
                "GET {route} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        let text = String::from_utf8_lossy(&resp);
        assert!(
            status_line(&resp).starts_with("HTTP/1.1 200 OK"),
            "expected HTTPS 200 OK for {route}, got {}",
            status_line(&resp)
        );
        if route == "/diagnostics/bundle" {
            assert!(!text.contains("cabin-relay.internal"));
            assert!(!text.contains("192.168.10.20"));
            assert!(text.contains("<redacted-endpoint>"));
            assert!(text.contains("<redacted-ip>"));
        }
    }

    let _ = std::fs::remove_dir_all(&tmp);
}
