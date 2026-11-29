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
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader as AsyncBufReader};
use tokio::net::TcpListener;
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

pub struct OriginCluster {
    ports: Vec<u16>,
    tasks: Vec<JoinHandle<()>>,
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

        for _ in 0..count {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let port = listener.local_addr()?.port();
            ports.push(port);
            let acc = acceptor.clone();
            let pls = payloads.clone();
            tasks.push(tokio::spawn(async move {
                while let Ok((tcp, _)) = listener.accept().await {
                    let acc = acc.clone();
                    let pls = pls.clone();
                    tokio::spawn(async move {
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
                    });
                }
            }));
        }

        Ok(Self { ports, tasks })
    }

    pub fn ports(&self) -> &[u16] {
        &self.ports
    }

    pub fn stop(self) {
        for task in self.tasks {
            task.abort();
        }
    }
}
