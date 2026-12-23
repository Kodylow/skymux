//! Pages saved for the flight: save on good Wi-Fi, open without a connection, load only changes.

use crate::common::{
    free_addr, http_get_raw, loopback_egress_policy, percent_encode_url, serve, start_test_pool,
};
use skymux_client::direct::{run_direct_listeners, DirectAccelerator};
use skymux_client::{is_page_saved, run_client_listeners, ClientListenConfig, SavedPages};
use skymux_core::{CarrierPool, PoolConfig};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Text that barely compresses, so that what crosses the link shows in the byte counters.
fn noise(seed: u64) -> String {
    let mut n = seed;
    let word = std::iter::repeat_with(|| {
        n = n.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        format!("{:08x} ", n >> 32)
    });
    word.take(30_000).collect()
}

/// A site with one page, whose HTML the test can change.
async fn start_site(html: String) -> (String, Arc<Mutex<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/news", listener.local_addr().unwrap());
    let page = Arc::new(Mutex::new(html));
    let served = page.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let body = served.lock().unwrap().clone();
            tokio::spawn(async move {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    if sock.read_buf(&mut head).await.unwrap_or(0) == 0 {
                        return;
                    }
                }
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all((head + &body).as_bytes()).await;
            });
        }
    });
    (url, page)
}

struct Device {
    http: SocketAddr,
    dir: PathBuf,
}

impl Device {
    fn new(tag: &str, http: SocketAddr) -> Self {
        let dir = format!("skymux-saved-pages-{tag}-{}", std::process::id());
        let dir = std::env::temp_dir().join(dir);
        let _ = std::fs::remove_dir_all(&dir);
        Self { http, dir }
    }

    /// A device with a relay.
    async fn boosted(tag: &str, is_listed: bool) -> (Self, Arc<CarrierPool>) {
        let (_tmp, pool) = start_test_pool(tag, loopback_egress_policy()).await;
        let device = Self::new(tag, free_addr().await);
        device.listen(pool.clone(), is_listed).await;
        (device, pool)
    }

    async fn listen(&self, pool: Arc<CarrierPool>, is_listed: bool) {
        let saved = SavedPages::new(&self.dir);
        let config = ClientListenConfig {
            socks_listen: free_addr().await.to_string(),
            http_listen: self.http.to_string(),
            accel_listen: None,
            control_listen: None,
            saved_pages: Some(if is_listed { saved } else { saved.unlisted() }),
            ..ClientListenConfig::default()
        };
        serve(run_client_listeners(pool, config)).await;
    }

    async fn get(&self, path: &str) -> String {
        let host = self.http;
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nSec-Fetch-Dest: document\r\n\r\n");
        String::from_utf8(http_get_raw(host, &request).await).unwrap()
    }

    async fn open(&self, url: &str) -> String {
        self.get(&format!("/page?url={}", percent_encode_url(url)))
            .await
    }

    async fn press(&self, path: &str, url: &str, origin: &str) -> String {
        let form = format!("url={}", percent_encode_url(url));
        let request = format!(
            "POST {path} HTTP/1.1\r\nHost: {}\r\nOrigin: {origin}\r\nContent-Length: {}\r\n\r\n{form}",
            self.http,
            form.len()
        );
        String::from_utf8(http_get_raw(self.http, &request).await).unwrap()
    }

    async fn save(&self, url: &str) -> String {
        self.press("/save", url, &format!("http://{}", self.http))
            .await
    }

