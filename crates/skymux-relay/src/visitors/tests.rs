//! What someone without SkyMux gets, and what neither they nor a hostile page can do.

use super::*;
use crate::dns::{build_edge_tls_config, DnsCache};
use crate::http::LargeRequests;
use std::io::Read;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::net::TcpListener;

fn origin(config: RelayConfig) -> OriginFetcher {
    OriginFetcher {
        config: Arc::new(config),
        dns_cache: Arc::new(DnsCache::new(0, 16)),
        upstream: build_edge_tls_config(None).unwrap(),
        owner: None,
    }
}

fn open_policy() -> EgressPolicy {
    EgressPolicy {
        allow_loopback: true,
        allow_private: true,
        allowed_ports: None,
    }
}

fn config() -> RelayConfig {
    RelayConfig {
        express_pages: true,
        visitor_pages_per_day: 1000,
        egress_policy: open_policy(),
        ..RelayConfig::default()
    }
}

async fn website(visitors: Visitors) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let visitors = Arc::new(visitors);
    tokio::spawn(async move {
        while let Ok((mut tcp, peer)) = listener.accept().await {
            let visitors = visitors.clone();
            tokio::spawn(async move {
                let large = LargeRequests::default();
                let request = HttpRequest::read(&mut tcp, peer.ip(), &large).await;
                let (request, _place) = request.unwrap();
                let _ = visitors.serve(&mut tcp, &request).await;
            });
        }
    });
    addr
}

/// A website whose visitors may reach this machine, which real ones never can.
async fn lenient_website() -> SocketAddr {
    let config = config();
    website(Visitors::with_config(&origin(config.clone()), config).unwrap()).await
}

/// A site with one page, and how often it was asked.
async fn site(status: &'static str, body: String) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let loads = Arc::new(AtomicUsize::new(0));
    let count = loads.clone();
    tokio::spawn(async move {
        while let Ok((mut tcp, _)) = listener.accept().await {
            count.fetch_add(1, Ordering::Relaxed);
            let _ = tcp.read(&mut [0; 4096]).await;
            let answer = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nSet-Cookie: a=b\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = tcp.write_all(answer.as_bytes()).await;
        }
    });
    (url, loads)
}

struct Got {
    head: String,
    body: Vec<u8>,
}

impl Got {
    fn text(&self) -> String {
        let is = |name: &str| self.head.contains(&format!("Content-Encoding: {name}\r\n"));
        let body = if is("zstd") {
            zstd::decode_all(&self.body[..]).unwrap()
        } else if is("gzip") {
            let mut body = Vec::new();
            let mut unpacked = flate2::read::GzDecoder::new(&self.body[..]);
            unpacked.read_to_end(&mut body).unwrap();
            body
        } else {
            self.body.clone()
        };
        String::from_utf8(body).unwrap()
    }

    fn cookie(&self) -> String {
        let (_, rest) = self.head.split_once("Set-Cookie: ").unwrap();
        rest.split_once(';').unwrap().0.to_string()
    }
}

async fn get(website: SocketAddr, target: &str, headers: &str) -> Got {
    let mut tcp = TcpStream::connect(website).await.unwrap();
    let request = format!("GET {target} HTTP/1.1\r\nHost: sky.example\r\n{headers}\r\n");
    tcp.write_all(request.as_bytes()).await.unwrap();
    let mut all = Vec::new();
    tcp.read_to_end(&mut all).await.unwrap();
    let end = all.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    let head = String::from_utf8(all[..end].to_vec()).unwrap();
    let mut rest = &all[end..];
    let mut body = Vec::new();
    if head.contains("Transfer-Encoding: chunked") {
        loop {
            let line = rest.windows(2).position(|w| w == b"\r\n").unwrap();
            let len = std::str::from_utf8(&rest[..line]).unwrap();
            let len = usize::from_str_radix(len, 16).unwrap();
            body.extend_from_slice(&rest[line + 2..line + 2 + len]);
            rest = &rest[line + 4 + len..];
            if len == 0 {
                break;
            }
        }
    } else {
        body = rest.to_vec();
    }
    Got { head, body }
}

fn read(url: &str) -> String {
    let url: String = url::form_urlencoded::byte_serialize(url.as_bytes()).collect();
    format!("/read?url={url}")
}

const FROM_HERE: &str = "Sec-Fetch-Site: same-origin\r\nSec-Fetch-Dest: document\r\n";
const FROM_ELSEWHERE: &str = "Sec-Fetch-Site: cross-site\r\nSec-Fetch-Dest: document\r\n";

