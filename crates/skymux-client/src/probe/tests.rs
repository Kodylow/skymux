use crate::config::DEFAULT_PROBE_URL;
use crate::probe::fetch::{fetch, full_handshake_config, PUBLIC_TLS};
use crate::probe::runners::{normalize_local_probe_addr, probe_http_direct_with_policy};
use crate::probe::url::{
    parse_probe_query, parse_probe_url, resolve_and_validate_probe_target,
    resolve_and_validate_probe_target_with_resolver, validate_egress_addrs,
};
use crate::probe::ProbeError;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::CertificateDer;
use skymux_proto::{build_https_server_tls_config, generate_mtls_pki, EgressPolicy};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[test]
fn probe_url_parser_handles_valid_and_malicious_inputs() {
    let p = parse_probe_url("http://1.1.1.1/cdn-cgi/trace").unwrap();
    assert_eq!(p.host, "1.1.1.1");
    assert_eq!(p.port, 80);
    assert_eq!(p.path, "/cdn-cgi/trace");

    let v6 = parse_probe_url("http://[2606:4700:4700::1111]:8080/ping?a=1").unwrap();
    assert_eq!(v6.host, "2606:4700:4700::1111");
    assert_eq!(v6.port, 8080);
    assert_eq!(v6.path, "/ping?a=1");
    assert_eq!(
        v6.canonical_url(),
        "http://[2606:4700:4700::1111]:8080/ping?a=1"
    );

    let secure = parse_probe_url("HTTPS://1.1.1.1").unwrap();
    assert_eq!((secure.https, secure.port), (true, 443));
    assert_eq!(secure.host_header(), "1.1.1.1");
    assert!(parse_probe_url("ftp://1.1.1.1/").is_err());
    assert!(parse_probe_url("file:///etc/passwd").is_err());
    assert!(parse_probe_url("http://1.1.1.1@127.0.0.1/").is_err());
    assert!(parse_probe_url("http://1.1.1.1:0/").is_err());
    assert!(parse_probe_url("http://1.1.1.1/a\r\nX-Injected: 1").is_err());
    assert!(parse_probe_url("http://::1/").is_err());
}

#[tokio::test]
async fn egress_policy_rejects_loopback_metadata_and_private_v4_v6() {
    let policy = EgressPolicy::default();
    let blocked_urls = [
        // Loopback IPv4 & IPv6 & localhost
        "http://127.0.0.1/",
        "https://127.0.0.1/",
        "http://127.0.0.2:8080/secret",
        "http://localhost/status",
        "http://sub.localhost/status",
        "http://[::1]/",
        "http://[::ffff:127.0.0.1]/",
        // Cloud metadata & link-local
        "http://169.254.169.254/latest/meta-data/",
        "http://[::ffff:169.254.169.254]/latest/meta-data/",
        "http://[fd00:ec2::254]/latest/meta-data/",
        "http://100.100.100.200/latest/meta-data/",
        // Private IPv4 & CGNAT & unspecified
        "http://10.0.0.1/",
        "http://172.16.0.1/",
        "http://192.168.1.1/",
        "http://100.64.0.1/",
        "http://0.0.0.0/",
        // Private IPv6 ULA, link-local, unspecified, IPv4-mapped private
        "http://[fc00::1]/",
        "http://[fd12:3456::1]/",
        "http://[fe80::1]/",
        "http://[::]/",
        "http://[::ffff:10.0.0.1]/",
        "http://[::ffff:192.168.1.1]/",
    ];

    for url in blocked_urls {
        let parsed = parse_probe_url(url).unwrap_or_else(|e| panic!("parse {url}: {e}"));
        let res = resolve_and_validate_probe_target(&parsed, &policy).await;
        assert!(
            matches!(res, Err(ProbeError::Blocked(_))),
            "expected {url} to be blocked, got {res:?}"
        );
    }

    // Public IPv4 and IPv6 literals remain allowed
    for ok_url in [
        "http://1.1.1.1/cdn-cgi/trace",
        "http://[2606:4700:4700::1111]/",
    ] {
        let parsed = parse_probe_url(ok_url).unwrap();
        let res = resolve_and_validate_probe_target(&parsed, &policy).await;
        assert!(res.is_ok(), "expected {ok_url} to be allowed, got {res:?}");
    }
}

