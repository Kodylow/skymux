use super::supervisor::{build_relay_args, is_off};
use super::*;
use crate::{free_port, wait_port};
use std::net::IpAddr;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

#[test]
fn preview_allowlist_and_favicon_rules() {
    let lan = IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 20));
    let loopback = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

    // PublicDeployment exposes only landing and health endpoints.
    assert_eq!(
        classify_preview_request("GET", "/"),
        RouteDecision::Forward {
            method: "GET",
            path: "/".to_string()
        }
    );
    assert_eq!(
        classify_preview_request("GET", "/health"),
        RouteDecision::Forward {
            method: "GET",
            path: "/health".to_string()
        }
    );
    assert_eq!(
        classify_preview_request("GET", "/favicon.ico"),
        RouteDecision::Favicon
    );
    for blocked in ["/status", "/metrics", "/diagnostics/bundle", "/proxy.pac"] {
        assert_eq!(
            classify_preview_request("GET", blocked),
            RouteDecision::Forbidden,
            "PublicDeployment must block {blocked}"
        );
    }
    assert_eq!(
        classify_preview_request("POST", "/diagnostics/probe?rounds=3"),
        RouteDecision::Forbidden
    );
    assert_eq!(
        classify_preview_request("GET", "http://example.com/"),
        RouteDecision::Forbidden
    );

    // DevPreview allows /status and fixed-target probe, but restricts /metrics and
    // /diagnostics/bundle to loopback or Bearer-authenticated callers.
    assert_eq!(
        classify_preview_request_for(
            "GET",
            "/status",
            PreviewExposure::DevPreview,
            lan,
            None,
            None
        ),
        RouteDecision::Forward {
            method: "GET",
            path: "/status".to_string()
        }
    );
    assert_eq!(
        classify_preview_request_for(
            "POST",
            "/diagnostics/probe?rounds=3",
            PreviewExposure::DevPreview,
            lan,
            None,
            None
        ),
        RouteDecision::Forward {
            method: "POST",
            path: "/diagnostics/probe?rounds=3".to_string()
        }
    );
    assert_eq!(
        classify_preview_request_for(
            "POST",
            "/diagnostics/probe?url=http://127.0.0.1",
            PreviewExposure::DevPreview,
            lan,
            None,
            None
        ),
        RouteDecision::Forbidden
    );
    assert_eq!(
        classify_preview_request_for(
            "GET",
            "/diagnostics/bundle",
            PreviewExposure::DevPreview,
            lan,
            None,
            None
        ),
        RouteDecision::Forbidden
    );
    assert_eq!(
        classify_preview_request_for(
            "GET",
            "/metrics",
            PreviewExposure::DevPreview,
            lan,
            None,
            None
        ),
        RouteDecision::Forbidden
    );
    assert_eq!(
        classify_preview_request_for(
            "GET",
            "/diagnostics/bundle",
            PreviewExposure::DevPreview,
            loopback,
            None,
            None
        ),
        RouteDecision::Forward {
            method: "GET",
            path: "/diagnostics/bundle".to_string()
        }
    );
    assert_eq!(
        classify_preview_request_for(
            "GET",
            "/diagnostics/bundle",
            PreviewExposure::DevPreview,
            lan,
            Some("preview-secret"),
            None
        ),
        RouteDecision::Unauthorized
    );
    assert_eq!(
        classify_preview_request_for(
            "GET",
            "/diagnostics/bundle",
            PreviewExposure::DevPreview,
            lan,
            Some("preview-secret"),
            Some("preview-secret")
        ),
        RouteDecision::Forward {
            method: "GET",
            path: "/diagnostics/bundle".to_string()
        }
    );
}

#[test]
fn mode_resolution_defaults_and_overrides() {
    assert_eq!(resolve_mode(None, false, false).unwrap(), RunMode::GeoDemo);
    assert_eq!(
        resolve_mode(Some("demo"), false, false).unwrap(),
        RunMode::Demo
    );
    assert_eq!(resolve_mode(None, true, true).unwrap(), RunMode::RelayWs);
    assert!(resolve_mode(Some("invalid"), false, false).is_err());
}