#[tokio::test]
async fn a_page_arrives_whole_and_its_links_work_for_this_visitor_only() {
    let website = lenient_website().await;
    let text = "Hello from the ground. ".repeat(2000);
    let (url, loads) = site(
        "200 OK",
        format!("<body><p>{text}</p><a href=/next>Next</a><form action=/s><input type=search name=q></form></body>"),
    )
    .await;
    for packing in ["zstd", "gzip", "identity"] {
        let headers = format!("{FROM_HERE}Accept-Encoding: {packing}\r\n");
        let got = get(website, &read(&url), &headers).await;
        assert!(got.head.starts_with("HTTP/1.1 200 OK\r\n"), "{}", got.head);
        assert!(got.text().contains(&text), "{packing}");
        assert!(got.text().contains("which can read it"), "{packing}");
    }
    let got = get(website, &read(&url), FROM_HERE).await;
    let (cookie, page) = (got.cookie(), got.text());
    let link = page
        .split("href=\"")
        .find(|rest| rest.contains("%2Fnext\""));
    let link = link.unwrap().split_once('"').unwrap().0.to_string();
    assert!(link.starts_with("/read/"), "{link}");
    assert!(page.contains(&format!(
        "action=\"{}/find\"",
        link.split_once('?').unwrap().0
    )));

    // A sandboxed page is another site to the browser.
    let before = loads.load(Ordering::Relaxed);
    let mine = format!("{FROM_ELSEWHERE}Cookie: x=y; {cookie}\r\n");
    assert!(get(website, &link, &mine).await.text().contains(&text));
    assert_eq!(loads.load(Ordering::Relaxed), before + 1);
    let search = format!(
        "{}/find?url={}s&q=wings",
        link.split_once('?').unwrap().0,
        url.replace(':', "%3A").replace('/', "%2F")
    );
    assert!(get(website, &search, &mine).await.text().contains(&text));
    assert_eq!(loads.load(Ordering::Relaxed), before + 2);

    // Safari asks again after going back, and names no website.
    let back = format!("Sec-Fetch-Site: none\r\nCookie: {cookie}\r\n");
    assert!(get(website, &read(&url), &back)
        .await
        .text()
        .contains(&text));
    let unseen = get(website, &read(&format!("{url}other")), &back).await;
    assert!(unseen.text().contains("Read 127.0.0.1?"));
    let before = before + 1;

    // The same link opens nothing for anyone else.
    let stranger = get(website, &link, FROM_ELSEWHERE).await;
    assert!(stranger.text().contains("Read 127.0.0.1?"));
    let other_cookie = format!("{FROM_ELSEWHERE}Cookie: {COOKIE}={}\r\n", "ab".repeat(16));
    let other = get(website, &link, &other_cookie).await;
    assert!(other.text().contains("Read 127.0.0.1?"));
    assert_eq!(loads.load(Ordering::Relaxed), before + 2);
}

#[tokio::test]
async fn links_from_elsewhere_show_the_address_and_load_nothing() {
    let website = lenient_website().await;
    let (url, loads) = site("200 OK", "<body>Win a prize</body>".to_string()).await;
    let typed_or_mailed = "Sec-Fetch-Site: none\r\nSec-Fetch-Dest: document\r\n";
    for headers in [
        FROM_ELSEWHERE,
        typed_or_mailed,
        "",
        "Sec-Fetch-Site: same-site\r\n",
    ] {
        let got = get(website, &read(&url), headers).await;
        assert!(got.text().contains(&url), "{headers}");
        assert!(!got.text().contains("prize"), "{headers}");
    }
    // Nor as part of a page, even from here.
    let framed = "Sec-Fetch-Site: same-origin\r\nSec-Fetch-Dest: iframe\r\n";
    let got = get(website, &read(&url), framed).await;
    assert!(got.head.starts_with("HTTP/1.1 403 "), "{}", got.head);
    assert_eq!(loads.load(Ordering::Relaxed), 0);

    let hostile = get(
        website,
        "/read?url=https://a.b/%22%3E%3Cscript%3Ex()%3C/script%3E",
        FROM_ELSEWHERE,
    )
    .await;
    assert!(!hostile.text().contains("<script"), "{}", hostile.text());
}