#[test]
fn validate_egress_addrs_blocks_private_loopback_and_mixed_dns() {
    let policy = EgressPolicy::default();
    assert!(matches!(
        validate_egress_addrs(&policy, &[]),
        Err(ProbeError::Internal(_))
    ));

    let public_v4: SocketAddr = "1.1.1.1:80".parse().unwrap();
    let public_v4_alt: SocketAddr = "93.184.216.34:80".parse().unwrap();
    let public_v6: SocketAddr = "[2606:4700:4700::1111]:80".parse().unwrap();

    // Single-record and dual-stack all-public DNS responses are allowed.
    assert!(validate_egress_addrs(&policy, &[public_v4]).is_ok());
    assert!(validate_egress_addrs(&policy, &[public_v6]).is_ok());
    assert!(validate_egress_addrs(&policy, &[public_v4, public_v6]).is_ok());

    // Mixed public + loopback, metadata, or private IPv4/IPv6 records must be rejected
    // regardless of position in the DNS answer list.
    let blocked_addrs: &[&str] = &[
        // Loopback IPv4, IPv6, and IPv4-mapped IPv6
        "127.0.0.1:80",
        "127.0.0.2:80",
        "[::1]:80",
        "[::ffff:127.0.0.1]:80",
        // Cloud metadata & link-local (IPv4, IPv6, IPv4-mapped)
        "169.254.169.254:80",
        "[::ffff:169.254.169.254]:80",
        "[fd00:ec2::254]:80",
        "100.100.100.200:80",
        // Private IPv4 (RFC1918, CGNAT, unspecified)
        "10.0.0.1:80",
        "172.16.0.1:80",
        "192.168.1.1:80",
        "100.64.0.1:80",
        "0.0.0.0:80",
        // Private IPv6 (ULA, link-local, unspecified, IPv4-mapped private)
        "[fc00::1]:80",
        "[fd12:3456::1]:80",
        "[fe80::1]:80",
        "[::]:80",
        "[::ffff:10.0.0.1]:80",
        "[::ffff:192.168.1.1]:80",
    ];

    for blocked_str in blocked_addrs {
        let blocked: SocketAddr = blocked_str.parse().unwrap();
        let cases = [
            vec![public_v4, blocked],
            vec![blocked, public_v4],
            vec![public_v6, blocked],
            vec![public_v4_alt, blocked, public_v6],
        ];
        for addrs in cases {
            let res = validate_egress_addrs(&policy, &addrs);
            assert!(
                matches!(res, Err(ProbeError::Blocked(_))),
                "expected mixed DNS response {addrs:?} to be blocked, got {res:?}"
            );
        }
    }

    // Loopback-only relaxation still rejects mixed public + metadata/private addresses.
    let loopback_only = EgressPolicy {
        allow_loopback: true,
        allow_private: false,
        allowed_ports: None,
    };
    assert!(validate_egress_addrs(
        &loopback_only,
        &[public_v4, "127.0.0.1:80".parse().unwrap()]
    )
    .is_ok());
    assert!(
        validate_egress_addrs(&loopback_only, &[public_v6, "[::1]:80".parse().unwrap()]).is_ok()
    );
    assert!(matches!(
        validate_egress_addrs(
            &loopback_only,
            &[public_v4, "169.254.169.254:80".parse().unwrap()]
        ),
        Err(ProbeError::Blocked(_))
    ));
    assert!(matches!(
        validate_egress_addrs(
            &loopback_only,
            &[public_v6, "[fd00::1]:80".parse().unwrap()]
        ),
        Err(ProbeError::Blocked(_))
    ));

    // Port restrictions apply to every address in a multi-record list.
    let port_80_only = EgressPolicy {
        allow_loopback: false,
        allow_private: false,
        allowed_ports: Some(vec![80]),
    };
    assert!(validate_egress_addrs(&port_80_only, &[public_v4, public_v6]).is_ok());
    assert!(matches!(
        validate_egress_addrs(
            &port_80_only,
            &[public_v4, "93.184.216.34:8080".parse().unwrap()]
        ),
        Err(ProbeError::Blocked(_))
    ));
}