#[test]
fn relay_args_stay_blind_and_require_opt_in_for_edge() {
    let default_args = build_relay_args(8080, false, false);
    assert!(!default_args.iter().any(|arg| arg.contains("token")));
    assert!(!default_args.contains(&"--allow-edge-tls".to_string()));

    let opt_in_args = build_relay_args(8080, true, false);
    assert!(opt_in_args.contains(&"--allow-edge-tls".to_string()));
    assert!(!opt_in_args.contains(&"--express-pages".to_string()));
    assert!(build_relay_args(8080, false, true).contains(&"--express-pages".to_string()));
}

#[test]
fn express_is_off_for_every_word_that_the_relay_takes_as_no() {
    for word in ["", "0", "n", "no", "f", "False", " off "] {
        assert!(is_off(word), "{word:?}");
    }
    assert!(!is_off("true"));
}

#[tokio::test]
async fn preview_gateway_enforces_routes_and_shuts_down_cleanly() {
    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_port = up_listener.local_addr().unwrap().port();
    let up_task = tokio::spawn(async move {
        while let Ok((mut s, _)) = up_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf).await;
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}")
                    .await;
            });
        }
    });

    let gw_port = free_port().unwrap();
    let (tx, rx) = watch::channel(false);
    let addr = format!("127.0.0.1:{gw_port}");
    let gw_task = tokio::spawn(run_preview_gateway(
        addr,
        up_port,
        PreviewExposure::PublicDeployment,
        None,
        rx,
    ));
    assert!(wait_port(gw_port, Duration::from_secs(5)).await);

    let r_health =
        send_preview_req(gw_port, "GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    assert!(r_health.starts_with("HTTP/1.1 200 OK"));

    let r_fav = send_preview_req(
        gw_port,
        "GET /favicon.ico HTTP/1.1\r\nHost: localhost\r\n\r\n",
    )
    .await;
    assert!(r_fav.starts_with("HTTP/1.1 204 No Content"));

    let r_status =
        send_preview_req(gw_port, "GET /status HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    assert!(r_status.starts_with("HTTP/1.1 403 Forbidden"));

    let r_bundle = send_preview_req(
        gw_port,
        "GET /diagnostics/bundle HTTP/1.1\r\nHost: localhost\r\n\r\n",
    )
    .await;
    assert!(r_bundle.starts_with("HTTP/1.1 403 Forbidden"));

    let r_pac = send_preview_req(
        gw_port,
        "GET /proxy.pac HTTP/1.1\r\nHost: localhost\r\n\r\n",
    )
    .await;
    assert!(r_pac.starts_with("HTTP/1.1 403 Forbidden"));

    let r_custom = send_preview_req(
        gw_port,
        "POST /diagnostics/probe?url=http://127.0.0.1 HTTP/1.1\r\nHost: localhost\r\n\r\n",
    )
    .await;
    assert!(r_custom.starts_with("HTTP/1.1 403 Forbidden"));

    let _ = tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(3), gw_task)
        .await
        .unwrap();
    up_task.abort();
}

