//! Express pages end to end: browser request, client, relay and site.

use crate::common::{
    free_addr, http_get_raw, loopback_egress_policy, percent_encode_url, start_engine,
    start_test_pool, start_test_pool_with_addr, wait_for_carriers,
};
use skymux_client::ClientListenConfig;
use skymux_core::{CarrierPool, PoolConfig};
use skymux_eval::geo_sim::{GeoLinkSimulator, LinkProfile};
use skymux_net::{build_client_tls_config, EgressPolicy};
use std::net::SocketAddr;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Text that hardly compresses, about 200 KB on the wire.
fn long_text() -> &'static str {
    static TEXT: LazyLock<String> = LazyLock::new(|| {
        let mut n = 1u64;
        let words = std::iter::repeat_with(|| {
            n = n.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            format!("{:08x} ", n >> 32)
        });
        format!(
            "<body><p>{}</p></body>",
            words.take(45_000).collect::<String>()
        )
    });
    &TEXT
}

/// A site with a page, its parts, and an app that is blank without scripts. Records every request.
async fn start_site() -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = requests.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let log = log.clone();
            tokio::spawn(async move {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    if sock.read_buf(&mut head).await.unwrap_or(0) == 0 {
                        return;
                    }
                }
                let head = String::from_utf8(head).unwrap();
                let path = head.split(' ').nth(1).unwrap();
                let (kind, body) = match path.split('?').next().unwrap() {
                    "/news" => (
                        "text/html; charset=latin1",
                        &b"<head><link rel=stylesheet href=/s.css></head><body><h1 class=big>Caf\xe9</h1>\
                          <img src=/i.svg><img src=http://10.0.0.1/x.png><script src=/a.js></script>\
                          <a href=/two>next</a><img src=/i.svg></body>"[..],
                    ),
                    "/s.css" => ("text/css", &b".big{color:red}.gone{color:blue}"[..]),
                    "/more" => ("text/html", &b"<body><p>More</p><img src=/late.svg><img src=/gone.png></body>"[..]),
                    "/i.svg" | "/late.svg" => ("image/svg+xml", &b"<svg xmlns='http://www.w3.org/2000/svg'/>"[..]),
                    "/app" => ("text/html", &b"<body><div id=root></div><script>x</script></body>"[..]),
                    "/shop" => (
                        "text/html",
                        &b"<body><p>Shop</p><form action=/find-it?old=1><input name=q></form></body>"[..],
                    ),
                    "/find-it" if path.ends_with("?q=red+shoes") => ("text/html", &b"<body><p>Two red shoes</p></body>"[..]),
                    "/long" => ("text/html", long_text().as_bytes()),
                    _ => ("text/plain", &b"plain"[..]),
                };
                log.lock().unwrap().push(head);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nSet-Cookie: id=1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(&[head.as_bytes(), body].concat()).await;
            });
        }
    });
    (addr, requests)
}

struct Browser(SocketAddr);

impl Browser {
    async fn new(tag: &str, egress: EgressPolicy) -> Self {
        let (_tmp, pool) = start_test_pool(tag, egress).await;
        Self::over(pool).await
    }

    async fn over(pool: Arc<CarrierPool>) -> Self {
        let http = free_addr().await;
        let config = ClientListenConfig {
            socks_listen: free_addr().await.to_string(),
            http_listen: http.to_string(),
            accel_listen: None,
            control_listen: None,
            ..ClientListenConfig::default()
        };
        start_engine(pool, config).await;
        Self(http)
    }

    async fn get(&self, path: &str, extra: &str) -> String {
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {}\r\nUser-Agent: Test/1\r\nCookie: secret=1\r\n\
             Referer: http://elsewhere.example/\r\nAccept-Language: da\r\n{extra}\r\n",
            self.0
        );
        String::from_utf8(http_get_raw(self.0, &req).await).unwrap()
    }

    async fn express(&self, url: &str) -> String {
        let path = format!("/page?url={}", percent_encode_url(url));
        self.get(&path, "Sec-Fetch-Dest: document\r\n").await
    }
}

#[tokio::test]
async fn a_search_in_a_page_opens_its_answer() {
    let (site, _) = start_site().await;
    let browser = Browser::new("express-search", loopback_egress_policy()).await;
    let shop = browser.express(&format!("http://{site}/shop")).await;
    let form = format!("form-action http://{}/find;", browser.0);
    assert!(shop.contains(&form), "{shop}");
    let action = format!("http://{site}/find-it?old=1");
    assert!(
        shop.contains(&format!("name=\"url\" value=\"{action}\"")),
        "{shop}"
    );

    let sent = format!("/find?url={}&q=red+shoes", percent_encode_url(&action));
    let step = browser.get(&sent, "Sec-Fetch-Dest: document\r\n").await;
    let (_, next) = step.split_once("content=\"0;url=").unwrap();
    let (next, _) = next.split_once('"').unwrap();
    let answer = browser.get(next, "").await;
    assert!(answer.contains("Two red shoes"), "{answer}");
}

