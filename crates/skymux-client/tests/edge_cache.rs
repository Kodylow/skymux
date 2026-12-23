//! End-to-end checks of what the opt-in edge gateway may and may not reuse.

mod common;

use common::{free_addr, http_get_raw, loopback_egress_policy, start_test_pool};
use skymux_client::{run_client_listeners, ClientListenConfig};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

/// Origin whose body names the request number, API key and language it answered. The path picks the
/// response headers.
async fn start_origin() -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = hits.clone();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let hits = hits_bg.clone();
            tokio::spawn(async move {
                let mut io = BufReader::new(sock);
                loop {
                    let mut head = String::new();
                    while !head.ends_with("\r\n\r\n") {
                        if io.read_line(&mut head).await.unwrap_or(0) == 0 {
                            return;
                        }
                    }
                    let header = |name: &str| {
                        head.lines()
                            .filter_map(|l| l.split_once(": "))
                            .find(|(k, _)| k.eq_ignore_ascii_case(name))
                            .map_or("-", |(_, v)| v)
                    };
                    let len = header("content-length").parse().unwrap_or(0);
                    let mut body = vec![0; len];
                    if io.read_exact(&mut body).await.is_err() {
                        return;
                    }
                    let n = hits.fetch_add(1, Ordering::SeqCst) + 1;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    let path = head.split(' ').nth(1).unwrap_or("/");
                    let meta = match path {
                        "/cookie" => "Cache-Control: max-age=60\r\nSet-Cookie: id=1\r\n",
                        "/vary" => "Cache-Control: max-age=60\r\nVary: Accept-Language\r\n",
                        "/etag" => "Cache-Control: no-cache\r\nETag: \"v1\"\r\n",
                        _ => "Cache-Control: max-age=60\r\n",
                    };
                    let resp = if header("if-none-match") == "\"v1\"" {
                        format!("HTTP/1.1 304 Not Modified\r\n{meta}\r\n")
                    } else {
                        let body = format!(
                            "n={n} key={} lang={}",
                            header("x-api-key"),
                            header("accept-language")
                        );
                        format!(
                            "HTTP/1.1 200 OK\r\n{meta}Content-Length: {}\r\n\r\n{body}",
                            body.len()
                        )
                    };
                    if io.write_all(resp.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (addr, hits)
}

struct Gateway {
    accel: SocketAddr,
    origin: SocketAddr,
    hits: Arc<AtomicUsize>,
    tmp: std::path::PathBuf,
}

impl Gateway {
    async fn start(tag: &str) -> Self {
        let (origin, hits) = start_origin().await;
        let (tmp, pool) = start_test_pool(tag, loopback_egress_policy()).await;
        let accel = free_addr().await;
        let config = ClientListenConfig {
            socks_listen: free_addr().await.to_string(),
            http_listen: free_addr().await.to_string(),
            accel_listen: Some(accel.to_string()),
            control_listen: None,
            ..ClientListenConfig::default()
        };
        tokio::spawn(async move {
            let _ = run_client_listeners(pool, config).await;
        });
        tokio::time::sleep(Duration::from_millis(350)).await;
        Self {
            accel,
            origin,
            hits,
            tmp,
        }
    }

    /// Send a request and return the response body.
    async fn send(&self, method: &str, path: &str, extra: &str) -> String {
        let req = format!(
            "{method} http://{}{path} HTTP/1.1\r\nHost: {}\r\n{extra}\r\n",
            self.origin, self.origin
        );
        let resp = String::from_utf8(http_get_raw(self.accel, &req).await).unwrap();
        assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"), "{resp}");
        resp.split_once("\r\n\r\n").unwrap().1.to_string()
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.tmp);
    }
}

#[tokio::test]
async fn one_persons_response_never_reaches_another() {
    let gw = Gateway::start("edge-cache-private").await;
    // A site that signs people in with its own header and forgets `private`.
    let alice = gw.send("GET", "/data", "X-API-Key: alice\r\n").await;
    let bob = gw.send("GET", "/data", "X-API-Key: bob\r\n").await;
    let anyone = gw.send("GET", "/data", "").await;
    assert_eq!(alice, "n=1 key=alice lang=-");
    assert_eq!(bob, "n=2 key=bob lang=-");
    assert_eq!(anyone, "n=3 key=- lang=-");

    // Nor may two such requests in flight together share one answer.
    let (alice, bob) = tokio::join!(
        gw.send("GET", "/both", "X-API-Key: alice\r\n"),
        gw.send("GET", "/both", "X-API-Key: bob\r\n")
    );
    assert!(alice.contains("key=alice") && bob.contains("key=bob"));

    let before = gw.hits();
    gw.send("GET", "/cookie", "").await;
    gw.send("GET", "/cookie", "").await;
    assert_eq!(gw.hits(), before + 2, "Set-Cookie responses are not reused");

    let french = gw.send("GET", "/vary", "Accept-Language: fr\r\n").await;
    let english = gw.send("GET", "/vary", "Accept-Language: en\r\n").await;
    assert!(french.contains("lang=fr") && english.contains("lang=en"));
}

#[tokio::test]
async fn shared_content_is_fetched_once_and_revalidated_cheaply() {
    let gw = Arc::new(Gateway::start("edge-cache-shared").await);
    let mut requests = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let gw = gw.clone();
        requests.spawn(async move { gw.send("GET", "/data", "").await });
    }
    while let Some(body) = requests.join_next().await {
        assert_eq!(body.unwrap(), "n=1 key=- lang=-");
    }
    assert_eq!(
        gw.hits(),
        1,
        "identical concurrent requests share one fetch"
    );

    // Changing the resource drops the stored copy.
    gw.send("POST", "/data", "Content-Length: 0\r\n").await;
    assert_eq!(gw.send("GET", "/data", "").await, "n=3 key=- lang=-");

    // `no-cache` content is checked with the origin each time, and its body is not sent again.
    assert_eq!(gw.send("GET", "/etag", "").await, "n=4 key=- lang=-");
    assert_eq!(gw.send("GET", "/etag", "").await, "n=4 key=- lang=-");
    assert_eq!(gw.hits(), 5);
}
