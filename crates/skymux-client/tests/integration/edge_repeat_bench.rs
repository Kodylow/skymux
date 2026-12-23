//! Repeat-visit benchmark for the opt-in 1-RTT edge gateway.
//!
//! Two simulated links sit in series: a 600 ms / 2.5 Mbps satellite hop between client and relay,
//! and a 40 ms / 200 Mbps terrestrial hop between relay and an HTTPS origin.
//!
//! ```text
//! cargo test --release -p skymux-client --test integration edge_repeat_bench -- --ignored --nocapture
//! ```

use crate::common::{free_addr, http_get_raw, status_line};
use skymux_client::{run_client_listeners, ClientListenConfig};
use skymux_core::{CarrierPool, PoolConfig};
use skymux_eval::geo_sim::{GeoLinkSimulator, LinkProfile};
use skymux_proto::{
    build_client_tls_config, build_server_tls_config, generate_mtls_pki, EgressPolicy,
};
use skymux_relay::{run_relay, RelayConfig};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

const LAST_MODIFIED: &str = "Sun, 01 Nov 2026 00:00:00 GMT";
const FAR_FUTURE: &str = "Fri, 01 Jan 2100 00:00:00 GMT";

#[derive(Default)]
struct OriginStats {
    connections: AtomicUsize,
    requests: AtomicUsize,
}

impl OriginStats {
    fn snapshot(&self) -> (usize, usize) {
        (
            self.connections.load(Ordering::Relaxed),
            self.requests.load(Ordering::Relaxed),
        )
    }
}

/// 32 KiB of script-like text: distinct per path, and compressible the way real assets are.
fn asset_body(path: &str) -> String {
    let mut seed = path.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    });
    let mut out = String::with_capacity(33 * 1024);
    while out.len() < 32 * 1024 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        out.push_str(&format!(
            "function f{:x}(a,b){{return a.get({})+b[\"{:x}\"];}}\n",
            seed & 0xff_ffff,
            seed >> 52,
            (seed >> 24) & 0xffff_ffff
        ));
    }
    out
}

fn cache_headers(path: &str) -> String {
    let etag = "ETag: \"v1\"\r\n";
    match path.split('/').nth(1).unwrap_or("") {
        "maxage" => "Cache-Control: public, max-age=600\r\n".to_string(),
        "vary" => "Cache-Control: max-age=600\r\nVary: Accept-Encoding\r\n".to_string(),
        "expires" => format!("Expires: {FAR_FUTURE}\r\n"),
        "lastmod" => format!("Last-Modified: {LAST_MODIFIED}\r\n"),
        "etag" => format!("Cache-Control: no-cache\r\n{etag}"),
        _ => "Cache-Control: no-store\r\n".to_string(),
    }
}

/// Keep-alive HTTPS origin that honours `Connection: close` and `If-None-Match`.
async fn start_https_origin(pki: &Path) -> (SocketAddr, Arc<OriginStats>) {
    let certs = rustls_pemfile_certs(&pki.join("relay.crt"));
    let key = rustls_pki_types::pem::PemObject::from_pem_file(pki.join("relay.key")).unwrap();
    let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(certs, key)
    .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stats = Arc::new(OriginStats::default());
    let stats_bg = stats.clone();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let _ = tcp.set_nodelay(true);
            let (acceptor, stats) = (acceptor.clone(), stats_bg.clone());
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(tcp).await else {
                    return;
                };
                stats.connections.fetch_add(1, Ordering::Relaxed);
                let mut io = BufReader::new(tls);
                loop {
                    let mut head = String::new();
                    while !head.ends_with("\r\n\r\n") {
                        match io.read_line(&mut head).await {
                            Ok(n) if n > 0 => {}
                            _ => return,
                        }
                    }
                    stats.requests.fetch_add(1, Ordering::Relaxed);
                    let lower = head.to_ascii_lowercase();
                    let path = head.split(' ').nth(1).unwrap_or("/").to_string();
                    let close = lower.contains("connection: close");
                    let conn = if close { "Connection: close\r\n" } else { "" };
                    let meta = cache_headers(&path);
                    let resp = if lower.contains("if-none-match: \"v1\"") {
                        format!("HTTP/1.1 304 Not Modified\r\n{meta}{conn}\r\n")
                    } else {
                        let body = if path.starts_with("/api") {
                            "{\"ok\":true}".to_string()
                        } else {
                            asset_body(&path)
                        };
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/javascript\r\n{meta}{conn}Content-Length: {}\r\n\r\n{body}",
                            body.len()
                        )
                    };
                    if io.write_all(resp.as_bytes()).await.is_err() || io.flush().await.is_err() {
                        return;
                    }
                    if close {
                        let _ = io.shutdown().await;
                        return;
                    }
                }
            });
        }
    });
    (addr, stats)
}

fn rustls_pemfile_certs(path: &Path) -> Vec<rustls_pki_types::CertificateDer<'static>> {
    use rustls_pki_types::pem::PemObject;
    rustls_pki_types::CertificateDer::pem_file_iter(path)
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

