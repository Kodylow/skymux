//! Deterministic local HTTPS origin cluster and cacheable HTTP origin in pure Rust.
//! Uses `skymux-proto::generate_mtls_pki` + `tokio-rustls` so no `openssl` CLI is required.

use anyhow::{anyhow, Result};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::ServerConfig;
use rustls_pki_types::pem::PemObject;
use skymux_proto::generate_mtls_pki;
use std::collections::HashMap;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader as AsyncBufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

pub struct TestPki {
    pub ca_crt: PathBuf,
    pub srv_crt: PathBuf,
    pub srv_key: PathBuf,
}

pub fn generate_test_pki(out_dir: &Path) -> Result<TestPki> {
    let sans = vec!["localhost".to_string(), "127.0.0.1".to_string()];
    generate_mtls_pki(out_dir, &sans)?;
    Ok(TestPki {
        ca_crt: out_dir.join("ca.crt"),
        srv_crt: out_dir.join("relay.crt"),
        srv_key: out_dir.join("relay.key"),
    })
}

pub fn make_payload(seed_tag: &str, size_bytes: usize, compressible: bool) -> Vec<u8> {
    if compressible {
        let mut items = String::new();
        for i in 0..40 {
            if i > 0 {
                items.push(',');
            }
            items.push_str(&format!(
                r#"{{"id":{i},"title":"Flight telemetry record {i} for {seed_tag}"}}"#
            ));
        }
        let base = format!(r#"{{"origin":"{seed_tag}","status":"ok","items":[{items}]}}"#) + "\n";
        let base_bytes = base.as_bytes();
        let mut out = Vec::with_capacity(size_bytes);
        while out.len() < size_bytes {
            let take = (size_bytes - out.len()).min(base_bytes.len());
            out.extend_from_slice(&base_bytes[..take]);
        }
        out
    } else {
        // High-entropy deterministic incompressible payload via SplitMix64.
        let mut state: u64 = 0x517c_c1b7_2722_0a95;
        for b in seed_tag.as_bytes() {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(*b as u64);
        }
        let mut out = Vec::with_capacity(size_bytes);
        while out.len() < size_bytes {
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^= z >> 31;
            let bytes = z.to_le_bytes();
            let take = (size_bytes - out.len()).min(8);
            out.extend_from_slice(&bytes[..take]);
        }
        out
    }
}

fn load_server_tls(cert_path: &Path, key_path: &Path) -> Result<Arc<ServerConfig>> {
    let mut cert_rd = BufReader::new(File::open(cert_path)?);
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_reader_iter(&mut cert_rd)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut key_rd = BufReader::new(File::open(key_path)?);
    let key = PrivateKeyDer::from_pem_reader(&mut key_rd)
        .map_err(|err| anyhow!("parse private key in {}: {err}", key_path.display()))?;
    let cfg = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)?;
    Ok(Arc::new(cfg))
}

struct HandlerGuard {
    id: u64,
    active: Arc<Mutex<HashMap<u64, JoinHandle<()>>>>,
}

impl Drop for HandlerGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.active.lock() {
            guard.remove(&self.id);
        }
    }
}

async fn handle_client(
    tcp: TcpStream,
    acc: TlsAcceptor,
    pls: Arc<HashMap<String, Vec<u8>>>,
) {
    let Ok(tls) = acc.accept(tcp).await else {
        return;
    };
    let (rd, mut wr) = tokio::io::split(tls);
    let mut reader = AsyncBufReader::new(rd);
    let mut req_line = String::new();
    if tokio::time::timeout(
        std::time::Duration::from_secs(15),
        reader.read_line(&mut req_line),
    )
    .await
    .is_err()
    {
        return;
    }
    let path = req_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("/tiny")
        .to_string();
    loop {
        let mut hl = String::new();
        match tokio::time::timeout(
            std::time::Duration::from_secs(15),
            reader.read_line(&mut hl),
        )
        .await
        {
            Ok(Ok(0)) | Err(_) => break,
            Ok(Ok(_)) if hl == "\r\n" || hl == "\n" => break,
            Ok(Ok(_)) => continue,
            Ok(Err(_)) => return,
        }
    }
    let body = pls
        .get(&path)
        .or_else(|| pls.get("/api"))
        .map(Vec::as_slice)
        .unwrap_or(b"ok");
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    if wr.write_all(header.as_bytes()).await.is_err() {
        return;
    }
    for chunk in body.chunks(32_768) {
        if wr.write_all(chunk).await.is_err() {
            return;
        }
    }
    let _ = wr.shutdown().await;
}