#[tokio::test]
async fn preview_gateway_enforces_and_forwards_control_token_auth() {
    let expected_token = "supervised-secret-token";
    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_port = up_listener.local_addr().unwrap().port();
    let up_task = tokio::spawn(async move {
        while let Ok((mut s, _)) = up_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let has_auth = req.lines().any(|l| {
                    l.eq_ignore_ascii_case(&format!("authorization: bearer {expected_token}"))
                });
                let resp = if has_auth || req.starts_with("GET /health ") {
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}"
                } else {
                    "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: 25\r\nConnection: close\r\n\r\n{\"error\":\"unauthorized\"}\n"
                };
                let _ = s.write_all(resp.as_bytes()).await;
            });
        }
    });

    let gw_port = free_port().unwrap();
    let (tx, rx) = watch::channel(false);
    let addr = format!("127.0.0.1:{gw_port}");
    let gw_task = tokio::spawn(run_preview_gateway(
        addr,
        up_port,
        PreviewExposure::DevPreview,
        Some(expected_token.to_string()),
        rx,
    ));
    assert!(wait_port(gw_port, Duration::from_secs(5)).await);

    let r_health =
        send_preview_req(gw_port, "GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    assert!(r_health.starts_with("HTTP/1.1 200 OK"));

    for path in ["/status", "/metrics", "/diagnostics/bundle"] {
        let unauth = send_preview_req(
            gw_port,
            &format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n"),
        )
        .await;
        assert!(
            unauth.starts_with("HTTP/1.1 401 Unauthorized"),
            "{path} without token must return 401, got: {unauth}"
        );

        let wrong = send_preview_req(
            gw_port,
            &format!(
                "GET {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer wrong\r\n\r\n"
            ),
        )
        .await;
        assert!(
            wrong.starts_with("HTTP/1.1 401 Unauthorized"),
            "{path} with wrong token must return 401, got: {wrong}"
        );

        let authed = send_preview_req(
            gw_port,
            &format!(
                "GET {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {expected_token}\r\n\r\n"
            ),
        )
        .await;
        assert!(
            authed.starts_with("HTTP/1.1 200 OK"),
            "{path} with valid token must forward and return 200, got: {authed}"
        );
    }

    let _ = tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(3), gw_task)
        .await
        .unwrap();
    up_task.abort();
}

fn assert_strict_security_headers(resp: &str, context: &str) {
    assert!(
        resp.contains("X-Content-Type-Options: nosniff\r\n"),
        "{context}: missing X-Content-Type-Options: nosniff in:\n{resp}"
    );
    assert!(
        resp.contains("X-Frame-Options: DENY\r\n"),
        "{context}: missing X-Frame-Options: DENY in:\n{resp}"
    );
    assert!(
        resp.contains("Referrer-Policy: no-referrer\r\n"),
        "{context}: missing Referrer-Policy: no-referrer in:\n{resp}"
    );
    assert!(
        resp.contains("Cache-Control: no-store\r\n"),
        "{context}: missing Cache-Control: no-store in:\n{resp}"
    );
    assert!(
        resp.contains("Content-Security-Policy: default-src 'none';"),
        "{context}: missing Content-Security-Policy in:\n{resp}"
    );
}

async fn send_preview_req(port: u16, req: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    out
}