async fn fetch(accel: SocketAddr, url: String) -> f64 {
    let t0 = Instant::now();
    let resp = http_get_raw(
        accel,
        &format!(
            "GET /fetch?url={url} HTTP/1.1\r\nHost: localhost\r\nUser-Agent: bench\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(status_line(&resp), "HTTP/1.1 200 OK", "{url}");
    t0.elapsed().as_secs_f64() * 1000.0
}

/// Fetch all URLs concurrently and return the wall time in milliseconds.
async fn load(accel: SocketAddr, urls: &[String]) -> f64 {
    let t0 = Instant::now();
    let tasks: Vec<_> = urls
        .iter()
        .map(|u| tokio::spawn(fetch(accel, u.clone())))
        .collect();
    for t in tasks {
        t.await.unwrap();
    }
    t0.elapsed().as_secs_f64() * 1000.0
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark: takes about 20 s of simulated satellite time"]
async fn edge_repeat_visit_benchmark() {
    let tmp = std::env::temp_dir().join(format!("skymux-edge-bench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    generate_mtls_pki(&tmp, &["127.0.0.1".to_string(), "localhost".to_string()]).unwrap();
    let (origin_addr, origin) = start_https_origin(&tmp).await;
    let ground = GeoLinkSimulator::start(
        "127.0.0.1",
        0,
        "127.0.0.1",
        origin_addr.port(),
        LinkProfile {
            one_way_ms: 20.0,
            jitter_ms: 0.0,
            bandwidth_mbps: 200.0,
            ..LinkProfile::default()
        },
    )
    .await
    .unwrap();

    let relay_addr = free_addr().await;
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
        edge_ca_cert: Some(tmp.join("ca.crt")),
        zero_knowledge: false,
        ..RelayConfig::default()
    };
    tokio::spawn(async move {
        let _ = run_relay(relay_cfg, srv_tls).await;
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    let satellite = GeoLinkSimulator::start(
        "127.0.0.1",
        0,
        "127.0.0.1",
        relay_addr.port(),
        LinkProfile {
            bandwidth_mbps: 2.5,
            jitter_ms: 0.0,
            ..LinkProfile::default()
        },
    )
    .await
    .unwrap();

    let cli_tls = build_client_tls_config(
        &tmp.join("ca.crt"),
        &tmp.join("client.crt"),
        &tmp.join("client.key"),
    )
    .unwrap();
    let mut pool_cfg = PoolConfig::default();
    pool_cfg.relay_addr = format!("127.0.0.1:{}", satellite.port());
    pool_cfg.server_name = "localhost".to_string();
    pool_cfg.num_carriers = 8;
    pool_cfg.optimistic_open = true;
    pool_cfg.priority_scheduling = true;
    pool_cfg.blackhole_watchdog = true;
    let pool = CarrierPool::start(pool_cfg, cli_tls).unwrap();
    let accel = free_addr().await;
    let listen = ClientListenConfig {
        socks_listen: free_addr().await.to_string(),
        http_listen: free_addr().await.to_string(),
        accel_listen: Some(accel.to_string()),
        control_listen: None,
        ..ClientListenConfig::default()
    };
    let pool_l = pool.clone();
    tokio::spawn(async move {
        let _ = run_client_listeners(pool_l, listen).await;
    });
    tokio::time::sleep(Duration::from_secs(4)).await;

    let base = format!("https://localhost:{}", ground.port());
    let page: Vec<String> = [
        ("maxage", 6),
        ("etag", 6),
        ("lastmod", 6),
        ("expires", 3),
        ("vary", 3),
    ]
    .into_iter()
    .flat_map(|(kind, n)| (0..n).map(move |i| (kind, i)))
    .map(|(kind, i)| format!("{base}/{kind}/{i}"))
    .collect();

    for visit in ["first visit", "repeat visit"] {
        let before = (pool.metrics().await.bytes_rx, origin.snapshot());
        let ms = load(accel, &page).await;
        // Let duplicate (hedged) responses land so they are counted against the visit that caused them.
        tokio::time::sleep(Duration::from_secs(4)).await;
        let after = (pool.metrics().await.bytes_rx, origin.snapshot());
        println!(
            "{visit}: {ms:.0} ms, {} KB over satellite, {} origin requests, {} origin TLS handshakes",
            (after.0 - before.0) / 1000,
            after.1 .1 - before.1 .1,
            after.1 .0 - before.1 .0,
        );
    }

    for kind in ["maxage", "etag", "lastmod", "expires", "vary"] {
        println!(
            "repeat asset ({kind}): {:.1} ms",
            fetch(accel, format!("{base}/{kind}/0")).await
        );
    }

    let mut api = Vec::new();
    for i in 0..11 {
        api.push(fetch(accel, format!("{base}/api/{i}")).await);
    }
    api.sort_by(f64::total_cmp);
    println!("sequential uncacheable API call: p50 {:.0} ms", api[5]);

    tokio::time::sleep(Duration::from_secs(2)).await;
    let before = origin.snapshot().1;
    let same = vec![format!("{base}/maxage/stampede"); 12];
    let ms = load(accel, &same).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    println!(
        "12 identical concurrent requests: {ms:.0} ms, {} origin requests",
        origin.snapshot().1 - before
    );

    // Two of the eight carriers go silent at once, then eight requests start.
    satellite.blackhole_busiest(0).await;
    satellite.blackhole_busiest(0).await;
    let urls: Vec<String> = (0..8).map(|i| format!("{base}/api/bh{i}")).collect();
    println!(
        "8 requests just after 2 of 8 carriers go silent: {:.0} ms",
        load(accel, &urls).await
    );
    let _ = std::fs::remove_dir_all(&tmp);
}
