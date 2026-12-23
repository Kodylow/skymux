//! Express through a sealed service: browser, client, relay, service and site. The enclave's
//! hardware is a stand-in; `skymux-net` tests the check against a document from the real one.

use crate::common::{
    free_addr, http_get_raw, loopback_egress_policy, percent_encode_url, serve, start_engine,
    start_test_pool_with_relay,
};
use skymux_client::{ClientListenConfig, ExpressLoader, SavedPages};
use skymux_core::{CarrierPool, PoolConfig};
use skymux_eval::fake_enclave::FakeEnclave;
use skymux_net::{build_https_server_tls_config, generate_mtls_pki, EnclaveTrust};
use skymux_proto::express::{SEALED_HOST, SEALED_PORT};
use skymux_relay::{run_sealed, run_ws_relay, NoApp, RelayConfig};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

const PROGRAM: [[u8; 48]; 3] = [[1; 48], [2; 48], [3; 48]];
const OTHER_PROGRAM: [[u8; 48]; 3] = [[1; 48], [2; 48], [4; 48]];
const TOKEN: &str = "9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e7b0d5a3f";
const SECRET: &str = "the-reader-reads-this";
const PICTURE: &str = "HTTP/1.1 200 OK\r\nContent-Type: image/svg+xml\r\nConnection: close\r\n\r\n\
    <svg xmlns='http://www.w3.org/2000/svg'/>";