#[tokio::test]
async fn resolve_and_validate_probe_target_blocks_mixed_dns_records_deterministically() {
    let policy = EgressPolicy::default();
    let deadline = Instant::now() + Duration::from_secs(5);
    let parsed = parse_probe_url("http://dual-stack.example.test/status").unwrap();

    // All-public dual-stack resolution succeeds and preserves returned addresses.
    let public_addrs: Vec<SocketAddr> = vec![
        "1.1.1.1:80".parse().unwrap(),
        "[2606:4700:4700::1111]:80".parse().unwrap(),
    ];
    let expected = public_addrs.clone();
    let resolved = resolve_and_validate_probe_target_with_resolver(
        &parsed,
        &policy,
        deadline,
        move |_host, _port| async move { Ok(public_addrs) },
    )
    .await
    .expect("all-public dual-stack response should be allowed");
    assert_eq!(resolved, expected);

    // Mixed public + blocked responses (loopback, metadata, private IPv4/IPv6) are rejected.
    let mixed_cases: &[(&str, &[&str])] = &[
        ("public-v4 + loopback-v4", &["1.1.1.1:80", "127.0.0.1:80"]),
        ("public-v4 + loopback-v6", &["1.1.1.1:80", "[::1]:80"]),
        (
            "public-v6 + mapped-loopback",
            &["[2606:4700:4700::1111]:80", "[::ffff:127.0.0.1]:80"],
        ),
        (
            "public-v4 + metadata-v4",
            &["1.1.1.1:80", "169.254.169.254:80"],
        ),
        (
            "public-v4 + metadata-v6",
            &["1.1.1.1:80", "[fd00:ec2::254]:80"],
        ),
        (
            "public-v6 + private-v4",
            &["[2606:4700:4700::1111]:80", "10.0.0.1:80"],
        ),
        (
            "public-v4 + private-v6-ula",
            &["1.1.1.1:80", "[fd12:3456::1]:80"],
        ),
        (
            "public-v4 + private-v6-link-local",
            &["1.1.1.1:80", "[fe80::1]:80"],
        ),
        ("public-v4 + cgnat", &["93.184.216.34:80", "100.64.0.1:80"]),
    ];

    for (label, raw_addrs) in mixed_cases {
        let addrs: Vec<SocketAddr> = raw_addrs.iter().map(|s| s.parse().unwrap()).collect();
        let res = resolve_and_validate_probe_target_with_resolver(
            &parsed,
            &policy,
            deadline,
            move |_host, _port| async move { Ok(addrs) },
        )
        .await;
        assert!(
            matches!(res, Err(ProbeError::Blocked(_))),
            "case {label}: expected ProbeError::Blocked, got {res:?}"
        );
    }

    // Empty DNS response returns ProbeError::Internal.
    let empty_res = resolve_and_validate_probe_target_with_resolver(
        &parsed,
        &policy,
        deadline,
        |_host, _port| async move { Ok(Vec::new()) },
    )
    .await;
    assert!(matches!(empty_res, Err(ProbeError::Internal(_))));

    // Localhost hostnames are blocked before invoking the resolver.
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_bg = calls.clone();
    let localhost_parsed = parse_probe_url("http://sub.localhost/status").unwrap();
    let localhost_res = resolve_and_validate_probe_target_with_resolver(
        &localhost_parsed,
        &policy,
        deadline,
        move |_host, _port| async move {
            calls_bg.fetch_add(1, Ordering::SeqCst);
            Ok(vec!["1.1.1.1:80".parse().unwrap()])
        },
    )
    .await;
    assert!(matches!(localhost_res, Err(ProbeError::Blocked(_))));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "localhost must be rejected before DNS resolution"
    );
}

