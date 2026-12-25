use crate::common::{free_addr, http_get_raw, start_engine, start_test_pool, status_line};
use skymux_client::{ClientListenConfig, Engine};
use skymux_net::EgressPolicy;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[tokio::test]
async fn control_server_blocks_dns_rebinding_hosts_and_cross_site_csrf() {
    let (tmp, pool) = start_test_pool("ctrl-csrf", EgressPolicy::default()).await;
    let socks_addr = free_addr().await;
    let http_addr = free_addr().await;
    let ctrl_addr = free_addr().await;
    start_engine(
        pool.clone(),
        ClientListenConfig {
            socks_listen: socks_addr.to_string(),
            http_listen: http_addr.to_string(),
            accel_listen: None,
            control_listen: Some(ctrl_addr.to_string()),
            ..ClientListenConfig::default()
        },
    )
    .await;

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
            "POST /status HTTP/1.1\r\nHost: 127.0.0.1:{host_port}\r\nSec-Fetch-Site: cross-site\r\nConnection: close\r\n\r\n"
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
    start_engine(
        pool.clone(),
        ClientListenConfig {
            socks_listen: socks_addr.to_string(),
            http_listen: http_addr.to_string(),
            accel_listen: None,
            control_listen: Some(ctrl_addr.to_string()),
            control_header_timeout: Duration::from_millis(100),
            ..ClientListenConfig::default()
        },
    )
    .await;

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
        tokio::time::sleep(Duration::from_millis(20)).await;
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

    // The remaining checks hold idle connections open, so they use a second server whose header
    // deadline cannot expire in the middle of them.
    let ctrl_addr = free_addr().await;
    start_engine(
        pool.clone(),
        ClientListenConfig {
            socks_listen: free_addr().await.to_string(),
            http_listen: free_addr().await.to_string(),
            accel_listen: None,
            control_listen: Some(ctrl_addr.to_string()),
            control_max_concurrent_connections: 2,
            control_rate_limit_max_requests: 3,
            control_rate_limit_window: Duration::from_secs(60),
            control_header_timeout: Duration::from_secs(30),
            ..ClientListenConfig::default()
        },
    )
    .await;

    // 2) Concurrent connection cap rejects excess connections with 503 and recovers cleanly.
    //    Connections are accepted in the order they were made, so no wait is needed.
    let hold1 = TcpStream::connect(ctrl_addr).await.unwrap();
    let hold2 = TcpStream::connect(ctrl_addr).await.unwrap();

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

    // 3) A flood from one address is throttled with 429 + Retry-After + strict headers
    let status_req = "GET /status HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n";
    let recover_deadline = Instant::now() + Duration::from_secs(3);
    for i in 0..3 {
        // Requests turned away by the connection cap never reach the rate limiter, so retrying
        // until the held connections are released does not use up the limit.
        let resp = loop {
            let resp = http_get_raw(ctrl_addr, status_req).await;
            if !status_line(&resp).starts_with("HTTP/1.1 503") || Instant::now() > recover_deadline
            {
                break resp;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        };
        assert!(
            status_line(&resp).starts_with("HTTP/1.1 200 OK"),
            "request #{i} should be answered before the limit, got {}",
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
        "the 4th request must return 429, got {}",
        status_line(&throttled)
    );
    assert!(String::from_utf8_lossy(&throttled).contains("Retry-After: "));
    assert_sec_headers(&throttled, "direct control rate-limit 429");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn nothing_listens_where_other_devices_reach_it() {
    let (tmp, pool) = start_test_pool("only-here", EgressPolicy::default()).await;
    let closed = || ClientListenConfig {
        socks_listen: "127.0.0.1:0".to_string(),
        http_listen: "127.0.0.1:0".to_string(),
        accel_listen: None,
        control_listen: None,
        ..ClientListenConfig::default()
    };
    let open = || "0.0.0.0:0".to_string();
    let configs = [
        ClientListenConfig {
            socks_listen: open(),
            ..closed()
        },
        ClientListenConfig {
            http_listen: open(),
            ..closed()
        },
        ClientListenConfig {
            http_listen: "[::]:0".to_string(),
            ..closed()
        },
        ClientListenConfig {
            accel_listen: Some(open()),
            ..closed()
        },
        ClientListenConfig {
            control_listen: Some(open()),
            ..closed()
        },
    ];
    for config in configs {
        let refused = Engine::start(pool.clone(), config).await.err().unwrap();
        assert!(
            refused.to_string().contains("open to other devices"),
            "{refused}"
        );
    }
    assert!(Engine::start(pool, closed()).await.is_ok());
    let _ = std::fs::remove_dir_all(&tmp);
}