/// A website with a certificate, and how often it was asked for something.
async fn start_site(tag: &str) -> (PathBuf, SocketAddr, Arc<AtomicUsize>) {
    let pki = std::env::temp_dir().join(format!("skymux-site-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&pki);
    generate_mtls_pki(&pki, &["127.0.0.1".to_string()]).unwrap();
    let tls = build_https_server_tls_config(&pki.join("relay.crt"), &pki.join("relay.key"));
    let tls = TlsAcceptor::from(tls.unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let count = hits.clone();
    tokio::spawn(async move {
        // Long and hard to compress, so that it takes several reads.
        let numbers = (0..60_000u64).map(|n| n.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let filler: String = numbers.map(|n| format!("{n:x} ")).collect();
        let body =
            format!("<body><h1>{SECRET}</h1><p>{filler}</p><img src=/i.svg><p>the-end</p></body>");
        let answer = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        );
        while let Ok((tcp, _)) = listener.accept().await {
            let (tls, count, answer) = (tls.clone(), count.clone(), answer.clone());
            tokio::spawn(async move {
                let Ok(mut tls) = tls.accept(tcp).await else {
                    return;
                };
                let mut head = [0; 4096];
                let n = tls.read(&mut head).await.unwrap_or(0);
                if head[..n].starts_with(b"GET /i.svg") {
                    let _ = tls.write_all(PICTURE.as_bytes()).await;
                } else {
                    count.fetch_add(1, Ordering::Relaxed);
                    let _ = tls.write_all(answer.as_bytes()).await;
                }
                let _ = tls.shutdown().await;
            });
        }
    });
    (pki, addr, hits)
}

/// The cable between the relay and the service: it records everything, and can cut a connection.
struct Cable {
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<u8>>>,
    /// Bytes from the service after which the next connection that gets so far is cut, once.
    cut_after: Arc<AtomicUsize>,
}

async fn start_cable(service: SocketAddr) -> Cable {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cable = Cable {
        addr: listener.local_addr().unwrap(),
        seen: Arc::default(),
        cut_after: Arc::new(AtomicUsize::new(usize::MAX)),
    };
    let (seen, cut_after) = (cable.seen.clone(), cable.cut_after.clone());
    tokio::spawn(async move {
        while let Ok((mut near, _)) = listener.accept().await {
            let (seen, cut_after) = (seen.clone(), cut_after.clone());
            tokio::spawn(async move {
                let Ok(mut far) = TcpStream::connect(service).await else {
                    return;
                };
                let (mut up, mut down) = ([0; 4096], [0; 4096]);
                let mut received = 0;
                loop {
                    tokio::select! {
                        Ok(n @ 1..) = near.read(&mut up) => {
                            seen.lock().unwrap().extend_from_slice(&up[..n]);
                            let _ = far.write_all(&up[..n]).await;
                        }
                        Ok(n @ 1..) = far.read(&mut down) => {
                            seen.lock().unwrap().extend_from_slice(&down[..n]);
                            let _ = near.write_all(&down[..n]).await;
                            received += n;
                            if received > cut_after.load(Ordering::Relaxed) {
                                cut_after.store(usize::MAX, Ordering::Relaxed);
                                return;
                            }
                        }
                        else => return,
                    }
                }
            });
        }
    });
    cable
}

/// Run the service. Aborting the task takes it off the network.
fn start_service(listen: SocketAddr, enclave: FakeEnclave, site_ca: &Path) -> JoinHandle<()> {
    let config = RelayConfig {
        listen_addr: listen.to_string(),
        egress_policy: loopback_egress_policy(),
        edge_ca_cert: Some(site_ca.join("ca.crt")),
        ..RelayConfig::default()
    };
    tokio::spawn(async move { run_sealed(config, Arc::new(enclave)).await.unwrap() })
}

struct Browser(SocketAddr);

impl Browser {
    /// A device that believes `trust`, on a blind relay in front of the service at `sealed`.
    async fn new(tag: &str, sealed: SocketAddr, trust: EnclaveTrust) -> Self {
        let relay = RelayConfig {
            sealed_express: Some(sealed.to_string()),
            ..RelayConfig::default()
        };
        let (_dir, _, pool) = start_test_pool_with_relay(tag, relay).await;
        Self::on(pool, ExpressLoader::Sealed(trust)).await
    }

    /// A device as the apps set it up, on a relay that loads pages itself, and has a service at
    /// `sealed` too if there is one. Returns while the device is still connecting.
    async fn by_default(site_ca: &Path, sealed: Option<SocketAddr>, trust: EnclaveTrust) -> Self {
        let relay = free_addr().await;
        let config = RelayConfig {
            listen_addr: relay.to_string(),
            egress_policy: loopback_egress_policy(),
            edge_ca_cert: Some(site_ca.join("ca.crt")),
            zero_knowledge: false,
            express_pages: true,
            sealed_express: sealed.map(|addr| addr.to_string()),
            ..RelayConfig::default()
        };
        serve(run_ws_relay(config, TOKEN.to_string(), Arc::new(NoApp))).await;
        let mut config = PoolConfig::default();
        config.relay_addr = format!("ws://{relay}/mux");
        config.auth_token = Some(TOKEN.to_string());
        config.allow_insecure_ws = true;
        let pool = CarrierPool::start_ws(config).unwrap();
        Self::on(pool, ExpressLoader::SealedIfOffered(trust)).await
    }

    async fn on(pool: Arc<CarrierPool>, express_loader: ExpressLoader) -> Self {
        let http = free_addr().await;
        let dir = std::env::temp_dir().join(format!("skymux-sealed-{}", http.port()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = ClientListenConfig {
            socks_listen: free_addr().await.to_string(),
            http_listen: http.to_string(),
            accel_listen: None,
            control_listen: None,
            express_loader,
            saved_pages: Some(SavedPages::new(dir)),
            ..ClientListenConfig::default()
        };
        start_engine(pool, config).await;
        Self(http)
    }

    async fn express(&self, url: &str) -> String {
        self.get(&format!("/page?url={}", percent_encode_url(url)))
            .await
    }

    async fn save(&self, url: &str) -> String {
        let form = format!("url={}", percent_encode_url(url));
        let request = format!(
            "POST /save HTTP/1.1\r\nHost: {0}\r\nOrigin: http://{0}\r\nContent-Length: {1}\r\n\r\n{form}",
            self.0,
            form.len()
        );
        String::from_utf8(http_get_raw(self.0, &request).await).unwrap()
    }

    async fn get(&self, path: &str) -> String {
        let request = format!("GET {path} HTTP/1.1\r\nHost: {}\r\n\r\n", self.0);
        String::from_utf8(http_get_raw(self.0, &request).await).unwrap()
    }
}

#[tokio::test]
async fn pages_arrive_and_the_relay_cannot_read_them() {
    let (pki, site, _) = start_site("sealed-page").await;
    let enclave = FakeEnclave::new(PROGRAM).unwrap();
    let trust = enclave.trust().unwrap();
    let service = free_addr().await;
    start_service(service, enclave, &pki);
    let cable = start_cable(service).await;
    let browser = Browser::new("sealed-page", cable.addr, trust).await;

    let page = browser.express(&format!("https://{site}/{SECRET}")).await;
    assert!(page.contains(SECRET) && page.contains("the-end"), "{page}");
    // Asking for pictures one by one would show whoever counts bytes how far the reader scrolls.
    assert!(page.contains("data:image/svg+xml") && !page.contains("/picture?"));
    let seen = cable.seen.lock().unwrap().clone();
    assert!(seen.len() > 100_000, "the page went another way");
    for private in [SECRET, "page_id", &site.to_string()] {
        let found = seen.windows(private.len()).any(|w| w == private.as_bytes());
        assert!(!found, "the relay could read {private}");
    }

    // The rest comes over a new connection when one breaks off in the middle.
    cable.cut_after.store(100_000, Ordering::Relaxed);
    let page = browser.express(&format!("https://{site}/")).await;
    assert_eq!(cable.cut_after.load(Ordering::Relaxed), usize::MAX);
    assert!(page.contains(SECRET) && page.contains("the-end"));
    assert_eq!(page.matches("</body>").count(), 1);

    // A page that cost less the second time would tell whoever counts bytes that it was the second.
    let before = cable.seen.lock().unwrap().len();
    let page = browser.express(&format!("https://{site}/{SECRET}")).await;
    assert!(page.contains("the-end"));
    let cost = cable.seen.lock().unwrap().len() - before;
    assert!(cost * 10 > seen.len() * 9, "{cost} of {} bytes", seen.len());
    for _ in 0..2 {
        let before = cable.seen.lock().unwrap().len();
        let page = browser.save(&format!("https://{site}/{SECRET}")).await;
        assert!(page.contains("Saved for the flight"), "{page}");
        let cost = cable.seen.lock().unwrap().len() - before;
        assert!(cost * 10 > seen.len() * 9, "{cost} to save it");
    }

    // The computer around the service could read this.
    let page = browser.express(&format!("http://{site}/")).await;
    assert!(page.contains("not encrypted"), "{page}");
}

#[tokio::test]
async fn nothing_is_sent_to_a_service_that_is_not_believed() {
    let (pki, site, hits) = start_site("sealed-fake").await;
    let url = format!("https://{site}/");
    let enclave = FakeEnclave::new(PROGRAM).unwrap();
    let trust = enclave.trust().unwrap();
    let service = free_addr().await;
    let running = start_service(service, enclave, &pki);
    let browser = Browser::new("sealed-fake", service, trust.clone()).await;
    assert!(browser.express(&url).await.contains("the-end"));
    assert_eq!(hits.load(Ordering::Relaxed), 1);

    // The operator swaps the service for one that only claims to be the same program. A device that
    // believed the first one, and even held a connection to it, must not be fooled.
    running.abort();
    let _ = running.await;
    start_service(service, FakeEnclave::new(PROGRAM).unwrap(), &pki);
    let page = browser.express(&url).await;
    assert!(page.contains("Nothing was sent"), "{page}");
    assert_eq!(hits.load(Ordering::Relaxed), 1);

    // Real hardware, but a program that the device does not know.
    let mut enclave = FakeEnclave::new(PROGRAM).unwrap();
    let trust = enclave.trust().unwrap();
    enclave.pcrs = OTHER_PROGRAM;
    let changed = free_addr().await;
    start_service(changed, enclave, &pki);
    let browser = Browser::new("sealed-other", changed, trust).await;
    let page = browser.express(&url).await;
    assert!(page.contains("Nothing was sent"), "{page}");
    assert_eq!(hits.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn a_restarted_service_is_checked_again() {
    let (pki, site, hits) = start_site("sealed-restart").await;
    let url = format!("https://{site}/");
    let enclave = Arc::new(FakeEnclave::new(PROGRAM).unwrap());
    let trust = enclave.trust().unwrap();
    let service = free_addr().await;
    let run = || {
        let config = RelayConfig {
            listen_addr: service.to_string(),
            egress_policy: loopback_egress_policy(),
            edge_ca_cert: Some(pki.join("ca.crt")),
            ..RelayConfig::default()
        };
        let enclave = enclave.clone();
        tokio::spawn(async move { run_sealed(config, enclave).await })
    };
    let first = run();
    let browser = Browser::new("sealed-restart", service, trust).await;
    assert!(browser.express(&url).await.contains("the-end"));
    first.abort();
    let _ = first.await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    run();
    assert!(browser.express(&url).await.contains("the-end"));
    assert_eq!(hits.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn a_sealed_service_is_used_wherever_the_relay_has_one() {
    let (pki, site, hits) = start_site("sealed-offered").await;
    let url = format!("https://{site}/");
    let enclave = FakeEnclave::new(PROGRAM).unwrap();
    let trust = enclave.trust().unwrap();
    let service = free_addr().await;
    start_service(service, enclave, &pki);
    let cable = start_cable(service).await;

    // Even the first page, asked for before the device knows what the relay has.
    let browser = Browser::by_default(&pki, Some(cable.addr), trust.clone()).await;
    let page = browser.express(&url).await;
    assert!(page.contains("the-end"), "{page}");
    let seen = cable.seen.lock().unwrap().len();
    assert!(seen > 100_000, "the page went through the relay");
    let home = browser.get("/").await;
    assert!(home.contains("can't read that page"), "{home}");

    let browser = Browser::by_default(&pki, None, trust.clone()).await;
    let page = browser.express(&url).await;
    assert!(page.contains("the-end"), "{page}");
    let home = browser.get("/").await;
    assert!(home.contains("the server can read that page"), "{home}");
    assert_eq!(hits.load(Ordering::Relaxed), 2);

    // This relay could load the page itself, but it must not get to when its service is a fake.
    let fake = free_addr().await;
    start_service(fake, FakeEnclave::new(PROGRAM).unwrap(), &pki);
    let browser = Browser::by_default(&pki, Some(fake), trust).await;
    let page = browser.express(&url).await;
    assert!(page.contains("Nothing was sent"), "{page}");
    assert_eq!(hits.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn a_paired_device_gets_one_share_however_often_it_connects() {
    let service = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = free_addr().await;
    let config = RelayConfig {
        listen_addr: relay.to_string(),
        sealed_express: Some(service.local_addr().unwrap().to_string()),
        ..RelayConfig::default()
    };
    serve(run_ws_relay(config, TOKEN.to_string(), Arc::new(NoApp))).await;
    let ask = |path: &'static str, body: String| async move {
        let request = format!(
            "POST {path} HTTP/1.1\r\nHost: relay\r\nAuthorization: Bearer {TOKEN}\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let answer = String::from_utf8(http_get_raw(relay, &request).await).unwrap();
        let (_, body) = answer.split_once("\r\n\r\n").unwrap();
        serde_json::from_str::<serde_json::Value>(body).unwrap()
    };
    let code = ask("/pair/issue", String::new()).await["code"].clone();
    let claim = serde_json::json!({ "code": code }).to_string();
    let device = ask("/pair/claim", claim).await;

    let mut open = Vec::new();
    for _session in 0..2 {
        let mut config = PoolConfig::default();
        config.relay_addr = format!("ws://{relay}/mux");
        config.auth_token = Some(device["auth_token"].as_str().unwrap().to_string());
        config.allow_insecure_ws = true;
        config.optimistic_open = false;
        let pool = CarrierPool::start_ws(config).unwrap();
        for _ in 0..5 {
            open.extend(pool.open_stream(SEALED_HOST, SEALED_PORT).await);
        }
    }
    assert_eq!(open.len(), 6);
}