#[tokio::test]
async fn probe_http_direct_with_policy_blocks_ssrf_targets_without_connecting() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = hits.clone();
    let accept_task = tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            hits_bg.fetch_add(1, Ordering::SeqCst);
            let _ = s
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await;
        }
    });

    let policy = EgressPolicy::default();
    let deadline = Instant::now() + Duration::from_secs(10);
    let parsed = parse_probe_url(&format!("http://127.0.0.1:{}/", addr.port())).unwrap();
    let res = probe_http_direct_with_policy(&parsed, &policy, deadline).await;
    assert!(
        matches!(res, Err(ProbeError::Blocked(_))),
        "loopback direct probe must be blocked, got: {res:?}"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "blocked direct probe must never connect to loopback target"
    );

    accept_task.abort();
}

#[test]
fn probe_query_rejects_excessive_and_invalid_rounds() {
    assert_eq!(
        parse_probe_query(None).unwrap(),
        (DEFAULT_PROBE_URL.to_string(), 3)
    );
    assert_eq!(
        parse_probe_query(Some("rounds=5")).unwrap(),
        (DEFAULT_PROBE_URL.to_string(), 5)
    );
    assert!(matches!(
        parse_probe_query(Some("rounds=0")),
        Err(ProbeError::BadRequest(_))
    ));
    assert!(matches!(
        parse_probe_query(Some("rounds=6")),
        Err(ProbeError::BadRequest(_))
    ));
    assert!(matches!(
        parse_probe_query(Some("rounds=999")),
        Err(ProbeError::BadRequest(_))
    ));
    assert!(matches!(
        parse_probe_query(Some("rounds=abc")),
        Err(ProbeError::BadRequest(_))
    ));
    assert!(matches!(
        parse_probe_query(Some("url=http%3A%2F%2F1.1.1.1%2Fok&rounds=2")),
        Ok((ref u, 2)) if u == "http://1.1.1.1/ok"
    ));
}

#[test]
fn redirect_resolution_handles_relative_and_blocks_bad_schemes() {
    let base = parse_probe_url("http://1.1.1.1/a/b").unwrap();
    assert_eq!(
        base.resolve_redirect("/next").unwrap().canonical_url(),
        "http://1.1.1.1/next"
    );
    assert_eq!(
        base.resolve_redirect("c").unwrap().canonical_url(),
        "http://1.1.1.1/a/c"
    );
    assert_eq!(
        base.resolve_redirect("http://169.254.169.254/latest/meta-data/")
            .unwrap()
            .canonical_url(),
        "http://169.254.169.254/latest/meta-data/"
    );
    assert!(matches!(
        base.resolve_redirect("file:///etc/passwd"),
        Err(ProbeError::Blocked(_))
    ));
    let secure = base.resolve_redirect("https://1.1.1.1/x").unwrap();
    assert_eq!(secure.canonical_url(), "https://1.1.1.1/x");
    for (location, want) in [
        ("/y", "https://1.1.1.1/y"),
        ("//1.0.0.1/z", "https://1.0.0.1/z"),
    ] {
        let next = secure.resolve_redirect(location).unwrap();
        assert_eq!(next.canonical_url(), want);
    }
    assert!(matches!(
        secure.resolve_redirect("http://1.1.1.1/"),
        Err(ProbeError::Blocked(_))
    ));
}