#[tokio::test]
async fn preview_gateway_blocks_dns_rebinding_and_csrf_and_sets_strict_headers() {
    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_port = up_listener.local_addr().unwrap().port();
    let up_task = tokio::spawn(async move {
        while let Ok((mut s, _)) = up_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                // Intentionally omit security headers on upstream to verify gateway injects them.
                let resp = if req.starts_with("GET / ") {
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: 12\r\nConnection: close\r\n\r\n<h1>Deck</h1>"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}"
                };
                let _ = s.write_all(resp.as_bytes()).await;
            });
        }
    });

    let gw_port = free_port().unwrap();
    let (tx, rx) = watch::channel(false);
    let addr = format!("127.0.0.1:{gw_port}");
    let cfg = PreviewGatewayConfig {
        allowed_hosts: vec!["my-app.replit.dev".to_string()],
        ..PreviewGatewayConfig::default()
    };
    let gw_task = tokio::spawn(run_preview_gateway_with_config(
        addr,
        up_port,
        PreviewExposure::DevPreview,
        None,
        cfg,
        rx,
    ));
    assert!(wait_port(gw_port, Duration::from_secs(5)).await);

    // 1. DNS-rebinding Host headers must be rejected with 403 + strict security headers
    for bad_req in [
        "GET /health HTTP/1.1\r\nHost: evil.com\r\n\r\n",
        "GET /status HTTP/1.1\r\nHost: evil.com:8080\r\n\r\n",
        "GET / HTTP/1.1\r\nHost: 169.254.169.254\r\n\r\n",
        "GET /health HTTP/1.1\r\nHost: attacker.replit.dev\r\n\r\n",
        "GET /health HTTP/1.1\r\n\r\n",
        "GET /health HTTP/1.1\r\nHost: localhost\r\nHost: evil.com\r\n\r\n",
    ] {
        let resp = send_preview_req(gw_port, bad_req).await;
        assert!(
            resp.starts_with("HTTP/1.1 403 Forbidden"),
            "expected 403 for untrusted Host request {bad_req:?}, got:\n{resp}"
        );
        assert_strict_security_headers(&resp, "untrusted host 403");
    }

    // 2. Trusted Hosts succeed and receive strict security headers (injected by gateway)
    for (req, label) in [
        ("GET / HTTP/1.1\r\nHost: localhost\r\n\r\n", "html /"),
        (
            "GET /health HTTP/1.1\r\nHost: my-app.replit.dev\r\n\r\n",
            "configured replit host",
        ),
        (
            "GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            "favicon 204",
        ),
    ] {
        let resp = send_preview_req(gw_port, req).await;
        assert!(
            resp.starts_with("HTTP/1.1 200 OK") || resp.starts_with("HTTP/1.1 204 No Content"),
            "expected 200/204 for {label}, got:\n{resp}"
        );
        assert_strict_security_headers(&resp, label);
    }

    // 3. Cross-site Origin and Sec-Fetch-Site headers are blocked on sensitive routes
    let bad_csrf_reqs = [
        format!(
            "GET /status HTTP/1.1\r\nHost: 127.0.0.1:{gw_port}\r\nOrigin: https://evil.com\r\n\r\n"
        ),
        format!("GET /status HTTP/1.1\r\nHost: 127.0.0.1:{gw_port}\r\nOrigin: null\r\n\r\n"),
        format!(
            "GET /status HTTP/1.1\r\nHost: 127.0.0.1:{gw_port}\r\nOrigin: http://127.0.0.1:9999\r\n\r\n"
        ),
        format!(
            "GET /diagnostics/bundle HTTP/1.1\r\nHost: 127.0.0.1:{gw_port}\r\nSec-Fetch-Site: cross-site\r\n\r\n"
        ),
        format!(
            "POST /diagnostics/probe?rounds=3 HTTP/1.1\r\nHost: 127.0.0.1:{gw_port}\r\nSec-Fetch-Site: same-site\r\n\r\n"
        ),
    ];
    for req in &bad_csrf_reqs {
        let resp = send_preview_req(gw_port, req).await;
        assert!(
            resp.starts_with("HTTP/1.1 403 Forbidden"),
            "expected 403 for cross-site request {req:?}, got:\n{resp}"
        );
        assert_strict_security_headers(&resp, "csrf 403");
    }

    // 4. Same-origin Origin + Sec-Fetch-Site succeeds on sensitive routes
    let ok_same_origin = send_preview_req(
        gw_port,
        &format!(
            "POST /diagnostics/probe?rounds=3 HTTP/1.1\r\nHost: 127.0.0.1:{gw_port}\r\nOrigin: http://127.0.0.1:{gw_port}\r\nSec-Fetch-Site: same-origin\r\n\r\n"
        ),
    )
    .await;
    assert!(
        ok_same_origin.starts_with("HTTP/1.1 200 OK"),
        "expected 200 for same-origin POST probe, got:\n{ok_same_origin}"
    );
    assert_strict_security_headers(&ok_same_origin, "same-origin probe 200");

    let ok_replit_origin = send_preview_req(
        gw_port,
        "GET /status HTTP/1.1\r\nHost: my-app.replit.dev\r\nOrigin: https://my-app.replit.dev\r\nSec-Fetch-Site: same-origin\r\n\r\n",
    )
    .await;
    assert!(
        ok_replit_origin.starts_with("HTTP/1.1 200 OK"),
        "expected 200 for configured Replit host same-origin /status, got:\n{ok_replit_origin}"
    );
    assert_strict_security_headers(&ok_replit_origin, "replit same-origin 200");

    let _ = tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(3), gw_task)
        .await
        .unwrap();
    up_task.abort();
}