#[tokio::test]
async fn a_page_arrives_whole_and_the_site_learns_nothing_extra() {
    let (site, requests) = start_site().await;
    let browser = Browser::new("express-page", loopback_egress_policy()).await;
    let page = browser.express(&format!("http://{site}/news")).await;

    assert!(page.starts_with("HTTP/1.1 200 OK\r\n"), "{page}");
    assert!(page
        .contains("Content-Security-Policy: default-src 'none'; img-src data: http://127.0.0.1:"));
    assert!(page.contains("; sandbox allow-forms allow-top-navigation-by-user-activation\r\n"));
    assert!(page.contains(">Café</h1>"), "{page}");
    assert!(page.contains(".big{color:red}") && !page.contains(".gone"));
    assert!(page.contains("/picture?") && !page.contains("data:image"));
    assert!(!page.contains("<script"));
    let next = percent_encode_url(&format!("http://{site}/two"));
    assert!(page.contains(&format!("/page?url={next}")), "{page}");
    assert!(page.contains("Open the full page</a>"));
    assert!(!page.contains("connection dropped"));

    let requests = requests.lock().unwrap();
    let mut paths: Vec<_> = requests.iter().map(|r| r.split(' ').nth(1)).collect();
    paths.sort_unstable();
    assert_eq!(paths, [Some("/i.svg"), Some("/news"), Some("/s.css")]);
    for request in requests.iter() {
        let lower = request.to_ascii_lowercase();
        assert!(
            !lower.contains("cookie") && !lower.contains("referer"),
            "{request}"
        );
        assert!(request.contains("User-Agent: Test/1") && request.contains("Accept-Language: da"));
    }
}

#[tokio::test]
async fn pages_that_express_cannot_improve_open_directly() {
    let (site, requests) = start_site().await;
    let browser = Browser::new("express-direct", loopback_egress_policy()).await;
    for path in ["/app", "/file"] {
        let url = format!("http://{site}{path}");
        let answer = browser.express(&url).await;
        assert!(answer.starts_with("HTTP/1.1 302 "), "{answer}");
        assert!(answer.contains(&format!("Location: {url}\r\n")), "{answer}");
    }
    let seen = requests.lock().unwrap().len();
    let private = format!("http://{site}/news?access_token=1");
    let answer = browser.express(&private).await;
    assert!(
        answer.contains(&format!("Location: {private}\r\n")),
        "{answer}"
    );
    assert_eq!(
        requests.lock().unwrap().len(),
        seen,
        "the relay saw a secret"
    );
}