#[test]
fn normalize_local_probe_addr_rewrites_ipv4_and_ipv6_wildcards() {
    assert_eq!(normalize_local_probe_addr("0.0.0.0:1080"), "127.0.0.1:1080");
    assert_eq!(normalize_local_probe_addr("[::]:1080"), "[::1]:1080");
    assert_eq!(
        normalize_local_probe_addr("[0:0:0:0:0:0:0:0]:8081"),
        "[::1]:8081"
    );
    assert_eq!(
        normalize_local_probe_addr("127.0.0.1:1080"),
        "127.0.0.1:1080"
    );
    assert_eq!(normalize_local_probe_addr("[::1]:8081"), "[::1]:8081");
    assert_eq!(
        normalize_local_probe_addr("192.168.1.50:1080"),
        "192.168.1.50:1080"
    );
    assert_eq!(
        normalize_local_probe_addr("[2001:db8::1]:8081"),
        "[2001:db8::1]:8081"
    );
    assert_eq!(
        normalize_local_probe_addr("localhost:1080"),
        "localhost:1080"
    );
}

#[tokio::test]
async fn probe_counts_only_whole_200_responses_as_success() {
    const HEAD: &str = "HTTP/1.1 200 OK\r\n";
    let policy = EgressPolicy {
        allow_loopback: true,
        ..EgressPolicy::default()
    };
    for (response, want_ok) in [
        (format!("{HEAD}Content-Length: 2\r\n\r\nok"), true),
        (format!("{HEAD}\r\nuntil close"), true),
        (
            format!("{HEAD}Transfer-Encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n"),
            true,
        ),
        (String::new(), false),
        (format!("{HEAD}Content-Length: 9\r\n\r\nok"), false),
        (
            format!("{HEAD}Transfer-Encoding: chunked\r\n\r\n2\r\nok\r\n"),
            false,
        ),
        (HEAD.to_string(), false),
        (
            "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n".to_string(),
            false,
        ),
        ("not http\r\n\r\n".to_string(), false),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let reply = response.clone();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = s.read(&mut [0u8; 1024]).await;
            s.write_all(reply.as_bytes()).await.unwrap();
        });
        let parsed = parse_probe_url(&format!("http://{addr}/")).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let res = probe_http_direct_with_policy(&parsed, &policy, deadline).await;
        match res {
            Ok(n) => assert!(want_ok && n == response.len(), "{response:?} gave {n}"),
            Err(ProbeError::Internal(_)) => assert!(!want_ok, "{response:?} failed"),
            Err(e) => panic!("{response:?} gave {e:?}"),
        }
    }
}

#[tokio::test]
async fn https_fetch_checks_the_certificate_and_spots_a_cut_off_page() {
    let dir = std::env::temp_dir().join(format!("skymux-probe-tls-{}", std::process::id()));
    generate_mtls_pki(&dir, &["127.0.0.1".to_string()]).unwrap();
    let server_tls =
        build_https_server_tls_config(&dir.join("relay.crt"), &dir.join("relay.key")).unwrap();
    let mut roots = rustls::RootCertStore::empty();
    for cert in CertificateDer::pem_file_iter(dir.join("ca.crt")).unwrap() {
        roots.add(cert.unwrap()).unwrap();
    }
    let trusted = Arc::new(full_handshake_config(roots));
    let _ = std::fs::remove_dir_all(&dir);

    const SIZED: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
    const UNSIZED: &str = "HTTP/1.1 200 OK\r\n\r\nok";
    for (tls, reply, clean_close, want_ok) in [
        (&trusted, SIZED, true, true),
        (&trusted, SIZED, false, true),
        (&trusted, UNSIZED, true, true),
        (&trusted, UNSIZED, false, false),
        (&*PUBLIC_TLS, SIZED, true, false),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(server_tls.clone());
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let Ok(mut s) = acceptor.accept(tcp).await else {
                return;
            };
            let _ = s.read(&mut [0u8; 1024]).await;
            s.write_all(reply.as_bytes()).await.unwrap();
            s.flush().await.unwrap();
            if clean_close {
                s.shutdown().await.unwrap();
            }
        });
        let url = parse_probe_url(&format!("https://{addr}/")).unwrap();
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let res = fetch(tcp, &url, tls, deadline).await;
        let res = res.and_then(|r| r.require_success());
        assert_eq!(res.is_ok(), want_ok, "{reply:?} {clean_close} gave {res:?}");
    }
}
