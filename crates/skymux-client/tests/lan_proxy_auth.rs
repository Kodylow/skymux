mod common;

use common::{
    free_addr, http_get_raw, percent_encode_url, start_header_inspecting_origin, start_test_origin,
    start_test_pool, status_line,
};
use skymux_client::{
    probe_http_via_edge_pinned, run_client_listeners, ClientListenConfig, ParsedProbeUrl,
    ProbeError, ProxyAuth,
};
use skymux_core::{CarrierPool, PoolConfig};
use skymux_proto::{
    build_client_tls_config, build_server_tls_config, generate_mtls_pki, EgressPolicy,
};
use skymux_relay::{run_relay, RelayConfig};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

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