pub struct OriginCluster {
    ports: Vec<u16>,
    tasks: Vec<JoinHandle<()>>,
    active_handlers: Arc<Mutex<HashMap<u64, JoinHandle<()>>>>,
    shutdown_tx: watch::Sender<bool>,
}

impl OriginCluster {
    pub async fn start(srv_crt: &Path, srv_key: &Path, count: usize) -> Result<Self> {
        let tls_cfg = load_server_tls(srv_crt, srv_key)?;
        let acceptor = TlsAcceptor::from(tls_cfg);
        let mut payloads = HashMap::new();
        payloads.insert("/tiny".to_string(), make_payload("tiny", 512, true));
        payloads.insert("/api".to_string(), make_payload("api", 4096, true));
        payloads.insert("/html".to_string(), make_payload("html", 32_768, true));
        payloads.insert("/repo".to_string(), make_payload("repo", 96_000, true));
        payloads.insert("/asset".to_string(), make_payload("asset", 240_000, false));
        payloads.insert(
            "/bulk1m".to_string(),
            make_payload("bulk1m", 1_048_576, false),
        );
        payloads.insert(
            "/bulk15m".to_string(),
            make_payload("bulk15m", 1_572_864, false),
        );
        let payloads = Arc::new(payloads);

        let mut ports = Vec::with_capacity(count);
        let mut tasks = Vec::with_capacity(count);
        let active_handlers: Arc<Mutex<HashMap<u64, JoinHandle<()>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let next_handler_id = Arc::new(AtomicU64::new(1));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        for _ in 0..count {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let port = listener.local_addr()?.port();
            ports.push(port);
            let acc = acceptor.clone();
            let pls = payloads.clone();
            let handlers = active_handlers.clone();
            let next_id = next_handler_id.clone();
            let mut listener_rx = shutdown_rx.clone();
            tasks.push(tokio::spawn(async move {
                loop {
                    let accepted = tokio::select! {
                        _ = listener_rx.changed() => {
                            if *listener_rx.borrow() {
                                break;
                            }
                            continue;
                        }
                        res = listener.accept() => res,
                    };
                    let Ok((tcp, _)) = accepted else {
                        break;
                    };
                    if *listener_rx.borrow() {
                        drop(tcp);
                        break;
                    }
                    let acc = acc.clone();
                    let pls = pls.clone();
                    let id = next_id.fetch_add(1, Ordering::Relaxed);
                    let guard_map = handlers.clone();
                    let mut conn_rx = listener_rx.clone();
                    let handle = tokio::spawn(async move {
                        let _guard = HandlerGuard {
                            id,
                            active: guard_map,
                        };
                        if *conn_rx.borrow() {
                            return;
                        }
                        tokio::select! {
                            _ = conn_rx.changed() => {}
                            _ = handle_client(tcp, acc, pls) => {}
                        }
                    });
                    if let Ok(mut map) = handlers.lock() {
                        if *listener_rx.borrow() {
                            handle.abort();
                        } else {
                            map.insert(id, handle);
                        }
                    } else {
                        handle.abort();
                    }
                }
            }));
        }

        Ok(Self {
            ports,
            tasks,
            active_handlers,
            shutdown_tx,
        })
    }