#[tokio::test]
async fn preview_gateway_enforces_per_ip_rate_limit_and_concurrent_connection_cap() {
    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_port = up_listener.local_addr().unwrap().port();
    let up_task = tokio::spawn(async move {
        while let Ok((mut s, _)) = up_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf).await;
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}")
                    .await;
            });
        }
    });

    // Part 1: Per-IP rate limit rejects burst floods with 429 + strict security headers
    let rl_port = free_port().unwrap();
    let (rl_tx, rl_rx) = watch::channel(false);
    let rl_addr = format!("127.0.0.1:{rl_port}");
    let rl_cfg = PreviewGatewayConfig {
        rate_limit_max_requests: 3,
        rate_limit_window: Duration::from_secs(10),
        ..PreviewGatewayConfig::default()
    };
    let rl_task = tokio::spawn(run_preview_gateway_with_config(
        rl_addr,
        up_port,
        PreviewExposure::DevPreview,
        None,
        rl_cfg,
        rl_rx,
    ));
    assert!(wait_port(rl_port, Duration::from_secs(5)).await);

    for i in 0..3 {
        let resp =
            send_preview_req(rl_port, "GET /status HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert!(
            resp.starts_with("HTTP/1.1 200 OK"),
            "request #{i} should succeed, got:\n{resp}"
        );
    }
    let limited =
        send_preview_req(rl_port, "GET /status HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    assert!(
        limited.starts_with("HTTP/1.1 429 Too Many Requests"),
        "4th burst request must be rate-limited with 429, got:\n{limited}"
    );
    assert!(limited.contains("Retry-After: "));
    assert_strict_security_headers(&limited, "rate-limited 429");

    let _ = rl_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(3), rl_task)
        .await
        .unwrap();

    // Part 2: Global concurrent connection cap rejects excess connections with 503 without starving
    let cap_port = free_port().unwrap();
    let (cap_tx, cap_rx) = watch::channel(false);
    let cap_addr = format!("127.0.0.1:{cap_port}");
    let cap_cfg = PreviewGatewayConfig {
        max_concurrent_connections: 2,
        read_timeout: Duration::from_secs(2),
        ..PreviewGatewayConfig::default()
    };
    let cap_task = tokio::spawn(run_preview_gateway_with_config(
        cap_addr,
        up_port,
        PreviewExposure::DevPreview,
        None,
        cap_cfg,
        cap_rx,
    ));
    assert!(wait_port(cap_port, Duration::from_secs(5)).await);

    // Hold 2 idle connections open to saturate max_concurrent_connections=2
    let hold1 = TcpStream::connect(("127.0.0.1", cap_port)).await.unwrap();
    let hold2 = TcpStream::connect(("127.0.0.1", cap_port)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let overflow =
        send_preview_req(cap_port, "GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    assert!(
        overflow.starts_with("HTTP/1.1 503 Service Unavailable"),
        "3rd concurrent connection must be rejected with 503, got:\n{overflow}"
    );
    assert_strict_security_headers(&overflow, "conn-cap 503");

    // Releasing held connections restores capacity immediately
    drop(hold1);
    drop(hold2);
    tokio::time::sleep(Duration::from_millis(50)).await;

    let recovered =
        send_preview_req(cap_port, "GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    assert!(
        recovered.starts_with("HTTP/1.1 200 OK"),
        "gateway should recover after held connections close, got:\n{recovered}"
    );

    let _ = cap_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(3), cap_task)
        .await
        .unwrap();
    up_task.abort();
}
