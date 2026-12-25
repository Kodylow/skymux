use crate::common::{free_addr, start_engine, start_test_origin, start_test_pool};
use skymux_client::{
    probe_http_via_edge_pinned, run_ab_probe_with_policy, run_ab_probe_with_policy_and_deadline,
    validate_egress_addrs, ClientListenConfig, ParsedProbeUrl, ProbeError,
};
use skymux_net::EgressPolicy;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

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
    start_engine(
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

    let parsed_divergent = ParsedProbeUrl {
        https: false,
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
    start_engine(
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
    start_engine(pool.clone(), listen).await;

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

#[tokio::test]
async fn speed_check_refuses_redirects_to_private_addresses_and_ends_on_time() {
    let policy = EgressPolicy {
        allow_loopback: true,
        ..EgressPolicy::default()
    };
    let (tmp, pool) = start_test_pool("probe-redirects", policy.clone()).await;
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = origin.local_addr().unwrap();
    let later_hits = Arc::new(AtomicUsize::new(0));
    tokio::spawn(async move {
        while let Ok((mut conn, _)) = origin.accept().await {
            let later_hits = later_hits.clone();
            tokio::spawn(async move {
                let mut request = [0u8; 2048];
                let read = conn.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]);
                let location = match request.split(' ').nth(1).unwrap_or("/") {
                    "/metadata" => "http://169.254.169.254/latest/meta-data/",
                    "/private-v4" => "http://10.0.0.1/secret",
                    "/private-v6" => "http://[fd00::1]/secret",
                    "/loop" => "/loop",
                    "/fine" => "/ok",
                    // The direct request gets its page, the one through SkyMux is redirected.
                    "/later" if later_hits.fetch_add(1, Ordering::Relaxed) > 0 => {
                        "http://169.254.169.254/latest/meta-data/"
                    }
                    "/trickle" => {
                        let head = b"HTTP/1.1 200 OK\r\nContent-Length: 10000\r\n\r\n";
                        let _ = conn.write_all(head).await;
                        while conn.write_all(b"a").await.is_ok() {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                        return;
                    }
                    _ => {
                        let page =
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
                        let _ = conn.write_all(page).await;
                        return;
                    }
                };
                let redirect = format!(
                    "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = conn.write_all(redirect.as_bytes()).await;
            });
        }
    });
    let (socks, accel) = (free_addr().await, free_addr().await);
    let listen = ClientListenConfig {
        socks_listen: socks.to_string(),
        http_listen: free_addr().await.to_string(),
        accel_listen: Some(accel.to_string()),
        control_listen: None,
        ..ClientListenConfig::default()
    };
    start_engine(pool.clone(), listen).await;

    let (socks, accel) = (socks.to_string(), accel.to_string());
    let check = |path: &str, limit: Duration| {
        let url = format!("http://{origin_addr}{path}");
        let (pool, policy, socks, accel) = (&pool, &policy, &socks, &accel);
        async move {
            let deadline = Instant::now() + limit;
            run_ab_probe_with_policy_and_deadline(
                pool,
                socks,
                Some(accel),
                &url,
                1,
                policy,
                deadline,
            )
            .await
        }
    };
    let enough = Duration::from_secs(20);
    for path in ["/metadata", "/private-v4", "/private-v6", "/loop", "/later"] {
        let refused = check(path, enough).await.unwrap_err();
        assert!(
            matches!(refused, ProbeError::Blocked(_)),
            "{path}: {refused}"
        );
    }
    let run = check("/fine", enough).await.unwrap();
    assert_eq!((run.baseline_direct.ok, run.skymux_socks_e2e.ok), (1, 1));

    let started = Instant::now();
    let slow = check("/trickle", Duration::from_millis(600)).await;
    assert!(matches!(slow, Err(ProbeError::Timeout(_))), "{slow:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
    let _ = std::fs::remove_dir_all(&tmp);
}