#[tokio::test]
async fn a_page_has_no_part_in_this_website() {
    let website = lenient_website().await;
    // Text that looks like a link the relay wrote, inside an attribute with other quotes.
    let trick =
        "<p title='href=\"/page?url=https%3A%2F%2Fa.b%2F%3Ftoken%3D%27 class=broken\"'>x</p>";
    let (url, _) = site(
        "200 OK",
        format!("<body onload=x()><script>x()</script><form method=post action=/login><input type=password name=p></form>{trick}<a href='/reset?token=1'>Reset</a>{}</body>", "<p>Plenty of text to read here.</p>".repeat(60)),
    )
    .await;
    let got = get(website, &read(&url), FROM_HERE).await;
    let policy = got
        .head
        .lines()
        .find(|l| l.starts_with("Content-Security-Policy:"))
        .unwrap();
    for rule in [
        "default-src 'none'",
        "img-src data:;",
        "form-action http://sky.example/read/",
        "frame-ancestors 'none'",
        "sandbox allow-forms allow-top-navigation-by-user-activation",
    ] {
        assert!(policy.contains(rule), "{rule}: {policy}");
    }
    assert!(
        !policy.contains("script") && !policy.contains("allow-same-origin"),
        "{policy}"
    );
    assert_eq!(
        got.head.matches("Set-Cookie").count(),
        1,
        "the site's cookie is dropped"
    );
    let page = got.text();
    assert!(!page.contains("<script") && !page.contains("x()"), "{page}");
    assert!(
        !page.contains("action=\"/login") && !page.contains("name=p"),
        "{page}"
    );
    assert!(!page.contains("' class=broken"), "{page}");
    // It may hold a secret, so it goes to the site itself.
    assert!(
        page.contains(&format!("href=\"{url}reset?token=1\"")),
        "{page}"
    );
}

#[tokio::test]
async fn visitors_reach_no_private_address_even_where_devices_may() {
    let strict = Visitors::new(&origin(config())).unwrap().unwrap();
    let policy = &strict.origin.config.egress_policy;
    for refused in [
        "127.0.0.1:443",
        "10.0.0.1:443",
        "169.254.169.254:443",
        "[::1]:443",
        "[fd00::1]:443",
        "[::ffff:10.0.0.1]:443",
        "93.184.216.34:80",
        "93.184.216.34:25",
    ] {
        assert!(
            policy.check_addr(refused.parse().unwrap()).is_err(),
            "{refused}"
        );
    }
    assert!(policy
        .check_addr("93.184.216.34:443".parse().unwrap())
        .is_ok());

    let website = website(strict).await;
    let (url, loads) = site("200 OK", "<body>Inside</body>".to_string()).await;
    let by_name = url.replace("127.0.0.1", "localhost.");
    for url in [&url, &by_name] {
        let got = get(website, &read(url), FROM_HERE).await;
        assert!(got.head.starts_with("HTTP/1.1 502 "), "{url}: {}", got.head);
    }
    assert_eq!(loads.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn off_unless_the_operator_sets_a_number_and_allows_express() {
    for (express_pages, visitor_pages_per_day) in [(true, 0), (false, 10)] {
        let config = RelayConfig {
            express_pages,
            visitor_pages_per_day,
            ..RelayConfig::default()
        };
        assert!(Visitors::new(&origin(config)).unwrap().is_none());
    }
    assert!(!RelayConfig::default().has_visitors());
}

#[tokio::test]
async fn pages_without_a_small_copy_and_pages_over_the_limit_lead_to_the_full_page() {
    let limited = RelayConfig {
        visitor_pages_per_day: 4,
        ..config()
    };
    let website = website(Visitors::with_config(&origin(limited.clone()), limited).unwrap()).await;
    let (url, loads) = site("403 Forbidden", "No".to_string()).await;
    let got = get(website, &read(&url), FROM_HERE).await;
    assert!(
        got.text().contains(&format!("content=\"0;url={url}\"")),
        "{}",
        got.text()
    );
    let got = get(website, &read(&url), FROM_HERE).await;
    assert!(got.head.starts_with("HTTP/1.1 429 "), "{}", got.head);
    assert!(got.text().contains(&format!("href=\"{url}\"")));
    assert_eq!(loads.load(Ordering::Relaxed), 1);
}

#[test]
fn words_are_searched_for_and_private_ones_go_to_the_search_engine_itself() {
    let page = |typed: &str| match read_wanted(&read(typed)[6..], false) {
        Wanted::Page(url) => format!("page {url}"),
        Wanted::Directly(url) => format!("directly {url}"),
        Wanted::Start => "start".to_string(),
    };
    assert_eq!(page("example.com"), "page https://example.com/");
    assert_eq!(
        page("weather in paris"),
        "page https://html.duckduckgo.com/html/?q=weather+in+paris"
    );
    assert!(page("me@example.com booking").starts_with("directly https://html.duckduckgo"));
    assert!(page("https://a.b/?token=1").starts_with("directly https://a.b/"));
    for nothing in [
        "",
        " ",
        "javascript://x",
        "file:///etc/passwd",
        &"x".repeat(9000),
    ] {
        assert_eq!(page(nothing), "start", "{nothing}");
    }
}
