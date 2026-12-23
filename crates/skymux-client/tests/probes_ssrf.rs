mod common;

use common::{
    free_addr, http_get_raw, percent_encode_url, start_test_origin, start_test_pool, status_line,
};
use skymux_client::{
    probe_http_via_edge_pinned, probe_http_via_socks_with_policy, run_ab_probe_with_policy,
    run_client_listeners, validate_egress_addrs, ClientListenConfig, ParsedProbeUrl, ProbeError,
    ProxyAuth,
};
use skymux_proto::EgressPolicy;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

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
async fn comparison_reports_a_relay_that_refuses_the_port_as_failed_not_fast() {
    let (origin_addr, _) = start_test_origin().await;
    let policy = EgressPolicy {
        allow_loopback: true,
        ..EgressPolicy::default()
    };
    // Like the default relay, which allows port 443 only.
    let relay_policy = EgressPolicy {
        allowed_ports: Some(vec![443]),
        ..policy.clone()
    };
    let (tmp, pool) = start_test_pool("probe-refused-port", relay_policy).await;
    let (socks, http) = (free_addr().await, free_addr().await);
    let listen = ClientListenConfig {
        socks_listen: socks.to_string(),
        http_listen: http.to_string(),
        accel_listen: None,
        control_listen: None,
        ..ClientListenConfig::default()
    };
    tokio::spawn(run_client_listeners(pool.clone(), listen));
    tokio::time::sleep(Duration::from_millis(250)).await;

    let run = run_ab_probe_with_policy(
        &pool,
        &socks.to_string(),
        None,
        &format!("http://{origin_addr}/nostore"),
        1,
        &policy,
    )
    .await
    .unwrap();
    assert_eq!(run.baseline_direct.ok, 1);
    assert_eq!(
        (run.skymux_socks_e2e.ok, run.skymux_socks_e2e.total),
        (0, 1)
    );
    assert!(run.skymux_socks_e2e.last_error.is_some());
    assert_eq!(run.socks_vs_direct_speedup, None);
    let _ = std::fs::remove_dir_all(&tmp);
}
