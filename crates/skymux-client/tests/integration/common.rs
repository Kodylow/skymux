use anyhow::Result;
use skymux_client::{ClientListenConfig, Engine, Mode};
use skymux_core::{CarrierPool, PoolConfig};
use skymux_net::{
    build_client_tls_config, build_server_tls_config, generate_mtls_pki, parse_server_name,
    EgressPolicy,
};
use skymux_relay::{run_relay, RelayConfig};
use std::future::{poll_fn, Future};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::TlsAcceptor;

/// Reserve a loopback address for a listener that the test starts next.
///
/// Ports come from below the kernel's ephemeral range, so an outgoing connection made by another
/// test can never take the port between this check and the real bind.
pub async fn free_addr() -> SocketAddr {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    loop {
        let offset = std::process::id()
            .wrapping_mul(101)
            .wrapping_add(NEXT.fetch_add(1, Ordering::Relaxed));
        let port = 10_000 + (offset % 20_000) as u16;
        // Another test program holds the UDP port when its own server is about to use the number.
        if std::net::UdpSocket::bind(("127.0.0.1", port)).is_ok()
            && std::net::TcpListener::bind(("0.0.0.0", port)).is_ok()
        {
            return SocketAddr::from(([127, 0, 0, 1], port));
        }
    }
}

/// TLS for a device and for whatever stands in front of its relay, on 127.0.0.1. `name` is one that
/// no other test uses.
pub fn test_tls(name: &str) -> (Arc<ClientConfig>, TlsAcceptor) {
    let pki = std::env::temp_dir().join(format!("skymux-{name}-{}", std::process::id()));
    generate_mtls_pki(&pki, &["127.0.0.1".to_string()]).unwrap();
    let file = |name: &str| pki.join(name);
    let client =
        build_client_tls_config(&file("ca.crt"), &file("client.crt"), &file("client.key")).unwrap();
    let server =
        build_server_tls_config(&file("ca.crt"), &file("relay.crt"), &file("relay.key")).unwrap();
    std::fs::remove_dir_all(&pki).unwrap();
    (client, TlsAcceptor::from(server))
}

/// Run a server in the background, returning once its listeners are bound.
///
/// The servers under test bind every listener before they first wait for anything, so polling one
/// once is enough. A server that fails to start fails the test with its own error.
pub async fn serve(server: impl Future<Output = Result<()>> + Send + 'static) {
    let mut server = Box::pin(server);
    let first_poll = poll_fn(|cx| Poll::Ready(server.as_mut().poll(cx))).await;
    if let Poll::Ready(result) = first_poll {
        panic!("server stopped during startup: {result:?}");
    }
    tokio::spawn(server);
}

/// Start SkyMux and leave it running until the test ends.
pub async fn start_engine(mode: impl Into<Mode>, listen: ClientListenConfig) {
    let mut engine = Engine::start(mode, listen).await.unwrap();
    tokio::spawn(async move { engine.stopped().await });
}

/// Wait until every configured carrier is connected.
pub async fn wait_for_carriers(pool: &CarrierPool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let metrics = pool.metrics().await;
        if metrics.healthy_carriers == metrics.target_carriers {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "carriers did not connect: {metrics:?}"
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

/// Connect to a listener, retrying briefly while it starts.
pub async fn connect(addr: SocketAddr) -> TcpStream {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match TcpStream::connect(addr).await {
            Ok(stream) => return stream,
            Err(_) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Err(e) => panic!("failed to connect to {addr}: {e}"),
        }
    }
}

/// Start a tiny in-process HTTP/1.1 origin server with:
/// - /big       -> 256 KiB deterministic byte stream (verifies priority FIFO integrity)
/// - /cacheable -> 32 KiB repetitive JSON with `Cache-Control: public, max-age=60`
/// - /nostore   -> JSON with `Cache-Control: no-store`
pub async fn start_test_origin() -> (SocketAddr, Arc<AtomicUsize>) {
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

/// Start an in-process HTTP/1.1 origin server that records every raw request head it receives
/// so tests can assert that proxy credentials and `Proxy-*` headers never leak upstream.
pub async fn start_header_inspecting_origin() -> (SocketAddr, Arc<std::sync::Mutex<Vec<String>>>) {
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

pub async fn http_get_raw(addr: SocketAddr, req_raw: impl AsRef<[u8]>) -> Vec<u8> {
    let mut s = connect(addr).await;
    s.write_all(req_raw.as_ref()).await.unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    out
}

pub async fn https_request_raw(
    addr: SocketAddr,
    tls_cfg: Arc<rustls::ClientConfig>,
    server_name: &str,
    req_raw: &str,
) -> Vec<u8> {
    let tcp = connect(addr).await;
    let connector = tokio_rustls::TlsConnector::from(tls_cfg);
    let sname = parse_server_name(server_name).unwrap();
    let mut tls = connector.connect(sname, tcp).await.unwrap();
    tls.write_all(req_raw.as_bytes()).await.unwrap();
    tls.flush().await.unwrap();
    let mut out = Vec::new();
    tls.read_to_end(&mut out).await.unwrap();
    out
}

pub fn percent_encode_url(url: &str) -> String {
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

pub fn status_line(resp: &[u8]) -> String {
    String::from_utf8_lossy(resp)
        .lines()
        .next()
        .unwrap_or("")
        .to_string()
}

pub fn loopback_egress_policy() -> EgressPolicy {
    EgressPolicy {
        allow_loopback: true,
        allow_private: false,
        allowed_ports: None,
    }
}

pub fn start_unconnected_test_pool(tag: &str) -> (std::path::PathBuf, Arc<CarrierPool>) {
    let tmp = std::env::temp_dir().join(format!("skymux-int-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    generate_mtls_pki(&tmp, &["127.0.0.1".to_string(), "localhost".to_string()]).unwrap();

    let cli_tls = build_client_tls_config(
        &tmp.join("ca.crt"),
        &tmp.join("client.crt"),
        &tmp.join("client.key"),
    )
    .unwrap();
    let mut pool_cfg = PoolConfig::default();
    pool_cfg.relay_addr = "127.0.0.1:1".to_string();
    pool_cfg.server_name = "localhost".to_string();
    pool_cfg.num_carriers = 1;
    let pool = CarrierPool::start(pool_cfg, cli_tls).unwrap();
    (tmp, pool)
}

pub async fn start_test_pool_with_addr(
    tag: &str,
    relay_egress: EgressPolicy,
) -> (std::path::PathBuf, SocketAddr, Arc<CarrierPool>) {
    let relay = RelayConfig {
        egress_policy: relay_egress,
        dns_cache_ttl_secs: 60,
        zero_knowledge: false,
        express_pages: true,
        ..RelayConfig::default()
    };
    start_test_pool_with_relay(tag, relay).await
}

pub async fn start_test_pool_with_relay(
    tag: &str,
    relay: RelayConfig,
) -> (std::path::PathBuf, SocketAddr, Arc<CarrierPool>) {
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
        ..relay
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
            num_carriers: 2,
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
    (tmp, relay_addr, pool)
}

pub async fn start_test_pool(
    tag: &str,
    relay_egress: EgressPolicy,
) -> (std::path::PathBuf, Arc<CarrierPool>) {
    let (tmp, _relay_addr, pool) = start_test_pool_with_addr(tag, relay_egress).await;
    (tmp, pool)
}