#[tokio::test]
async fn private_networks_stay_out_of_reach() {
    let (site, requests) = start_site().await;
    let browser = Browser::new("express-egress", EgressPolicy::default()).await;
    let answer = browser.express(&format!("http://{site}/news")).await;
    assert!(answer.starts_with("HTTP/1.1 502 "), "{answer}");
    assert!(answer.contains("The SkyMux server does not connect to that address."));
    assert!(answer.contains("Open the full page</a>"));
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_start_page_opens_and_other_sites_cannot_load_pages_unseen() {
    let (site, requests) = start_site().await;
    let browser = Browser::new("express-start", loopback_egress_policy()).await;
    for path in ["/", "/page", "/page?url="] {
        let start = browser.get(path, "").await;
        assert!(start.starts_with("HTTP/1.1 200 OK\r\n"), "{start}");
        assert!(start.contains("<form action=\"/page\">"));
    }
    let typo = browser.get("/page?url=weather+%22paris", "").await;
    assert!(typo.starts_with("HTTP/1.1 400 "), "{typo}");
    assert!(typo.contains("value=\"weather &quot;paris\""), "{typo}");

    let hidden = format!("/page?url=http://{site}/news");
    for dest in ["image", "script", "iframe", "empty"] {
        let answer = browser
            .get(&hidden, &format!("Sec-Fetch-Dest: {dest}\r\n"))
            .await;
        assert!(answer.starts_with("HTTP/1.1 403 "), "{answer}");
    }
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_page_arrives_whole_when_connections_freeze_under_it() {
    let (site, requests) = start_site().await;
    let (dir, relay, _pool) =
        start_test_pool_with_addr("express-freeze", loopback_egress_policy()).await;
    let link = LinkProfile {
        bandwidth_mbps: 2.5,
        jitter_ms: 0.0,
        ..LinkProfile::default()
    };
    let link = GeoLinkSimulator::start("127.0.0.1", 0, "127.0.0.1", relay.port(), link)
        .await
        .unwrap();
    let tls = build_client_tls_config(
        &dir.join("ca.crt"),
        &dir.join("client.crt"),
        &dir.join("client.key"),
    )
    .unwrap();
    let mut config = PoolConfig::default();
    config.relay_addr = format!("127.0.0.1:{}", link.port());
    config.server_name = "localhost".to_string();
    config.num_carriers = 8;
    let pool = CarrierPool::start(config, tls).unwrap();
    wait_for_carriers(&pool).await;
    let browser = Browser::over(pool).await;

    let url = format!("http://{site}/long");
    let freeze = async {
        tokio::time::sleep(Duration::from_millis(900)).await;
        assert!(link.blackhole_busiest(0).await && link.blackhole_busiest(0).await);
    };
    // The idle timeout that ends a frozen connection takes longer than this.
    let page = tokio::time::timeout(Duration::from_secs(8), browser.express(&url));
    let (page, ()) = tokio::join!(page, freeze);
    let page = page.expect("the page waited for a frozen connection");
    assert!(page.contains(&long_text()[6..400_000]), "parts are missing");
    assert!(!page.contains("connection dropped"));
    assert_eq!(
        requests.lock().unwrap().len(),
        1,
        "the site was loaded again"
    );
}

#[tokio::test]
async fn the_next_page_of_a_site_costs_less() {
    let (site, _) = start_site().await;
    let (_tmp, pool) = start_test_pool("express-recent", loopback_egress_policy()).await;
    let browser = Browser::over(pool.clone()).await;
    let mut pages = Vec::new();
    let mut costs = Vec::new();
    // The site answers every address under /long with the same text.
    for path in ["/long?first", "/long?second"] {
        let before = pool.metrics().await.bytes_rx;
        let page = browser.express(&format!("http://{site}{path}")).await;
        costs.push(pool.metrics().await.bytes_rx - before);
        pages.push(page.split_once("Open the full page").unwrap().1.to_string());
    }
    assert!(pages[0].contains("</body>") && pages[0] == pages[1]);
    assert!(costs[1] * 10 < costs[0] * 8, "{costs:?}");
}

/// The picture addresses in a page.
fn pictures(page: &str) -> Vec<String> {
    let found = page.split("url(/picture?").skip(1);
    let found = found.map(|rest| format!("/picture?{}", rest.split(')').next().unwrap()));
    found.collect()
}

#[tokio::test]
async fn pictures_follow_the_page_and_the_browser_asks_for_them() {
    let (site, requests) = start_site().await;
    let browser = Browser::new("express-pictures", loopback_egress_policy()).await;
    let asked = || {
        let requests = requests.lock().unwrap();
        let pictures = requests.iter().filter(|r| r.starts_with("GET /i.svg"));
        pictures.count()
    };

    let page = browser.express(&format!("http://{site}/news")).await;
    assert!(!page.contains("data:image"), "{page}");
    let pictures = pictures(&page);
    assert_eq!(pictures.len(), 2, "{page}");

    let image = "Sec-Fetch-Dest: image\r\n";
    let picture = browser.get(&pictures[0], image).await;
    assert!(picture.contains("Content-Type: image/svg+xml") && picture.contains("<svg"));
    // The site is asked once, whether the page or the browser wanted it.
    assert_eq!(browser.get(&pictures[0], image).await, picture);
    assert_eq!(asked(), 1);

    // A website can guess an address, but not the name in it.
    let guess = format!(
        "/picture?000000000000{}",
        percent_encode_url(&format!("http://{site}/i.svg"))
    );
    assert!(browser.get(&guess, image).await.starts_with("HTTP/1.1 403"));
    let script = browser
        .get(&pictures[0], "Sec-Fetch-Dest: script\r\n")
        .await;
    assert!(script.starts_with("HTTP/1.1 403"));

    // Pictures come whether or not anyone asks for them.
    let page = browser.express(&format!("http://{site}/news?other")).await;
    assert!(page.contains("/picture?"));
    let more = browser.express(&format!("http://{site}/more")).await;
    assert!(more.contains("/picture?"), "{more}");
    let late = || {
        requests
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.starts_with("GET /late.svg"))
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        while !late() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();

    // One that did not load is not asked for again, or a style could tell the site what the reader
    // does.
    let gone = more
        .split("url(/picture?")
        .find(|rest| rest.contains("gone.png"));
    let gone = format!("/picture?{}", gone.unwrap().split(')').next().unwrap());
    let before = requests.lock().unwrap().len();
    for _ in 0..2 {
        let answer = browser.get(&gone, image).await;
        assert!(answer.starts_with("HTTP/1.1 403"), "{answer}");
    }
    assert_eq!(requests.lock().unwrap().len(), before);
}
