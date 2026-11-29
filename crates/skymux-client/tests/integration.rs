use skymux_client::{
    probe_http_via_edge_pinned, probe_http_via_socks_with_policy, run_client_listeners,
    validate_egress_addrs, ClientListenConfig, ParsedProbeUrl, ProbeError, ProxyAuth,
};
use skymux_core::{CarrierPool, PoolConfig};
use skymux_proto::{
    build_client_tls_config, build_https_client_tls_config, build_https_server_tls_config,
    build_server_tls_config, generate_mtls_pki, parse_server_name, EgressPolicy,
};
use skymux_relay::{run_relay, RelayConfig};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

async fn free_addr() -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    l.local_addr().unwrap()
}

/// Start a tiny in-process HTTP/1.1 origin server with:
/// - /big       -> 256 KiB deterministic byte stream (verifies priority FIFO integrity)
/// - /cacheable -> 32 KiB repetitive JSON with `Cache-Control: public, max-age=60`
/// - /nostore   -> JSON with `Cache-Control: no-store`
async fn start_test_origin() -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = hits.clone();

    tokio::spawn(async move {
        let big_body: Vec<u8> = (0..(256 * 1024)).map(|i| (i % 251) as u8).collect();
        let cache_body =
            "{\"flight\":\"SKYMUX\",\"status\":\"fast\",\"items\":[1,2,3,4,5]}\n".repeat(600);
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            let big = big_body.clone();
            let cb = cache_body.clone();
            let h = hits_bg.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let Ok(n) = s.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                h.fetch_add(1, Ordering::Relaxed);
                match path {
                    "/big" => {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            big.len()
                        );
                        let _ = s.write_all(hdr.as_bytes()).await;
                        let _ = s.write_all(&big).await;
                    }
                    "/cacheable" => {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nCache-Control: public, max-age=60\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            cb.len()
                        );
                        let _ = s.write_all(hdr.as_bytes()).await;
                        let _ = s.write_all(cb.as_bytes()).await;
                    }
                    _ => {
                        let body = format!("{{\"hit\":{}}}", h.load(Ordering::Relaxed));
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = s.write_all(hdr.as_bytes()).await;
                    }
                }
                let _ = s.shutdown().await;
            });
        }
    });
    (addr, hits)
}