    pub fn ports(&self) -> &[u16] {
        &self.ports
    }

    #[cfg(test)]
    fn active_handler_count(&self) -> usize {
        self.active_handlers
            .lock()
            .map(|guard| guard.len())
            .unwrap_or(0)
    }

    fn drain_and_abort_all(&mut self) -> Vec<JoinHandle<()>> {
        let _ = self.shutdown_tx.send(true);
        let mut handles: Vec<JoinHandle<()>> = self.tasks.drain(..).collect();
        for task in &handles {
            task.abort();
        }
        if let Ok(mut guard) = self.active_handlers.lock() {
            for (_, handle) in guard.drain() {
                handle.abort();
                handles.push(handle);
            }
        }
        handles
    }

    pub fn stop(mut self) {
        let _ = self.drain_and_abort_all();
    }

    pub async fn stop_and_wait(mut self) {
        let handles = self.drain_and_abort_all();
        for handle in handles {
            let _ = handle.await;
        }
    }
}

impl Drop for OriginCluster {
    fn drop(&mut self) {
        let _ = self.drain_and_abort_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::pki_types::ServerName;
    use rustls::{ClientConfig, RootCertStore};
    use std::time::{Duration, Instant};
    use tokio::io::AsyncReadExt;
    use tokio_rustls::TlsConnector;

    fn make_client_connector(ca_crt: &Path) -> Result<TlsConnector> {
        let mut rd = BufReader::new(File::open(ca_crt)?);
        let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_reader_iter(&mut rd)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut roots = RootCertStore::empty();
        for cert in certs {
            roots.add(cert)?;
        }
        let cfg = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(TlsConnector::from(Arc::new(cfg)))
    }

    async fn wait_for_active_handlers(cluster: &OriginCluster, expected: usize) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while cluster.active_handler_count() < expected && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            cluster.active_handler_count() >= expected,
            "expected at least {expected} active handlers, got {}",
            cluster.active_handler_count()
        );
    }

    #[tokio::test]
    async fn stop_closes_idle_tls_client_promptly() -> Result<()> {
        let td = std::env::temp_dir().join(format!(
            "skymux-origin-idle-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&td);
        std::fs::create_dir_all(&td)?;
        let pki = generate_test_pki(&td)?;
        let cluster = OriginCluster::start(&pki.srv_crt, &pki.srv_key, 1).await?;
        let port = cluster.ports()[0];

        let connector = make_client_connector(&pki.ca_crt)?;
        let tcp = TcpStream::connect(("127.0.0.1", port)).await?;
        let server_name = ServerName::try_from("localhost")?;
        let mut tls = connector.connect(server_name, tcp).await?;

        // Client holds the TLS connection open without sending any HTTP request.
        wait_for_active_handlers(&cluster, 1).await;

        let t0 = Instant::now();
        tokio::time::timeout(Duration::from_secs(1), cluster.stop_and_wait())
            .await
            .expect("stop_and_wait must not stall on idle TLS client");
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "stop_and_wait took {:?}",
            t0.elapsed()
        );

        let mut buf = [0u8; 16];
        let read_res = tokio::time::timeout(Duration::from_millis(500), tls.read(&mut buf))
            .await
            .expect("idle TLS client should observe prompt close");
        assert!(
            matches!(read_res, Ok(0) | Err(_)),
            "expected EOF or close error, got {read_res:?}"
        );

        let _ = std::fs::remove_dir_all(&td);
        Ok(())
    }

    #[tokio::test]
    async fn stop_closes_partial_http_headers_client_promptly() -> Result<()> {
        let td = std::env::temp_dir().join(format!(
            "skymux-origin-partial-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&td);
        std::fs::create_dir_all(&td)?;
        let pki = generate_test_pki(&td)?;
        let cluster = OriginCluster::start(&pki.srv_crt, &pki.srv_key, 1).await?;
        let port = cluster.ports()[0];

        let connector = make_client_connector(&pki.ca_crt)?;
        let tcp = TcpStream::connect(("127.0.0.1", port)).await?;
        let server_name = ServerName::try_from("localhost")?;
        let mut tls = connector.connect(server_name, tcp).await?;
        tls.write_all(b"GET /tiny HTTP/1.1\r\nHost: localhost\r\n")
            .await?;
        tls.flush().await?;

        wait_for_active_handlers(&cluster, 1).await;

        let t0 = Instant::now();
        tokio::time::timeout(Duration::from_secs(1), cluster.stop_and_wait())
            .await
            .expect("stop_and_wait must not stall on partial headers");
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "stop_and_wait took {:?}",
            t0.elapsed()
        );

        let mut buf = [0u8; 16];
        let read_res = tokio::time::timeout(Duration::from_millis(500), tls.read(&mut buf))
            .await
            .expect("partial-header TLS client should observe prompt close");
        assert!(
            matches!(read_res, Ok(0) | Err(_)),
            "expected EOF or close error, got {read_res:?}"
        );

        let _ = std::fs::remove_dir_all(&td);
        Ok(())
    }

    #[tokio::test]
    async fn stop_closes_stalled_tls_handshake_promptly() -> Result<()> {
        let td = std::env::temp_dir().join(format!(
            "skymux-origin-handshake-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&td);
        std::fs::create_dir_all(&td)?;
        let pki = generate_test_pki(&td)?;
        let cluster = OriginCluster::start(&pki.srv_crt, &pki.srv_key, 1).await?;
        let port = cluster.ports()[0];

        // Plain TCP client that never begins the TLS handshake.
        let mut tcp = TcpStream::connect(("127.0.0.1", port)).await?;
        wait_for_active_handlers(&cluster, 1).await;

        let t0 = Instant::now();
        tokio::time::timeout(Duration::from_secs(1), cluster.stop_and_wait())
            .await
            .expect("stop_and_wait must not stall on incomplete TLS handshake");
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "stop_and_wait took {:?}",
            t0.elapsed()
        );

        let mut buf = [0u8; 16];
        let read_res = tokio::time::timeout(Duration::from_millis(500), tcp.read(&mut buf))
            .await
            .expect("stalled TCP client should observe prompt close");
        assert!(
            matches!(read_res, Ok(0) | Err(_)),
            "expected EOF or close error, got {read_res:?}"
        );

        let _ = std::fs::remove_dir_all(&td);
        Ok(())
    }

    #[tokio::test]
    async fn serves_https_request_before_stop() -> Result<()> {
        let td = std::env::temp_dir().join(format!(
            "skymux-origin-serve-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&td);
        std::fs::create_dir_all(&td)?;
        let pki = generate_test_pki(&td)?;
        let cluster = OriginCluster::start(&pki.srv_crt, &pki.srv_key, 1).await?;
        let port = cluster.ports()[0];

        let connector = make_client_connector(&pki.ca_crt)?;
        let tcp = TcpStream::connect(("127.0.0.1", port)).await?;
        let server_name = ServerName::try_from("localhost")?;
        let mut tls = connector.connect(server_name, tcp).await?;
        tls.write_all(b"GET /tiny HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await?;
        tls.flush().await?;

        let mut resp = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), tls.read_to_end(&mut resp))
            .await
            .expect("HTTPS response should arrive promptly")?;
        let marker = b"\r\n\r\n";
        let split_pos = resp
            .windows(marker.len())
            .position(|w| w == marker)
            .expect("HTTP response must include header separator");
        let head = String::from_utf8_lossy(&resp[..split_pos]);
        assert!(head.contains("HTTP/1.1 200 OK"), "unexpected head: {head}");
        assert_eq!(&resp[split_pos + marker.len()..], make_payload("tiny", 512, true).as_slice());

        cluster.stop();
        let _ = std::fs::remove_dir_all(&td);
        Ok(())
    }
}