    /// Make every saved page look as if it was saved an hour ago.
    fn age_pages(&self) {
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        let then = now.unwrap() - Duration::from_secs(3600);
        for entry in std::fs::read_dir(&self.dir).unwrap() {
            let path = entry.unwrap().path();
            let file = std::fs::read(&path).unwrap();
            let end = file.iter().position(|b| *b == b'\n').unwrap();
            let mut info: serde_json::Value = serde_json::from_slice(&file[..end]).unwrap();
            info["saved_at"] = then.as_secs().into();
            let info = serde_json::to_vec(&info).unwrap();
            std::fs::write(&path, [&info, &file[end..]].concat()).unwrap();
        }
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[tokio::test]
async fn a_saved_page_opens_at_once_and_only_changes_are_loaded() {
    let story = noise(1);
    let page = |lead: &str| {
        format!(
            "<head><title>The &amp; News</title></head><body><h1>{lead}</h1><p>{story}</p></body>"
        )
    };
    let (url, site) = start_site(page("Morning")).await;
    let (device, pool) = Device::boosted("saved-changes", true).await;

    let live = device.open(&url).await;
    assert!(live.contains("Save for the flight</a>"), "no way to save");
    let answer = device.save(&url).await;
    assert!(answer.contains("<h1>Saved for the flight</h1>"), "{answer}");
    let home = device.get("/").await;
    assert!(
        home.contains(">The &amp; News</a><small>Saved just now"),
        "{home}"
    );

    // Fresh, so it comes from here alone.
    *site.lock().unwrap() = page("Evening");
    let copy = device.open(&url).await;
    assert!(copy.contains("Saved just now, without your sign-in."));
    assert!(copy.contains("Morning") && copy.contains(&story));
    assert!(!copy.contains("newer version"));

    device.age_pages();
    let before = pool.metrics().await.bytes_rx;
    let copy = device.open(&url).await;
    assert!(copy.contains("Saved 1 hour ago") && copy.contains("Morning"));
    let loaded = pool.metrics().await.bytes_rx - before;
    assert!(loaded < 20_000, "loaded {loaded} bytes for a new headline");
    assert!(copy.contains("There is a newer version.") && copy.ends_with("Show it</a></p>"));
    let newer = device.open(&url).await;
    assert!(newer.contains("Evening") && newer.contains(&story));

    device.age_pages();
    let copy = device.open(&url).await;
    assert!(!copy.contains("newer version"), "nothing had changed");
    assert!(device.open(&url).await.contains("Saved just now"));

    // Another address box entry, written another way, is the same page.
    assert!(is_page_saved(
        &SavedPages::new(&device.dir),
        &format!(" {url}#top")
    ));
    let origin = format!("http://{}", device.http);
    let home = device.press("/remove", &url, &origin).await;
    assert!(home.contains("<h1>Page removed</h1>") && !home.contains("The &amp; News"));
    assert!(!is_page_saved(&SavedPages::new(&device.dir), &url));
}

#[tokio::test]
async fn a_saved_page_opens_without_a_connection_or_a_relay() {
    let (url, _site) = start_site(format!("<body><p>{}</p></body>", noise(2))).await;
    let (device, _pool) = Device::boosted("saved-offline", true).await;
    device.save(&url).await;
    device.age_pages();

    let http = free_addr().await;
    serve(run_direct_listeners(
        Arc::new(DirectAccelerator::new()),
        free_addr().await.to_string(),
        http.to_string(),
        Some(SavedPages::new(&device.dir)),
    ))
    .await;
    let direct = Device {
        http,
        dir: device.dir.clone(),
    };
    let copy = direct.open(&url).await;
    assert!(copy.contains(&noise(2)) && copy.contains("Saved 1 hour ago"));
    assert!(!copy.contains("newer version"));
    let other = direct.open("https://example.com/").await;
    assert!(other.contains("<h1>This page is not saved</h1>"), "{other}");
    assert!(direct
        .get("/")
        .await
        .contains("<h2>Saved for your flight</h2>"));

    // A relay that nothing reaches, as over the ocean.
    let relay = format!("ws://{}", free_addr().await);
    let mut config = PoolConfig::default();
    config.relay_addr = relay;
    config.allow_insecure_ws = true;
    let unreachable = CarrierPool::start_ws(config);
    let cut_off = Device {
        http: free_addr().await,
        dir: device.dir.clone(),
    };
    cut_off.listen(unreachable.unwrap(), true).await;
    let copy = cut_off.open(&url).await;
    assert!(copy.contains(&noise(2)));
    assert!(copy.contains("SkyMux could not check for a newer version."));
}

#[tokio::test]
async fn other_sites_and_apps_cannot_use_the_list() {
    let (url, _site) = start_site(format!("<body><p>{}</p></body>", noise(3))).await;
    let (device, _pool) = Device::boosted("saved-private", false).await;
    for origin in ["null", "http://evil.example", ""] {
        let answer = device.press("/save", &url, origin).await;
        assert!(answer.starts_with("HTTP/1.1 403 "), "{answer}");
    }
    let ask = format!("/save?url={}", percent_encode_url(&url));
    assert!(device
        .get(&ask)
        .await
        .contains("Save this page for the flight?"));
    assert!(!is_page_saved(&SavedPages::new(&device.dir), &url));

    device.save(&url).await;
    assert!(is_page_saved(&SavedPages::new(&device.dir), &url));
    // On a phone every app can open the local page, so the list stays in SkyMux's own.
    assert!(!device.get("/").await.contains(&url));
    let origin = format!("http://{}", device.http);
    for path in ["/remove", "/update"] {
        let answer = device.press(path, &url, &origin).await;
        assert!(answer.starts_with("HTTP/1.1 403 "), "{answer}");
    }
    let secret = device.save(&format!("{url}?token=1")).await;
    assert!(secret.contains("This link may hold a secret"), "{secret}");
}

#[tokio::test]
async fn update_all_brings_every_page_up_to_date() {
    let page = |lead: &str| format!("<body><h1>{lead}</h1><p>{}</p></body>", noise(4));
    let (device, _pool) = Device::boosted("saved-all", true).await;
    let mut sites = Vec::new();
    // More than the relay loads for one person at a time.
    for _ in 0..7 {
        let (url, site) = start_site(page("Morning")).await;
        let answer = device.save(&url).await;
        assert!(answer.contains("<h1>Saved for the flight</h1>"), "{answer}");
        *site.lock().unwrap() = page("Evening");
        sites.push(url);
    }
    let origin = format!("http://{}", device.http);
    let home = device.press("/update", "", &origin).await;
    assert!(
        home.contains("Every saved page is up to date.") && home.matches("<li>").count() == 7,
        "{home}"
    );
    for url in sites {
        assert!(device.open(&url).await.contains("Evening"));
    }
}