async fn http_get_raw(addr: SocketAddr, req_raw: &str) -> Vec<u8> {
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut s = loop {
        match TcpStream::connect(addr).await {
            Ok(stream) => break stream,
            Err(e) if Instant::now() < deadline => {
                let _ = e;
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(e) => panic!("failed to connect to {addr}: {e}"),
        }
    };
    s.write_all(req_raw.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    out
}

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

fn percent_encode_url(url: &str) -> String {
    let mut out = String::with_capacity(url.len() * 2);
    for b in url.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn status_line(resp: &[u8]) -> String {
    String::from_utf8_lossy(resp)
        .lines()
        .next()
        .unwrap_or("")
        .to_string()
}

async fn start_test_pool(
    tag: &str,
    relay_egress: EgressPolicy,
) -> (std::path::PathBuf, Arc<CarrierPool>) {
    let tmp = std::env::temp_dir().join(format!("skymux-int-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    generate_mtls_pki(&tmp, &["127.0.0.1".to_string(), "localhost".to_string()]).unwrap();

    let relay_addr = free_addr().await;
    let srv_tls = build_server_tls_config(
        &tmp.join("ca.crt"),
        &tmp.join("relay.crt"),
        &tmp.join("relay.key"),
    )
    .unwrap();
    let relay_cfg = RelayConfig {
        listen_addr: relay_addr.to_string(),
        egress_policy: relay_egress,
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
    tokio::time::sleep(Duration::from_millis(100)).await;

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
    (tmp, pool)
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
async fn diagnostics_probe_rejects_ssrf_targets_and_excessive_rounds() {
    let (tmp, pool) = start_test_pool("probe-ssrf", EgressPolicy::default()).await;
    let (origin_addr, origin_hits) = start_test_origin().await;

    let socks_addr = free_addr().await;
    let http_addr = free_addr().await;
    let accel_addr = free_addr().await;
    let ctrl_addr = free_addr().await;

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
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Blocked destinations: loopback, cloud metadata, private IPv4/IPv6, CGNAT, IPv4-mapped IPv6
    let blocked_targets = vec![
        format!("http://{origin_addr}/nostore"),
        format!("http://localhost:{}/nostore", origin_addr.port()),
        "http://127.0.0.1:80/".to_string(),
        "http://[::1]:80/".to_string(),
        "http://[::ffff:127.0.0.1]:80/".to_string(),
        "http://169.254.169.254/latest/meta-data/".to_string(),
        "http://[::ffff:169.254.169.254]/latest/meta-data/".to_string(),
        "http://[fd00:ec2::254]/latest/meta-data/".to_string(),
        "http://100.100.100.200/latest/meta-data/".to_string(),
        "http://10.0.0.1/admin".to_string(),
        "http://172.16.0.1/admin".to_string(),
        "http://192.168.1.1/admin".to_string(),
        "http://100.64.0.1/admin".to_string(),
        "http://[fc00::1]/admin".to_string(),
        "http://[fd12:3456::1]/admin".to_string(),
        "http://[fe80::1]/admin".to_string(),
        "http://[::ffff:10.0.0.1]/admin".to_string(),
    ];

    for target in blocked_targets {
        let enc = percent_encode_url(&target);
        let resp = http_get_raw(
            ctrl_addr,
            &format!(
                "POST /diagnostics/probe?rounds=1&url={enc} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(
            status_line(&resp).starts_with("HTTP/1.1 403 Forbidden"),
            "expected 403 Forbidden for {target}, got {}",
            status_line(&resp)
        );
    }

    // Confirm local origin was NEVER contacted by direct, SOCKS5, or Edge probes
    assert_eq!(
        origin_hits.load(Ordering::Relaxed),
        0,
        "blocked loopback probe must never hit local origin"
    );

    // Excessive or malformed rounds must be rejected with 400 Bad Request
    for bad_q in ["rounds=0", "rounds=6", "rounds=100", "rounds=abc"] {
        let resp = http_get_raw(
            ctrl_addr,
            &format!(
                "POST /diagnostics/probe?{bad_q} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(
            status_line(&resp).starts_with("HTTP/1.1 400 Bad Request"),
            "expected 400 Bad Request for {bad_q}, got {}",
            status_line(&resp)
        );
    }

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn diagnostics_probe_blocks_ssrf_redirects_and_bounds_concurrency() {
    let loopback_only_policy = EgressPolicy {
        allow_loopback: true,
        allow_private: false,
        allowed_ports: None,
    };
    let (tmp, pool) = start_test_pool("probe-redir", loopback_only_policy.clone()).await;

    // Spin up a local test server with redirect traps and a slow endpoint
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trap_addr = listener.local_addr().unwrap();
    let socks_trap_hits = Arc::new(AtomicUsize::new(0));
    let edge_trap_hits = Arc::new(AtomicUsize::new(0));
    let socks_trap_bg = socks_trap_hits.clone();
    let edge_trap_bg = edge_trap_hits.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            let socks_hits = socks_trap_bg.clone();
            let edge_hits = edge_trap_bg.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let Ok(n) = s.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let resp = match path {
                    "/redir-metadata" => {
                        "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    }
                    "/redir-private-v4" => {
                        "HTTP/1.1 302 Found\r\nLocation: http://10.0.0.1/secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    }
                    "/redir-private-v6" => {
                        "HTTP/1.1 302 Found\r\nLocation: http://[fd00::1]/secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    }
                    "/redir-on-socks" => {
                        // 1st hit (direct) returns 200 OK; 2nd hit (tunneled SOCKS5) redirects to cloud metadata
                        if socks_hits.fetch_add(1, Ordering::Relaxed) == 0 {
                            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                        } else {
                            "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        }
                    }
                    "/redir-on-edge" => {
                        // 1st (direct) and 2nd (SOCKS5) return 200 OK; 3rd (tunneled 1-RTT Edge) redirects to private IPv6
                        if edge_hits.fetch_add(1, Ordering::Relaxed) < 2 {
                            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                        } else {
                            "HTTP/1.1 302 Found\r\nLocation: http://[fd00::1]/secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        }
                    }
                    "/redir-loop" => {
                        "HTTP/1.1 302 Found\r\nLocation: /redir-loop\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    }
                    "/redir-ok" => {
                        "HTTP/1.1 302 Found\r\nLocation: /ok\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    }
                    "/slow" => {
                        tokio::time::sleep(Duration::from_millis(350)).await;
                        "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nslow"
                    }
                    _ => "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                };
                let _ = s.write_all(resp.as_bytes()).await;
                let _ = s.shutdown().await;
            });
        }
    });

    let socks_addr = free_addr().await;
    let http_addr = free_addr().await;
    let accel_addr = free_addr().await;
    let ctrl_addr = free_addr().await;

    let pool_l = pool.clone();
    tokio::spawn(async move {
        let _ = run_client_listeners(
            pool_l,
            ClientListenConfig {
                socks_listen: socks_addr.to_string(),
                http_listen: http_addr.to_string(),
                accel_listen: Some(accel_addr.to_string()),
                control_listen: Some(ctrl_addr.to_string()),
                probe_egress_policy: loopback_only_policy,
                max_concurrent_probes: 1,
                ..ClientListenConfig::default()
            },
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(250)).await;

    // 1) Redirects to metadata, private IPv4, private IPv6 (direct & tunneled), and redirect loops are rejected with 403
    for path in [
        "/redir-metadata",
        "/redir-private-v4",
        "/redir-private-v6",
        "/redir-on-socks",
        "/redir-on-edge",
        "/redir-loop",
    ] {
        let enc = percent_encode_url(&format!("http://{trap_addr}{path}"));
        let resp = http_get_raw(
            ctrl_addr,
            &format!(
                "POST /diagnostics/probe?rounds=1&url={enc} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(
            status_line(&resp).starts_with("HTTP/1.1 403 Forbidden"),
            "expected 403 Forbidden for redirect {path}, got {}",
            status_line(&resp)
        );
    }

    // 2) Legitimate relative redirect to an allowed target succeeds across direct, SOCKS5, and Edge
    let ok_enc = percent_encode_url(&format!("http://{trap_addr}/redir-ok"));
    let ok_resp = http_get_raw(
        ctrl_addr,
        &format!(
            "POST /diagnostics/probe?rounds=1&url={ok_enc} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(
        status_line(&ok_resp).starts_with("HTTP/1.1 200 OK"),
        "expected 200 OK for allowed relative redirect, got {}",
        status_line(&ok_resp)
    );

    // 3) Concurrent probe exceeding max_concurrent_probes=1 is rejected with 429 Too Many Requests
    let slow_enc = percent_encode_url(&format!("http://{trap_addr}/slow"));
    let req = format!(
        "POST /diagnostics/probe?rounds=1&url={slow_enc} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    );
    let r1 = tokio::spawn({
        let req = req.clone();
        async move { http_get_raw(ctrl_addr, &req).await }
    });
    tokio::time::sleep(Duration::from_millis(60)).await;
    let r2 = http_get_raw(ctrl_addr, &req).await;
    let r1 = r1.await.unwrap();

    assert!(
        status_line(&r1).starts_with("HTTP/1.1 200 OK"),
        "first probe should succeed, got {}",
        status_line(&r1)
    );
    assert!(
        status_line(&r2).starts_with("HTTP/1.1 429 Too Many Requests"),
        "second concurrent probe must be rejected with 429, got {}",
        status_line(&r2)
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn edge_probe_pins_validated_ip_preserves_host_and_respects_relay_policy() {
    let loopback_policy = EgressPolicy {
        allow_loopback: true,
        allow_private: false,
        allowed_ports: None,
    };

    // Local origin that records the exact Host header and ensures internal headers are stripped
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = listener.local_addr().unwrap();
    let captured_host = Arc::new(tokio::sync::Mutex::new(String::new()));
    let leaked_internal_hdr = Arc::new(AtomicUsize::new(0));
    let hits = Arc::new(AtomicUsize::new(0));
    let cap_bg = captured_host.clone();
    let leak_bg = leaked_internal_hdr.clone();
    let hits_bg = hits.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            let cap = cap_bg.clone();
            let leak = leak_bg.clone();
            let h = hits_bg.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let Ok(n) = s.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                h.fetch_add(1, Ordering::Relaxed);
                let req = String::from_utf8_lossy(&buf[..n]);
                for line in req.lines() {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("host") {
                            *cap.lock().await = v.trim().to_string();
                        } else if k.trim().eq_ignore_ascii_case("x-skymux-origin-host") {
                            leak.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                let _ = s
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
                let _ = s.shutdown().await;
            });
        }
    });

    // 1) Loopback-enabled relay: Edge connects to pinned IP without re-resolving unresolvable hostname,
    //    while preserving the original logical Host header.
    let (tmp_ok, pool_ok) = start_test_pool("edge-pin-ok", loopback_policy).await;
    let socks_ok = free_addr().await;
    let http_ok = free_addr().await;
    let accel_ok = free_addr().await;
    tokio::spawn(async move {
        let _ = run_client_listeners(
            pool_ok,
            ClientListenConfig {
                socks_listen: socks_ok.to_string(),
                http_listen: http_ok.to_string(),
                accel_listen: Some(accel_ok.to_string()),
                control_listen: None,
                ..ClientListenConfig::default()
            },
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(200)).await;

    let parsed_divergent = ParsedProbeUrl {
        host: "client-only-dns.invalid".to_string(),
        port: origin_addr.port(),
        path: "/host-check".to_string(),
    };
    let (bytes, status, _) = probe_http_via_edge_pinned(
        &accel_ok.to_string(),
        origin_addr,
        &parsed_divergent,
        Instant::now() + Duration::from_secs(5),
    )
    .await
    .expect("edge pinned probe must connect to validated IP without relay DNS re-resolution");
    assert_eq!(status, Some(200));
    assert!(bytes > 0);
    assert_eq!(
        *captured_host.lock().await,
        format!("client-only-dns.invalid:{}", origin_addr.port()),
        "origin must receive preserved Host header"
    );
    assert_eq!(
        leaked_internal_hdr.load(Ordering::Relaxed),
        0,
        "internal X-SkyMux-Origin-Host header must not be forwarded to origin"
    );

    // 2) Strict relay (default-deny loopback): relay policy still rejects the pinned loopback IP
    //    as an additional restriction, and the origin receives no new hit.
    let hits_before_strict = hits.load(Ordering::Relaxed);
    let (tmp_strict, pool_strict) =
        start_test_pool("edge-pin-strict", EgressPolicy::default()).await;
    let socks_strict = free_addr().await;
    let http_strict = free_addr().await;
    let accel_strict = free_addr().await;
    tokio::spawn(async move {
        let _ = run_client_listeners(
            pool_strict,
            ClientListenConfig {
                socks_listen: socks_strict.to_string(),
                http_listen: http_strict.to_string(),
                accel_listen: Some(accel_strict.to_string()),
                control_listen: None,
                ..ClientListenConfig::default()
            },
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(200)).await;

    let strict_res = probe_http_via_edge_pinned(
        &accel_strict.to_string(),
        origin_addr,
        &parsed_divergent,
        Instant::now() + Duration::from_secs(5),
    )
    .await;
    assert!(
        matches!(strict_res, Err(ProbeError::Blocked(_))),
        "strict relay must still block pinned loopback IP, got {strict_res:?}"
    );
    assert_eq!(
        hits.load(Ordering::Relaxed),
        hits_before_strict,
        "strict relay must not contact blocked origin"
    );

    let _ = std::fs::remove_dir_all(&tmp_ok);
    let _ = std::fs::remove_dir_all(&tmp_strict);
}

#[tokio::test]
async fn diagnostics_probe_enforces_total_deadline_on_trickling_origin_and_stalled_socks() {
    let loopback_policy = EgressPolicy {
        allow_loopback: true,
        allow_private: false,
        allowed_ports: None,
    };
    let (tmp, pool) = start_test_pool("probe-deadline", loopback_policy.clone()).await;

    // 1) Trickling origin: drips 1 byte every 50 ms forever to defeat per-read timeouts,
    //    plus a fast /ok endpoint to prove the concurrency permit is released after expiry.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let Ok(n) = s.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                if path == "/trickle" {
                    let _ = s
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 10000\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    for _ in 0..200 {
                        if s.write_all(b"a").await.is_err() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                } else {
                    let _ = s
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                        .await;
                }
                let _ = s.shutdown().await;
            });
        }
    });

    let socks_addr = free_addr().await;
    let http_addr = free_addr().await;
    let accel_addr = free_addr().await;
    let ctrl_addr = free_addr().await;
    let pool_l = pool.clone();
    tokio::spawn(async move {
        let _ = run_client_listeners(
            pool_l,
            ClientListenConfig {
                socks_listen: socks_addr.to_string(),
                http_listen: http_addr.to_string(),
                accel_listen: Some(accel_addr.to_string()),
                control_listen: Some(ctrl_addr.to_string()),
                probe_egress_policy: loopback_policy.clone(),
                max_concurrent_probes: 1,
                probe_timeout: Duration::from_millis(350),
                ..ClientListenConfig::default()
            },
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(200)).await;

    let t0 = Instant::now();
    let trickle_enc = percent_encode_url(&format!("http://{origin_addr}/trickle"));
    let trickle_resp = http_get_raw(
        ctrl_addr,
        &format!(
            "POST /diagnostics/probe?rounds=1&url={trickle_enc} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    let elapsed = t0.elapsed();
    assert!(
        status_line(&trickle_resp).starts_with("HTTP/1.1 504 Gateway Timeout"),
        "trickling origin must hit total deadline with 504, got {}",
        status_line(&trickle_resp)
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "trickling probe must terminate promptly at total deadline, took {elapsed:?}"
    );

    // Concurrency permit must be released immediately after deadline expiry
    let ok_enc = percent_encode_url(&format!("http://{origin_addr}/ok"));
    let ok_resp = http_get_raw(
        ctrl_addr,
        &format!(
            "POST /diagnostics/probe?rounds=1&url={ok_enc} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(
        status_line(&ok_resp).starts_with("HTTP/1.1 200 OK"),
        "permit must be released after timeout so subsequent probe succeeds, got {}",
        status_line(&ok_resp)
    );

    // 2) Stalled SOCKS5 handshake: dummy listener accepts TCP and never replies
    let stalled_socks = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stalled_socks_addr = stalled_socks.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((_s, _)) = stalled_socks.accept().await {
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
    });

    let t1 = Instant::now();
    let parsed_ok = ParsedProbeUrl {
        host: origin_addr.ip().to_string(),
        port: origin_addr.port(),
        path: "/ok".to_string(),
    };
    let stalled_res = probe_http_via_socks_with_policy(
        &stalled_socks_addr.to_string(),
        &parsed_ok,
        &EgressPolicy {
            allow_loopback: true,
            allow_private: false,
            allowed_ports: None,
        },
        Instant::now() + Duration::from_millis(250),
    )
    .await;
    assert!(
        matches!(stalled_res, Err(ProbeError::Timeout(_))),
        "stalled SOCKS5 handshake must time out at deadline, got {stalled_res:?}"
    );
    assert!(
        t1.elapsed() < Duration::from_secs(1),
        "stalled SOCKS5 handshake took too long: {:?}",
        t1.elapsed()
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

async fn https_request_raw(
    addr: SocketAddr,
    tls_cfg: Arc<rustls::ClientConfig>,
    server_name: &str,
    req_raw: &str,
) -> Vec<u8> {
    let deadline = Instant::now() + Duration::from_secs(3);
    let tcp = loop {
        match TcpStream::connect(addr).await {
            Ok(stream) => break stream,
            Err(e) if Instant::now() < deadline => {
                let _ = e;
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(e) => panic!("failed to connect to {addr}: {e}"),
        }
    };
    let connector = tokio_rustls::TlsConnector::from(tls_cfg);
    let sname = parse_server_name(server_name).unwrap();
    let mut tls = connector.connect(sname, tcp).await.unwrap();
    tls.write_all(req_raw.as_bytes()).await.unwrap();
    tls.flush().await.unwrap();
    let mut out = Vec::new();
    tls.read_to_end(&mut out).await.unwrap();
    out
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

#[test]
fn validate_egress_addrs_rejects_mixed_public_and_private_dns_records() {
    let policy = EgressPolicy::default();
    let public_v4: SocketAddr = "1.1.1.1:80".parse().unwrap();
    let public_v6: SocketAddr = "[2606:4700:4700::1111]:80".parse().unwrap();

    assert!(validate_egress_addrs(&policy, &[public_v4, public_v6]).is_ok());

    for blocked in [
        "127.0.0.1:80",
        "[::1]:80",
        "[::ffff:127.0.0.1]:80",
        "169.254.169.254:80",
        "[fd00:ec2::254]:80",
        "[::ffff:169.254.169.254]:80",
        "10.0.0.1:80",
        "172.16.0.1:80",
        "192.168.1.1:80",
        "100.64.0.1:80",
        "[fc00::1]:80",
        "[fe80::1]:80",
        "[::ffff:10.0.0.1]:80",
    ] {
        let blocked_addr: SocketAddr = blocked.parse().unwrap();
        let res_v4 = validate_egress_addrs(&policy, &[public_v4, blocked_addr]);
        assert!(
            matches!(res_v4, Err(ProbeError::Blocked(_))),
            "expected mixed [public_v4, {blocked}] to be blocked, got {res_v4:?}"
        );
        let res_v6 = validate_egress_addrs(&policy, &[public_v6, blocked_addr]);
        assert!(
            matches!(res_v6, Err(ProbeError::Blocked(_))),
            "expected mixed [public_v6, {blocked}] to be blocked, got {res_v6:?}"
        );
    }
}

#[test]
fn proxy_auth_debug_redacts_password_and_validates_inputs() {
    let generated = ProxyAuth::generate_session().unwrap();
    assert_eq!(generated.username, "skymux");
    assert!(generated.password.len() >= 32);
    let dbg = format!("{generated:?}");
    assert!(dbg.contains("REDACTED"));
    assert!(!dbg.contains(&generated.password));

    assert!(ProxyAuth::new("", "secret").is_err());
    assert!(ProxyAuth::new("bad:user", "secret").is_err());
    assert!(ProxyAuth::new("user", "").is_err());
    assert!(ProxyAuth::new("user\n", "secret").is_err());
    assert!(ProxyAuth::parse_colon_pair("nocolon").is_err());

    let parsed = ProxyAuth::parse_colon_pair("pilot:p@ss:with:colons\n").unwrap();
    assert_eq!(parsed.username, "pilot");
    assert_eq!(parsed.password, "p@ss:with:colons");
}

#[tokio::test]
async fn non_loopback_proxy_refuses_without_proxy_auth() {
    let tmp = std::env::temp_dir().join(format!("skymux-no-proxy-auth-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    generate_mtls_pki(&tmp, &["127.0.0.1".to_string(), "localhost".to_string()]).unwrap();
    let client_tls = build_client_tls_config(
        &tmp.join("ca.crt"),
        &tmp.join("client.crt"),
        &tmp.join("client.key"),
    )
    .unwrap();
    let mut pool_cfg = PoolConfig::default();
    pool_cfg.relay_addr = "127.0.0.1:1".to_string();
    pool_cfg.server_name = "localhost".to_string();
    pool_cfg.num_carriers = 1;
    let pool = CarrierPool::start(pool_cfg, client_tls).unwrap();

    let socks_port = free_addr().await.port();
    let http_port = free_addr().await.port();
    let err = run_client_listeners(
        pool.clone(),
        ClientListenConfig {
            socks_listen: format!("0.0.0.0:{socks_port}"),
            http_listen: format!("127.0.0.1:{http_port}"),
            accel_listen: None,
            control_listen: None,
            proxy_auth: None,
            ..ClientListenConfig::default()
        },
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("without proxy_auth"),
        "unexpected error: {err}"
    );

    let socks_port2 = free_addr().await.port();
    let http_port2 = free_addr().await.port();
    let err2 = run_client_listeners(
        pool.clone(),
        ClientListenConfig {
            socks_listen: format!("127.0.0.1:{socks_port2}"),
            http_listen: format!("0.0.0.0:{http_port2}"),
            accel_listen: None,
            control_listen: None,
            proxy_auth: None,
            ..ClientListenConfig::default()
        },
    )
    .await
    .unwrap_err();
    assert!(
        err2.to_string().contains("without proxy_auth"),
        "unexpected error: {err2}"
    );

    let socks_port3 = free_addr().await.port();
    let http_port3 = free_addr().await.port();
    let accel_port3 = free_addr().await.port();
    let err3 = run_client_listeners(
        pool,
        ClientListenConfig {
            socks_listen: format!("127.0.0.1:{socks_port3}"),
            http_listen: format!("127.0.0.1:{http_port3}"),
            accel_listen: Some(format!("0.0.0.0:{accel_port3}")),
            control_listen: None,
            proxy_auth: None,
            ..ClientListenConfig::default()
        },
    )
    .await
    .unwrap_err();
    assert!(
        err3.to_string().contains("without proxy_auth"),
        "unexpected error: {err3}"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn authenticated_socks5_and_http_proxy_enforce_rfc1929_and_407() {
    let tmp = std::env::temp_dir().join(format!("skymux-proxy-auth-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    generate_mtls_pki(&tmp, &["127.0.0.1".to_string(), "localhost".to_string()]).unwrap();
    let (origin_addr, _) = start_test_origin().await;

    let relay_addr = free_addr().await;
    let server_tls = build_server_tls_config(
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
        ..RelayConfig::default()
    };
    tokio::spawn(async move {
        let _ = run_relay(relay_cfg, server_tls).await;
    });
    tokio::time::sleep(Duration::from_millis(120)).await;

    let client_tls = build_client_tls_config(
        &tmp.join("ca.crt"),
        &tmp.join("client.crt"),
        &tmp.join("client.key"),
    )
    .unwrap();
    let mut pool_cfg = PoolConfig::default();
    pool_cfg.relay_addr = relay_addr.to_string();
    pool_cfg.server_name = "localhost".to_string();
    pool_cfg.num_carriers = 2;
    let pool = CarrierPool::start(pool_cfg, client_tls).unwrap();

    let socks_port = free_addr().await.port();
    let http_port = free_addr().await.port();
    let auth = ProxyAuth::new("cabin", "high-entropy-cabin-secret-99").unwrap();
    let listen_cfg = ClientListenConfig {
        socks_listen: format!("0.0.0.0:{socks_port}"),
        http_listen: format!("0.0.0.0:{http_port}"),
        accel_listen: None,
        control_listen: None,
        proxy_auth: Some(auth),
        ..ClientListenConfig::default()
    };
    tokio::spawn(async move {
        let _ = run_client_listeners(pool, listen_cfg).await;
    });
    tokio::time::sleep(Duration::from_millis(200)).await;

    // 1. SOCKS5 without auth method 0x02 must be rejected with [5, 0xFF].
    {
        let mut s = TcpStream::connect(format!("127.0.0.1:{socks_port}"))
            .await
            .unwrap();
        s.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        let mut rep = [0u8; 2];
        s.read_exact(&mut rep).await.unwrap();
        assert_eq!(rep, [0x05, 0xFF]);
    }

    // 2. SOCKS5 with wrong password must be rejected with [0x01, 0x01].
    {
        let mut s = TcpStream::connect(format!("127.0.0.1:{socks_port}"))
            .await
            .unwrap();
        s.write_all(&[0x05, 0x01, 0x02]).await.unwrap();
        let mut rep = [0u8; 2];
        s.read_exact(&mut rep).await.unwrap();
        assert_eq!(rep, [0x05, 0x02]);
        let mut creds = vec![0x01, 5];
        creds.extend_from_slice(b"cabin");
        creds.push(5);
        creds.extend_from_slice(b"wrong");
        s.write_all(&creds).await.unwrap();
        let mut auth_rep = [0u8; 2];
        s.read_exact(&mut auth_rep).await.unwrap();
        assert_eq!(auth_rep, [0x01, 0x01]);
    }

    // 3. SOCKS5 with valid RFC 1929 credentials succeeds and reaches origin.
    {
        let mut s = TcpStream::connect(format!("127.0.0.1:{socks_port}"))
            .await
            .unwrap();
        s.write_all(&[0x05, 0x02, 0x00, 0x02]).await.unwrap();
        let mut rep = [0u8; 2];
        s.read_exact(&mut rep).await.unwrap();
        assert_eq!(rep, [0x05, 0x02]);
        let pass = b"high-entropy-cabin-secret-99";
        let mut creds = vec![0x01, 5];
        creds.extend_from_slice(b"cabin");
        creds.push(pass.len() as u8);
        creds.extend_from_slice(pass);
        s.write_all(&creds).await.unwrap();
        let mut auth_rep = [0u8; 2];
        s.read_exact(&mut auth_rep).await.unwrap();
        assert_eq!(auth_rep, [0x01, 0x00]);

        let mut req = vec![0x05, 0x01, 0x00, 0x01, 127, 0, 0, 1];
        req.extend_from_slice(&origin_addr.port().to_be_bytes());
        s.write_all(&req).await.unwrap();
        let mut conn_rep = [0u8; 10];
        s.read_exact(&mut conn_rep).await.unwrap();
        assert_eq!(conn_rep[1], 0x00);

        let http_req =
            format!("GET /nostore HTTP/1.1\r\nHost: {origin_addr}\r\nConnection: close\r\n\r\n");
        s.write_all(http_req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await.unwrap();
        let text = String::from_utf8_lossy(&resp);
        assert!(text.contains("200 OK"), "unexpected socks5 body: {text}");
    }

    // 4. HTTP CONNECT without Proxy-Authorization returns 407.
    {
        let mut s = TcpStream::connect(format!("127.0.0.1:{http_port}"))
            .await
            .unwrap();
        let req = format!("CONNECT {origin_addr} HTTP/1.1\r\nHost: {origin_addr}\r\n\r\n");
        s.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await.unwrap();
        let text = String::from_utf8_lossy(&resp);
        assert!(
            text.starts_with("HTTP/1.1 407 "),
            "expected 407, got: {text}"
        );
        assert!(text.contains("Proxy-Authenticate: Basic"));
    }

    // 5. HTTP CONNECT with wrong Proxy-Authorization returns 407.
    {
        let mut s = TcpStream::connect(format!("127.0.0.1:{http_port}"))
            .await
            .unwrap();
        // "cabin:wrong" in base64 = "Y2FiaW46d3Jvbmc="
        let req = format!(
            "CONNECT {origin_addr} HTTP/1.1\r\nHost: {origin_addr}\r\nProxy-Authorization: Basic Y2FiaW46d3Jvbmc=\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await.unwrap();
        let text = String::from_utf8_lossy(&resp);
        assert!(
            text.starts_with("HTTP/1.1 407 "),
            "expected 407, got: {text}"
        );
    }

    // 6. HTTP CONNECT with valid Proxy-Authorization returns 200 Connection Established.
    {
        let mut s = TcpStream::connect(format!("127.0.0.1:{http_port}"))
            .await
            .unwrap();
        // "cabin:high-entropy-cabin-secret-99" in base64
        let req = format!(
            "CONNECT {origin_addr} HTTP/1.1\r\nHost: {origin_addr}\r\nProxy-Authorization: Basic Y2FiaW46aGlnaC1lbnRyb3B5LWNhYmluLXNlY3JldC05OQ==\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut buf = [0u8; 128];
        let n = s.read(&mut buf).await.unwrap();
        let head = String::from_utf8_lossy(&buf[..n]);
        assert!(
            head.starts_with("HTTP/1.1 200 "),
            "expected 200 Connection Established, got: {head}"
        );
    }

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn authenticated_lan_edge_proxy_enforces_407_and_preserves_ab_probes() {
    let loopback_policy = EgressPolicy {
        allow_loopback: true,
        allow_private: false,
        allowed_ports: None,
    };
    let (tmp, pool) = start_test_pool("lan-edge-auth-probe", loopback_policy.clone()).await;
    let (origin_addr, origin_hits) = start_test_origin().await;

    let socks_port = free_addr().await.port();
    let http_port = free_addr().await.port();
    let accel_port = free_addr().await.port();
    let ctrl_addr = free_addr().await;
    let auth = ProxyAuth::new("cabin", "high-entropy-cabin-secret-99").unwrap();

    let pool_l = pool.clone();
    tokio::spawn(async move {
        let _ = run_client_listeners(
            pool_l,
            ClientListenConfig {
                socks_listen: format!("0.0.0.0:{socks_port}"),
                http_listen: format!("0.0.0.0:{http_port}"),
                accel_listen: Some(format!("0.0.0.0:{accel_port}")),
                control_listen: Some(ctrl_addr.to_string()),
                proxy_auth: Some(auth),
                probe_egress_policy: loopback_policy,
                ..ClientListenConfig::default()
            },
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(250)).await;

    let accel_connect: SocketAddr = format!("127.0.0.1:{accel_port}").parse().unwrap();
    let target_url = format!("http://{origin_addr}/nostore");

    // 1. Unauthenticated Edge request must receive 407 Proxy Authentication Required.
    let unauth_resp = http_get_raw(
        accel_connect,
        &format!(
            "GET /fetch?url={target_url} HTTP/1.1\r\nHost: 127.0.0.1:{accel_port}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    let unauth_text = String::from_utf8_lossy(&unauth_resp);
    assert!(
        unauth_text.starts_with("HTTP/1.1 407 Proxy Authentication Required"),
        "expected 407 for unauthenticated Edge request, got: {unauth_text}"
    );
    assert!(
        unauth_text.contains("Proxy-Authenticate: Basic"),
        "expected Proxy-Authenticate: Basic header, got: {unauth_text}"
    );
    assert_eq!(
        origin_hits.load(Ordering::Relaxed),
        0,
        "unauthenticated Edge request must not reach origin"
    );

    // 2. Wrong-password Edge request must receive 407 Proxy Authentication Required.
    // "cabin:wrong" in base64 = "Y2FiaW46d3Jvbmc="
    let wrong_resp = http_get_raw(
        accel_connect,
        &format!(
            "GET /fetch?url={target_url} HTTP/1.1\r\nHost: 127.0.0.1:{accel_port}\r\nProxy-Authorization: Basic Y2FiaW46d3Jvbmc=\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    let wrong_text = String::from_utf8_lossy(&wrong_resp);
    assert!(
        wrong_text.starts_with("HTTP/1.1 407 Proxy Authentication Required"),
        "expected 407 for wrong-password Edge request, got: {wrong_text}"
    );
    assert_eq!(
        origin_hits.load(Ordering::Relaxed),
        0,
        "wrong-password Edge request must not reach origin"
    );

    // 3. Duplicate Proxy-Authorization headers (even with one valid) must receive 407.
    let dup_resp = http_get_raw(
        accel_connect,
        &format!(
            "GET /fetch?url={target_url} HTTP/1.1\r\nHost: 127.0.0.1:{accel_port}\r\nProxy-Authorization: Basic Y2FiaW46aGlnaC1lbnRyb3B5LWNhYmluLXNlY3JldC05OQ==\r\nProxy-Authorization: Basic Y2FiaW46d3Jvbmc=\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    let dup_text = String::from_utf8_lossy(&dup_resp);
    assert!(
        dup_text.starts_with("HTTP/1.1 407 Proxy Authentication Required"),
        "expected 407 for duplicate Proxy-Authorization headers, got: {dup_text}"
    );
    assert_eq!(
        origin_hits.load(Ordering::Relaxed),
        0,
        "duplicate Proxy-Authorization request must not reach origin"
    );

    // 4. Valid Proxy-Authorization header succeeds through accel_listen and reaches origin.
    // "cabin:high-entropy-cabin-secret-99" in base64
    let ok_resp = http_get_raw(
        accel_connect,
        &format!(
            "GET /fetch?url={target_url} HTTP/1.1\r\nHost: 127.0.0.1:{accel_port}\r\nProxy-Authorization: Basic Y2FiaW46aGlnaC1lbnRyb3B5LWNhYmluLXNlY3JldC05OQ==\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    let ok_text = String::from_utf8_lossy(&ok_resp);
    assert!(
        ok_text.starts_with("HTTP/1.1 200 OK"),
        "expected 200 OK for valid Proxy-Authorization Edge request, got: {ok_text}"
    );
    assert!(
        ok_text.contains("\"hit\":"),
        "expected origin body from authenticated Edge request, got: {ok_text}"
    );
    assert!(
        origin_hits.load(Ordering::Relaxed) >= 1,
        "authenticated Edge request should reach origin at least once (may hedge across carriers)"
    );

    // 5. Direct unauthenticated pinned Edge probe fails cleanly instead of treating 407 as success.
    let parsed_target = ParsedProbeUrl {
        host: origin_addr.ip().to_string(),
        port: origin_addr.port(),
        path: "/nostore".to_string(),
    };
    let unauth_probe = probe_http_via_edge_pinned(
        &accel_connect.to_string(),
        origin_addr,
        &parsed_target,
        Instant::now() + Duration::from_secs(5),
    )
    .await;
    assert!(
        matches!(unauth_probe, Err(ProbeError::Internal(ref msg)) if msg.contains("407")),
        "expected 407 auth error for unauthenticated Edge probe, got: {unauth_probe:?}"
    );

    // 6. /diagnostics/probe completes Direct, SOCKS5, and Edge probes using configured ProxyAuth.
    let hits_before_probe = origin_hits.load(Ordering::Relaxed);
    let enc_url = percent_encode_url(&target_url);
    let probe_resp = http_get_raw(
        ctrl_addr,
        &format!(
            "POST /diagnostics/probe?rounds=2&url={enc_url} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(
        status_line(&probe_resp).starts_with("HTTP/1.1 200 OK"),
        "expected 200 OK from /diagnostics/probe, got: {}",
        String::from_utf8_lossy(&probe_resp)
    );
    let sep = probe_resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP header/body separator");
    let run: skymux_core::AbProbeRun =
        serde_json::from_slice(&probe_resp[sep + 4..]).expect("valid AbProbeRun JSON");

    assert_eq!(run.rounds, 2);
    assert_eq!(run.baseline_direct.ok, 2);
    assert_eq!(run.baseline_direct.total, 2);
    assert!(run.baseline_direct.bytes > 0);
    assert_eq!(run.baseline_direct.last_error, None);

    assert_eq!(run.skymux_socks_e2e.ok, 2);
    assert_eq!(run.skymux_socks_e2e.total, 2);
    assert!(run.skymux_socks_e2e.bytes > 0);
    assert_eq!(run.skymux_socks_e2e.last_error, None);

    let edge = run
        .skymux_edge_1rtt
        .expect("skymux_edge_1rtt must be present when accel_listen is configured");
    assert_eq!(edge.ok, 2);
    assert_eq!(edge.total, 2);
    assert!(edge.bytes > 0);
    assert_eq!(edge.last_error, None);

    // 2 rounds * 3 modes (direct + SOCKS5 + Edge) = at least 6 origin hits (Edge GET may hedge)
    assert!(
        origin_hits.load(Ordering::Relaxed) - hits_before_probe >= 6,
        "expected 2 rounds across direct, authenticated SOCKS5, and authenticated Edge to hit origin at least 6 times"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn diagnostics_probe_succeeds_when_proxies_bind_ipv6_wildcard() {
    let ipv6_probe = match TcpListener::bind("[::]:0").await {
        Ok(l) => l,
        Err(e) => {
            eprintln!(
                "skipping IPv6 wildcard probe integration test: host cannot bind [::]:0 ({e})"
            );
            return;
        }
    };
    drop(ipv6_probe);

    let loopback_policy = EgressPolicy {
        allow_loopback: true,
        allow_private: false,
        allowed_ports: None,
    };
    let (tmp, pool) = start_test_pool("lan-ipv6-wildcard-probe", loopback_policy.clone()).await;
    let (origin_addr, origin_hits) = start_test_origin().await;

    let ctrl_addr = free_addr().await;
    let auth = ProxyAuth::new("cabin", "high-entropy-ipv6-secret-99").unwrap();

    let pool_l = pool.clone();
    tokio::spawn(async move {
        let _ = run_client_listeners(
            pool_l,
            ClientListenConfig {
                socks_listen: "[::]:0".to_string(),
                http_listen: "[::]:0".to_string(),
                accel_listen: Some("[::]:0".to_string()),
                control_listen: Some(ctrl_addr.to_string()),
                proxy_auth: Some(auth),
                probe_egress_policy: loopback_policy,
                ..ClientListenConfig::default()
            },
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(250)).await;

    let target_url = format!("http://{origin_addr}/nostore");
    let enc_url = percent_encode_url(&target_url);
    let probe_resp = http_get_raw(
        ctrl_addr,
        &format!(
            "POST /diagnostics/probe?rounds=2&url={enc_url} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(
        status_line(&probe_resp).starts_with("HTTP/1.1 200 OK"),
        "expected 200 OK from /diagnostics/probe with IPv6 wildcard proxies, got: {}",
        String::from_utf8_lossy(&probe_resp)
    );
    let sep = probe_resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP header/body separator");
    let run: skymux_core::AbProbeRun =
        serde_json::from_slice(&probe_resp[sep + 4..]).expect("valid AbProbeRun JSON");

    assert_eq!(run.rounds, 2);
    assert_eq!(run.baseline_direct.ok, 2);
    assert_eq!(run.baseline_direct.total, 2);
    assert!(run.baseline_direct.bytes > 0);
    assert_eq!(run.baseline_direct.last_error, None);

    assert_eq!(run.skymux_socks_e2e.ok, 2);
    assert_eq!(run.skymux_socks_e2e.total, 2);
    assert!(run.skymux_socks_e2e.bytes > 0);
    assert_eq!(run.skymux_socks_e2e.last_error, None);

    let edge = run
        .skymux_edge_1rtt
        .expect("skymux_edge_1rtt must be present when accel_listen is configured");
    assert_eq!(edge.ok, 2);
    assert_eq!(edge.total, 2);
    assert!(edge.bytes > 0);
    assert_eq!(edge.last_error, None);

    assert!(
        origin_hits.load(Ordering::Relaxed) >= 6,
        "expected 2 rounds across direct, IPv6-wildcard SOCKS5, and IPv6-wildcard Edge to hit origin at least 6 times"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn lan_share_status_and_credentials_require_auth_and_scrub_bundle() {
    let tmp = std::env::temp_dir().join(format!("skymux_it_lanshare_ui_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    generate_mtls_pki(&tmp, &["localhost".to_string(), "127.0.0.1".to_string()]).unwrap();

    let server_tls = build_server_tls_config(
        &tmp.join("ca.crt"),
        &tmp.join("relay.crt"),
        &tmp.join("relay.key"),
    )
    .unwrap();
    let client_tls = build_client_tls_config(
        &tmp.join("ca.crt"),
        &tmp.join("client.crt"),
        &tmp.join("client.key"),
    )
    .unwrap();

    let relay_addr = free_addr().await.to_string();
    let mut relay_cfg = RelayConfig {
        listen_addr: relay_addr.clone(),
        ..RelayConfig::default()
    };
    relay_cfg.egress_policy.allow_loopback = true;
    tokio::spawn(async move {
        let _ = run_relay(relay_cfg, server_tls).await;
    });
    tokio::time::sleep(Duration::from_millis(120)).await;

    let pool = CarrierPool::start(
        PoolConfig {
            relay_addr,
            server_name: "localhost".to_string(),
            num_carriers: 1,
            optimistic_open: true,
            priority_scheduling: true,
            blackhole_watchdog: true,
            mss: Some(1280),
            auth_token: None,
            allow_insecure_ws: false,
            relay_spki_pin_sha256: None,
        },
        client_tls,
    )
    .unwrap();

    let socks_addr = free_addr().await;
    let http_addr = free_addr().await;
    let accel_addr = free_addr().await;
    let ctrl_addr = free_addr().await;
    let socks_port = socks_addr.port();
    let http_port = http_addr.port();
    let accel_port = accel_addr.port();

    let proxy_user = "cabin-peer";
    let proxy_pass = "lan-session-secret-7733";
    let control_token = "ctrl-lan-token-9911";
    let auth = ProxyAuth::new(proxy_user, proxy_pass).unwrap();

    // Record a diagnostic event containing the proxy secret and bearer token to prove scrubbing.
    pool.record_event(
        "test_secret_leak",
        None,
        format!("proxy={proxy_user}:{proxy_pass} pass={proxy_pass} token={control_token}"),
    )
    .await;

    let listen_cfg = ClientListenConfig {
        socks_listen: socks_addr.to_string(),
        http_listen: http_addr.to_string(),
        accel_listen: Some(accel_addr.to_string()),
        control_listen: Some(ctrl_addr.to_string()),
        proxy_auth: Some(auth),
        lan_share: true,
        control_auth_token: Some(control_token.to_string()),
        ..ClientListenConfig::default()
    };

    let pool_clone = pool.clone();
    tokio::spawn(async move {
        let _ = run_client_listeners(pool_clone, listen_cfg).await;
    });
    tokio::time::sleep(Duration::from_millis(250)).await;

    // 1. Unauthenticated public routes must not leak proxy credentials or control token.
    for path in ["/", "/health", "/proxy.pac"] {
        let resp = String::from_utf8_lossy(
            &http_get_raw(
                ctrl_addr,
                &format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"),
            )
            .await,
        )
        .into_owned();
        assert!(
            resp.starts_with("HTTP/1.1 200 OK"),
            "expected 200 for {path}, got {resp}"
        );
        assert!(!resp.contains(proxy_pass), "{path} leaked proxy password");
        assert!(!resp.contains(proxy_user), "{path} leaked proxy username");
        assert!(
            !resp.contains(control_token),
            "{path} leaked control bearer token"
        );
    }

    // 2. Unauthenticated or wrong-token requests to /status and /lan-share/credentials return 401.
    for path in ["/status", "/lan-share/credentials"] {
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
            "expected 401 without token on {path}, got {unauth}"
        );
        assert!(!unauth.contains(proxy_pass));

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
            "expected 401 with wrong token on {path}, got {wrong}"
        );
        assert!(!wrong.contains(proxy_pass));
    }

    // 3. Authenticated /status indicates lan_share + proxy_auth_enabled without exposing password.
    let status_resp = String::from_utf8_lossy(
        &http_get_raw(
            ctrl_addr,
            &format!(
                "GET /status HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {control_token}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await,
    )
    .into_owned();
    assert!(status_resp.starts_with("HTTP/1.1 200 OK"));
    assert!(
        !status_resp.contains(proxy_pass),
        "/status must not expose proxy password"
    );
    let (_, status_body) = status_resp.split_once("\r\n\r\n").unwrap();
    let status_json: serde_json::Value = serde_json::from_str(status_body).unwrap();
    assert_eq!(status_json["lan_share"]["enabled"], true);
    assert_eq!(status_json["lan_share"]["proxy_auth_enabled"], true);
    assert_eq!(status_json["lan_share"]["socks_port"], socks_port);
    assert_eq!(status_json["lan_share"]["http_port"], http_port);
    assert_eq!(status_json["lan_share"]["accel_port"], accel_port);
    assert!(status_json["lan_share"]["lan_ips"].is_array());

    // 4. Authenticated GET /lan-share/credentials returns ready-to-copy settings; POST is 405.
    let post_resp = String::from_utf8_lossy(
        &http_get_raw(
            ctrl_addr,
            &format!(
                "POST /lan-share/credentials HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {control_token}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await,
    )
    .into_owned();
    assert!(post_resp.starts_with("HTTP/1.1 405 Method Not Allowed"));

    let creds_resp = String::from_utf8_lossy(
        &http_get_raw(
            ctrl_addr,
            &format!(
                "GET /lan-share/credentials HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {control_token}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await,
    )
    .into_owned();
    assert!(creds_resp.starts_with("HTTP/1.1 200 OK"));
    assert!(creds_resp.contains("Cache-Control: no-store\r\n"));
    let (_, creds_body) = creds_resp.split_once("\r\n\r\n").unwrap();
    let creds_json: serde_json::Value = serde_json::from_str(creds_body).unwrap();
    assert_eq!(creds_json["enabled"], true);
    assert_eq!(creds_json["proxy_auth_enabled"], true);
    assert_eq!(creds_json["socks_port"], socks_port);
    assert_eq!(creds_json["http_port"], http_port);
    assert_eq!(creds_json["username"], proxy_user);
    assert_eq!(creds_json["password"], proxy_pass);
    assert_eq!(creds_json["lan_ips"], status_json["lan_share"]["lan_ips"]);

    // 5. Authenticated /diagnostics/bundle scrubs proxy credentials and control bearer token.
    let bundle_resp = String::from_utf8_lossy(
        &http_get_raw(
            ctrl_addr,
            &format!(
                "GET /diagnostics/bundle HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {control_token}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await,
    )
    .into_owned();
    assert!(bundle_resp.starts_with("HTTP/1.1 200 OK"));
    assert!(!bundle_resp.contains(proxy_pass));
    assert!(!bundle_resp.contains(control_token));
    assert!(bundle_resp.contains("<redacted-proxy-auth>"));
    assert!(bundle_resp.contains("<redacted-secret>"));
    assert!(bundle_resp.contains("<redacted-token>"));
    let (_, bundle_body) = bundle_resp.split_once("\r\n\r\n").unwrap();
    let _: serde_json::Value = serde_json::from_str(bundle_body).unwrap();

    // 6. Loopback-only listener with lan_share=false reports lan_share.enabled=false and 404 on /lan-share/credentials.
    let ctrl_addr_local = free_addr().await;
    let local_cfg = ClientListenConfig {
        socks_listen: free_addr().await.to_string(),
        http_listen: free_addr().await.to_string(),
        accel_listen: None,
        control_listen: Some(ctrl_addr_local.to_string()),
        ..ClientListenConfig::default()
    };
    tokio::spawn(async move {
        let _ = run_client_listeners(pool, local_cfg).await;
    });
    tokio::time::sleep(Duration::from_millis(200)).await;

    let local_status = String::from_utf8_lossy(
        &http_get_raw(
            ctrl_addr_local,
            "GET /status HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await,
    )
    .into_owned();
    assert!(local_status.starts_with("HTTP/1.1 200 OK"));
    let (_, local_status_body) = local_status.split_once("\r\n\r\n").unwrap();
    let local_status_json: serde_json::Value = serde_json::from_str(local_status_body).unwrap();
    assert_eq!(local_status_json["lan_share"]["enabled"], false);
    assert_eq!(local_status_json["lan_share"]["proxy_auth_enabled"], false);
    assert_eq!(
        local_status_json["lan_share"]["lan_ips"],
        serde_json::json!([])
    );

    let local_creds = String::from_utf8_lossy(
        &http_get_raw(
            ctrl_addr_local,
            "GET /lan-share/credentials HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await,
    )
    .into_owned();
    assert!(local_creds.starts_with("HTTP/1.1 404 Not Found"));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn lan_share_ip_detection_and_empty_fallback_require_auth() {
    use std::net::Ipv4Addr;

    let tmp = std::env::temp_dir().join(format!("skymux-lan-ip-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    generate_mtls_pki(&tmp, &["localhost".to_string(), "127.0.0.1".to_string()]).unwrap();

    let server_tls = build_server_tls_config(
        &tmp.join("ca.crt"),
        &tmp.join("relay.crt"),
        &tmp.join("relay.key"),
    )
    .unwrap();
    let client_tls = build_client_tls_config(
        &tmp.join("ca.crt"),
        &tmp.join("client.crt"),
        &tmp.join("client.key"),
    )
    .unwrap();

    let relay_addr = free_addr().await.to_string();
    let mut relay_cfg = RelayConfig {
        listen_addr: relay_addr.clone(),
        ..RelayConfig::default()
    };
    relay_cfg.egress_policy.allow_loopback = true;
    tokio::spawn(async move {
        let _ = run_relay(relay_cfg, server_tls).await;
    });
    tokio::time::sleep(Duration::from_millis(120)).await;

    let pool = CarrierPool::start(
        PoolConfig {
            relay_addr,
            server_name: "localhost".to_string(),
            num_carriers: 1,
            optimistic_open: true,
            priority_scheduling: true,
            blackhole_watchdog: true,
            mss: Some(1280),
            auth_token: None,
            allow_insecure_ws: false,
            relay_spki_pin_sha256: None,
        },
        client_tls,
    )
    .unwrap();

    // 1. Authenticated /status and /lan-share/credentials expose detected non-loopback LAN IPv4
    //    candidates (filtering loopback/link-local), while unauthenticated routes never expose them.
    let ctrl_addr = free_addr().await;
    let control_token = "lan-ip-control-token-secret";
    let auth = ProxyAuth::new("cabin", "lan-ip-proxy-pass-secret").unwrap();
    let cfg_with_ips = ClientListenConfig {
        socks_listen: free_addr().await.to_string(),
        http_listen: free_addr().await.to_string(),
        accel_listen: None,
        control_listen: Some(ctrl_addr.to_string()),
        proxy_auth: Some(auth.clone()),
        lan_share: true,
        lan_share_ips_override: Some(vec![
            Ipv4Addr::LOCALHOST,
            Ipv4Addr::new(169, 254, 8, 9),
            Ipv4Addr::new(192, 168, 42, 10),
            Ipv4Addr::new(10, 0, 1, 5),
        ]),
        control_auth_token: Some(control_token.to_string()),
        ..ClientListenConfig::default()
    };
    let pool_clone = pool.clone();
    tokio::spawn(async move {
        let _ = run_client_listeners(pool_clone, cfg_with_ips).await;
    });
    tokio::time::sleep(Duration::from_millis(200)).await;

    for path in ["/", "/health", "/proxy.pac"] {
        let resp = String::from_utf8_lossy(
            &http_get_raw(
                ctrl_addr,
                &format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"),
            )
            .await,
        )
        .into_owned();
        assert!(
            resp.starts_with("HTTP/1.1 200 OK"),
            "{path} returned {resp}"
        );
        assert!(
            !resp.contains("192.168.42.10") && !resp.contains("10.0.1.5"),
            "unauthenticated {path} must not expose detected LAN IPs"
        );
    }

    for path in ["/status", "/lan-share/credentials"] {
        let unauth = String::from_utf8_lossy(
            &http_get_raw(
                ctrl_addr,
                &format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"),
            )
            .await,
        )
        .into_owned();
        assert!(unauth.starts_with("HTTP/1.1 401 Unauthorized"));
        assert!(
            !unauth.contains("192.168.42.10") && !unauth.contains("10.0.1.5"),
            "401 on {path} must not leak detected LAN IPs"
        );
    }

    let status_resp = String::from_utf8_lossy(
        &http_get_raw(
            ctrl_addr,
            &format!(
                "GET /status HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {control_token}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await,
    )
    .into_owned();
    assert!(status_resp.starts_with("HTTP/1.1 200 OK"));
    let (_, status_body) = status_resp.split_once("\r\n\r\n").unwrap();
    let status_json: serde_json::Value = serde_json::from_str(status_body).unwrap();
    assert_eq!(
        status_json["lan_share"]["lan_ips"],
        serde_json::json!(["192.168.42.10", "10.0.1.5"])
    );

    let creds_resp = String::from_utf8_lossy(
        &http_get_raw(
            ctrl_addr,
            &format!(
                "GET /lan-share/credentials HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {control_token}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await,
    )
    .into_owned();
    assert!(creds_resp.starts_with("HTTP/1.1 200 OK"));
    let (_, creds_body) = creds_resp.split_once("\r\n\r\n").unwrap();
    let creds_json: serde_json::Value = serde_json::from_str(creds_body).unwrap();
    assert_eq!(
        creds_json["lan_ips"],
        serde_json::json!(["192.168.42.10", "10.0.1.5"])
    );

    // 2. Fallback behavior when no non-loopback interface is present:
    //    authenticated /status and /lan-share/credentials return empty `lan_ips: []`.
    let ctrl_addr_fallback = free_addr().await;
    let cfg_no_lan = ClientListenConfig {
        socks_listen: free_addr().await.to_string(),
        http_listen: free_addr().await.to_string(),
        accel_listen: None,
        control_listen: Some(ctrl_addr_fallback.to_string()),
        proxy_auth: Some(auth),
        lan_share: true,
        lan_share_ips_override: Some(vec![Ipv4Addr::LOCALHOST, Ipv4Addr::new(169, 254, 1, 1)]),
        control_auth_token: Some(control_token.to_string()),
        ..ClientListenConfig::default()
    };
    tokio::spawn(async move {
        let _ = run_client_listeners(pool, cfg_no_lan).await;
    });
    tokio::time::sleep(Duration::from_millis(200)).await;

    let fb_status = String::from_utf8_lossy(
        &http_get_raw(
            ctrl_addr_fallback,
            &format!(
                "GET /status HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {control_token}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await,
    )
    .into_owned();
    assert!(fb_status.starts_with("HTTP/1.1 200 OK"));
    let (_, fb_status_body) = fb_status.split_once("\r\n\r\n").unwrap();
    let fb_status_json: serde_json::Value = serde_json::from_str(fb_status_body).unwrap();
    assert_eq!(fb_status_json["lan_share"]["enabled"], true);
    assert_eq!(
        fb_status_json["lan_share"]["lan_ips"],
        serde_json::json!([])
    );

    let fb_creds = String::from_utf8_lossy(
        &http_get_raw(
            ctrl_addr_fallback,
            &format!(
                "GET /lan-share/credentials HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {control_token}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await,
    )
    .into_owned();
    assert!(fb_creds.starts_with("HTTP/1.1 200 OK"));
    let (_, fb_creds_body) = fb_creds.split_once("\r\n\r\n").unwrap();
    let fb_creds_json: serde_json::Value = serde_json::from_str(fb_creds_body).unwrap();
    assert_eq!(fb_creds_json["enabled"], true);
    assert_eq!(fb_creds_json["lan_ips"], serde_json::json!([]));

    let _ = std::fs::remove_dir_all(&tmp);
}

/// Start an in-process HTTP/1.1 origin server that records every raw request head it receives
/// so tests can assert that proxy credentials and `Proxy-*` headers never leak upstream.
async fn start_header_inspecting_origin() -> (SocketAddr, Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured_bg = captured.clone();

    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            let log = captured_bg.clone();
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    let Ok(n) = s.read(&mut chunk).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                    if raw.windows(4).any(|w| w == b"\r\n\r\n") || raw.len() >= 16 * 1024 {
                        break;
                    }
                }
                if raw.is_empty() {
                    return;
                }
                let text = String::from_utf8_lossy(&raw).into_owned();
                log.lock().unwrap().push(text);
                let body = r#"{"ok":true}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
                let _ = s.shutdown().await;
            });
        }
    });

    (addr, captured)
}

#[tokio::test]
async fn authenticated_http_and_edge_proxies_never_leak_proxy_credentials_to_origin() {
    let loopback_policy = EgressPolicy {
        allow_loopback: true,
        allow_private: false,
        allowed_ports: None,
    };
    let (tmp, pool) = start_test_pool("proxy-cred-no-leak", loopback_policy.clone()).await;
    let (origin_addr, captured_requests) = start_header_inspecting_origin().await;

    let username = "cabin-pilot-76";
    let password = "ultra-secret-lan-proxy-password-76";
    let auth = ProxyAuth::new(username, password).unwrap();
    let b64_token = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        format!("{username}:{password}"),
    );
    let basic_value = format!("Basic {b64_token}");

    let socks_port = free_addr().await.port();
    let http_port = free_addr().await.port();
    let accel_port = free_addr().await.port();

    tokio::spawn(async move {
        let _ = run_client_listeners(
            pool,
            ClientListenConfig {
                socks_listen: format!("0.0.0.0:{socks_port}"),
                http_listen: format!("0.0.0.0:{http_port}"),
                accel_listen: Some(format!("0.0.0.0:{accel_port}")),
                control_listen: None,
                proxy_auth: Some(auth),
                probe_egress_policy: loopback_policy,
                ..ClientListenConfig::default()
            },
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(250)).await;

    let http_proxy_addr: SocketAddr = format!("127.0.0.1:{http_port}").parse().unwrap();
    let accel_proxy_addr: SocketAddr = format!("127.0.0.1:{accel_port}").parse().unwrap();

    // 1. Authenticated plain HTTP forward-proxy request (standard and leading-whitespace header).
    for (path, header_name) in [
        ("/http-forward-standard", "Proxy-Authorization"),
        ("/http-forward-mixedcase", " pRoXy-AuThOrIzAtIoN"),
    ] {
        let req = format!(
            "GET http://{origin_addr}{path} HTTP/1.1\r\n\
             Host: {origin_addr}\r\n\
             {header_name}: {basic_value}\r\n\
             Proxy-Connection: keep-alive\r\n\
             Proxy-Custom-Marker: must-be-stripped\r\n\
             X-End-To-End: preserved-http\r\n\
             Connection: close\r\n\r\n"
        );
        let resp = http_get_raw(http_proxy_addr, &req).await;
        let resp_text = String::from_utf8_lossy(&resp);
        assert!(
            resp_text.starts_with("HTTP/1.1 200 OK"),
            "expected 200 OK through authenticated HTTP proxy for {path}, got: {resp_text}"
        );
        assert!(
            resp_text.contains(r#"{"ok":true}"#),
            "expected origin JSON body for {path}, got: {resp_text}"
        );
    }

    // 2. Authenticated HTTP CONNECT tunnel: CONNECT's Proxy-Authorization must not reach origin.
    {
        let mut s = TcpStream::connect(http_proxy_addr).await.unwrap();
        let connect_req = format!(
            "CONNECT {origin_addr} HTTP/1.1\r\n\
             Host: {origin_addr}\r\n\
             Proxy-Authorization: {basic_value}\r\n\
             Proxy-Connection: keep-alive\r\n\r\n"
        );
        s.write_all(connect_req.as_bytes()).await.unwrap();
        let mut buf = [0u8; 256];
        let n = s.read(&mut buf).await.unwrap();
        let head = String::from_utf8_lossy(&buf[..n]);
        assert!(
            head.starts_with("HTTP/1.1 200 "),
            "expected 200 Connection Established, got: {head}"
        );

        let tunneled_req = format!(
            "GET /http-connect-tunnel HTTP/1.1\r\n\
             Host: {origin_addr}\r\n\
             X-End-To-End: preserved-connect\r\n\
             Connection: close\r\n\r\n"
        );
        s.write_all(tunneled_req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await.unwrap();
        let resp_text = String::from_utf8_lossy(&resp);
        assert!(
            resp_text.starts_with("HTTP/1.1 200 OK"),
            "expected 200 OK over authenticated CONNECT tunnel, got: {resp_text}"
        );
    }

    // 3. Authenticated 1-RTT Edge accelerator requests (both /fetch?url= and absolute-URI forms).
    for (req_target, expected_path) in [
        (
            format!("/fetch?url=http://{origin_addr}/edge-fetch-form"),
            "/edge-fetch-form",
        ),
        (
            format!("http://{origin_addr}/edge-absolute-form"),
            "/edge-absolute-form",
        ),
    ] {
        let req = format!(
            "GET {req_target} HTTP/1.1\r\n\
             Host: 127.0.0.1:{accel_port}\r\n\
             Proxy-Authorization: {basic_value}\r\n\
             Proxy-Connection: keep-alive\r\n\
             Proxy-Custom-Marker: must-be-stripped\r\n\
             X-End-To-End: preserved-edge\r\n\
             Connection: close\r\n\r\n"
        );
        let resp = http_get_raw(accel_proxy_addr, &req).await;
        let resp_text = String::from_utf8_lossy(&resp);
        assert!(
            resp_text.starts_with("HTTP/1.1 200 OK"),
            "expected 200 OK through authenticated 1-RTT Edge proxy for {expected_path}, got: {resp_text}"
        );
        assert!(
            resp_text.contains(r#"{"ok":true}"#),
            "expected origin JSON body for {expected_path}, got: {resp_text}"
        );
    }

    // Inspect EVERY request received by the origin server (including any hedged Edge legs).
    let requests = captured_requests.lock().unwrap().clone();
    for expected_path in [
        "/http-forward-standard",
        "/http-forward-mixedcase",
        "/http-connect-tunnel",
        "/edge-fetch-form",
        "/edge-absolute-form",
    ] {
        assert!(
            requests
                .iter()
                .any(|r| r.starts_with(&format!("GET {expected_path} HTTP/1.1"))),
            "expected origin to receive {expected_path}; captured: {requests:?}"
        );
    }

    // Verify legitimate end-to-end headers were preserved across both HTTP and Edge proxies.
    assert!(
        requests
            .iter()
            .any(|r| r.contains("/http-forward-standard")
                && r.contains("X-End-To-End: preserved-http")),
        "expected HTTP proxy to forward non-Proxy headers"
    );
    assert!(
        requests
            .iter()
            .any(|r| r.contains("/edge-fetch-form") && r.contains("X-End-To-End: preserved-edge")),
        "expected 1-RTT Edge proxy to forward non-Proxy headers"
    );

    // Assert NO Proxy-* header or credential bytes ever reached the origin on ANY request.
    for req in &requests {
        let lower = req.to_ascii_lowercase();
        assert!(
            !lower.contains("proxy-authorization"),
            "Proxy-Authorization leaked to origin:\n{req}"
        );
        assert!(
            !lower.contains("proxy-connection"),
            "Proxy-Connection leaked to origin:\n{req}"
        );
        assert!(
            !lower.contains("proxy-custom-marker"),
            "Proxy-* header leaked to origin:\n{req}"
        );
        assert!(
            !req.contains(&b64_token),
            "base64 proxy credential leaked to origin:\n{req}"
        );
        assert!(
            !req.contains(username),
            "proxy username leaked to origin:\n{req}"
        );
        assert!(
            !req.contains(password),
            "proxy password leaked to origin:\n{req}"
        );
        for line in req.lines().skip(1) {
            if line.is_empty() {
                break;
            }
            let header_name = line
                .split(':')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            assert!(
                !header_name.starts_with("proxy-"),
                "unexpected Proxy-* header `{line}` reached origin:\n{req}"
            );
        }
    }

    let _ = std::fs::remove_dir_all(&tmp);
}
