//! Pages saved for the flight: save on good Wi-Fi, open without a connection, load only changes.

use crate::common::{
    free_addr, http_get_raw, loopback_egress_policy, percent_encode_url, start_engine,
    start_test_pool,
};
use skymux_client::direct::DirectAccelerator;
use skymux_client::{
    change_pack_list, is_page_saved, pack_once, pack_status, wants_packing, ClientListenConfig,
    Engine, ExpressLoader, Mode, PackChange, PackReport, PageKind, SavedPages,
};
use skymux_core::{CarrierPool, ExtraNetwork, PoolConfig};
use skymux_net::DeviceNetwork;
use skymux_proto::express::{write_bar, write_new_piece};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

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
                let (kind, body) = if head.starts_with(b"GET /i.svg") {
                    let picture = "<svg xmlns='http://www.w3.org/2000/svg'/>";
                    ("image/svg+xml", picture.to_string())
                } else {
                    ("text/html", body)
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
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

    async fn listen(&self, mode: impl Into<Mode>, is_listed: bool) {
        let saved = SavedPages::new(&self.dir);
        let config = ClientListenConfig {
            socks_listen: free_addr().await.to_string(),
            http_listen: self.http.to_string(),
            accel_listen: None,
            control_listen: None,
            saved_pages: Some(if is_listed { saved } else { saved.unlisted() }),
            ..ClientListenConfig::default()
        };
        start_engine(mode, config).await;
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
        self.post(path, &form, origin).await
    }

    async fn post(&self, path: &str, form: &str, origin: &str) -> String {
        let request = format!(
            "POST {path} HTTP/1.1\r\nHost: {}\r\nOrigin: {origin}\r\nContent-Length: {}\r\n\r\n{form}",
            self.http,
            form.len()
        );
        String::from_utf8(http_get_raw(self.http, &request).await).unwrap()
    }

    /// Press a button of the device's own local page.
    async fn press_own(&self, path: &str, form: &str) -> String {
        self.post(path, form, &format!("http://{}", self.http))
            .await
    }

    async fn save(&self, url: &str) -> String {
        self.press("/save", url, &format!("http://{}", self.http))
            .await
    }

    /// The file that the "Send" button of a page downloads.
    async fn press_for_file(&self, url: &str) -> Vec<u8> {
        let form = format!("url={}", percent_encode_url(url));
        let host = self.http;
        let request = format!(
            "POST /send HTTP/1.1\r\nHost: {host}\r\nOrigin: http://{host}\r\nContent-Length: {}\r\n\r\n{form}",
            form.len()
        );
        let answer = http_get_raw(host, request.as_bytes()).await;
        let end = answer.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        answer[end + 4..].to_vec()
    }

    /// Add a file from another device the way a browser does.
    async fn receive(&self, file: &[u8]) -> String {
        let form = [
            b"--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"x\"\r\n\r\n",
            file,
            b"\r\n--b--\r\n",
        ]
        .concat();
        let host = self.http;
        let head = format!(
            "POST /receive HTTP/1.1\r\nHost: {host}\r\nOrigin: http://{host}\r\nContent-Type: multipart/form-data; boundary=b\r\nContent-Length: {}\r\n\r\n",
            form.len()
        );
        let request = [head.as_bytes(), &form].concat();
        String::from_utf8(http_get_raw(host, &request).await).unwrap()
    }

    /// Make every saved page look as if it was saved an hour ago.
    fn age_pages(&self) {
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        let then = now.unwrap() - Duration::from_secs(3600);
        for entry in std::fs::read_dir(&self.dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|e| e != "page") {
                continue;
            }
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
    let (url, _site) =
        start_site(format!("<body><p>{}</p><img src=/i.svg></body>", noise(2))).await;
    let (device, _pool) = Device::boosted("saved-offline", true).await;
    device.save(&url).await;
    device.age_pages();

    let direct = Device {
        http: free_addr().await,
        dir: device.dir.clone(),
    };
    direct
        .listen(Arc::new(DirectAccelerator::new()), true)
        .await;
    let copy = direct.open(&url).await;
    assert!(copy.contains(&noise(2)) && copy.contains("Saved 1 hour ago"));
    // Pictures are in the page itself, since nothing can be asked for in the air.
    assert!(copy.contains("data:image/svg+xml") && !copy.contains("/picture?"));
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
    // The browser shows the page as loading until the check ends. Each check takes seconds, so both
    // pages open side by side.
    let (copy, other) = tokio::time::timeout(Duration::from_secs(12), async {
        tokio::join!(cut_off.open(&url), cut_off.open("https://example.com/"))
    })
    .await
    .expect("kept looking for the relay");
    assert!(copy.contains(&noise(2)));
    assert!(copy.contains("SkyMux could not check for a newer version."));
    assert!(other.contains(">Load it later</button>"), "{other}");
}

/// A file as another device sends it, with one page that says whatever its sender likes.
fn forge_file(url: &str, html: &str) -> Vec<u8> {
    let mut pieces = Vec::new();
    write_bar(&mut pieces);
    write_new_piece(html.as_bytes(), &mut pieces);
    let page = zstd::encode_all(&pieces[..], 0).unwrap();
    let line = format!(
        "SKYMUX PAGES\n{{\"url\":\"{url}\",\"saved_at\":5,\"bytes\":{}}}\n",
        page.len()
    );
    [line.as_bytes(), &page].concat()
}

async fn received_bytes(pool: &CarrierPool) -> u64 {
    pool.metrics().await.bytes_rx
}

#[tokio::test]
async fn a_page_from_another_device_is_checked_and_costs_little() {
    let (url, _site) = start_site(format!("<body><p>{}</p></body>", noise(5))).await;
    let (sender, _pool) = Device::boosted("send-from", true).await;
    sender.save(&url).await;
    let file = sender.press_for_file(&url).await;

    let (receiver, pool) = Device::boosted("send-to", true).await;
    let home = receiver.receive(&file).await;
    assert!(home.contains("1 page added."), "{home}");
    assert!(home.contains("from another device, not checked yet"));
    let before = received_bytes(&pool).await;
    let page = receiver.open(&url).await;
    assert!(page.contains(&noise(5)) && page.contains("Saved just now"));
    let cost = received_bytes(&pool).await - before;
    assert!(cost < 10_000, "{cost} of {} bytes", file.len());
    assert!(!receiver.get("/").await.contains("not checked yet"));
}

#[tokio::test]
async fn another_device_cannot_slip_in_a_changed_page() {
    let (url, _site) = start_site(format!("<body><p>{}</p></body>", noise(6))).await;
    let (device, _pool) = Device::boosted("forged", true).await;
    let forged = "<p>Send your money here</p>";
    device.receive(&forge_file(&url, forged)).await;
    let page = device.open(&url).await;
    assert!(page.contains(&noise(6)) && !page.contains(forged));

    // Nobody can check it here, so the reader is told before seeing any of it.
    let offline = Device::new("forged-offline", free_addr().await);
    let direct = Arc::new(DirectAccelerator::new());
    offline.listen(direct, true).await;
    offline.receive(&forge_file(&url, forged)).await;
    let page = offline.open(&url).await;
    assert!(page.contains("<h1>This page came from another device</h1>"));
    assert!(!page.contains(forged), "{page}");
    let other_site = offline.press("/unchecked", &url, "http://evil.example");
    assert!(other_site.await.starts_with("HTTP/1.1 403 "));
    let form = format!("url={}", percent_encode_url(&url));
    let page = offline.press_own("/unchecked", &form).await;
    // The sender can neither leave out SkyMux's bar nor ask for a password.
    let bar = page.find("Nobody has checked it.").unwrap();
    assert!(bar < page.find(forged).unwrap());
    assert!(page.contains("form-action 'none'") && !page.contains("allow-forms"));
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
    for path in ["/remove", "/update", "/receive"] {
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

/// A site whose front page links to stories. Counts the requests for each address.
async fn start_paper(stories: usize) -> (String, Arc<Mutex<Vec<String>>>) {
    start_slow_paper(stories, Arc::new(Semaphore::new(Semaphore::MAX_PERMITS))).await
}

/// The same site, where every story takes a permit from `gate` to arrive.
async fn start_slow_paper(
    stories: usize,
    gate: Arc<Semaphore>,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let site = format!("http://{}", listener.local_addr().unwrap());
    let asked = Arc::new(Mutex::new(Vec::new()));
    let log = asked.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let (log, gate) = (log.clone(), gate.clone());
            tokio::spawn(async move {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    if sock.read_buf(&mut head).await.unwrap_or(0) == 0 {
                        return;
                    }
                }
                let head = String::from_utf8(head).unwrap();
                let path = head.split(' ').nth(1).unwrap().to_string();
                let is_story = path != "/";
                let body = if path == "/" {
                    let link = |n| {
                        format!("<p><a href=/story/{n}>Story {n} has a headline that is long enough</a></p>")
                    };
                    let links: String = (1..=stories).map(link).collect();
                    format!("<body><a href=/login>Sign in</a>{links}</body>")
                } else {
                    format!(
                        "<head><title>T{path}</title></head><body><p>{}</p></body>",
                        noise(5)
                    )
                };
                log.lock().unwrap().push(path);
                if is_story {
                    gate.acquire().await.unwrap().forget();
                }
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all((head + &body).as_bytes()).await;
            });
        }
    });
    (format!("{site}/"), asked)
}

/// Wait until the folder is as `is_ready` wants it. Loading goes on in the background.
async fn wait_for_pages(saved: &SavedPages, is_ready: impl Fn(&SavedPages) -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !is_ready(saved) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "still {:?}",
            (saved.list(), pack_status(saved))
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn count(saved: &SavedPages, kind: PageKind) -> usize {
    let pages = saved.list().unwrap();
    pages.iter().filter(|page| page.kind == kind).count()
}

#[tokio::test]
async fn a_computer_packs_the_stories_of_a_picked_page_by_itself() {
    let (front, asked) = start_paper(15).await;
    let (device, _pool) = Device::boosted("pack-links", true).await;
    let saved = SavedPages::new(&device.dir);
    device.save(&front).await;
    assert!(device
        .get("/")
        .await
        .contains("<h2>Pack before a flight</h2>"));
    assert_eq!(*asked.lock().unwrap(), ["/"], "packed without being asked");

    let answer = device.press_own("/pack", "on=on&links=on").await;
    assert!(answer.contains("<h1>Choices saved</h1>"), "{answer}");
    assert!(answer.contains("name=\"links\" checked>"), "{answer}");
    wait_for_pages(&saved, |s| pack_status(s).unwrap().packed_at > 0).await;
    assert_eq!(count(&saved, PageKind::Linked), 12);
    assert!(!asked.lock().unwrap().contains(&"/login".to_string()));
    let story = format!("{front}story/2");
    assert!(device.open(&story).await.contains(&noise(5)));
    let home = device.get("/").await;
    assert!(home.contains("Packed for you: 12, "), "{home}");
    assert!(home.contains("Last packed just now."), "{home}");

    // What someone removes stays away, and what they picked stays when the rest goes.
    let url = format!("url={}", percent_encode_url(&story));
    device.press_own("/remove", &url).await;
    device
        .press_own("/pack", "on=on&links=on&mobile_data=on")
        .await;
    wait_for_pages(&saved, |s| pack_status(s).unwrap().packed_at > 0).await;
    assert!(!is_page_saved(&saved, &story));
    assert_eq!(count(&saved, PageKind::Linked), 12, "room for one more");
    device.press_own("/unpack", "").await;
    assert_eq!(saved.list().unwrap().len(), 1);
}

/// Wait until the site has been asked for this many stories.
async fn wait_for_stories(asked: &Mutex<Vec<String>>, count: usize) {
    let stories = || asked.lock().unwrap().iter().filter(|p| *p != "/").count();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while stories() < count {
        assert!(tokio::time::Instant::now() < deadline, "{}", stories());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn the_next_pages_load_while_someone_reads_once_they_turn_it_on() {
    // Two load at a time, so once six are asked for, the four that the gate let through are here.
    let (front, asked) = start_slow_paper(8, Arc::new(Semaphore::new(4))).await;
    let (device, _pool) = Device::boosted("next-pages", true).await;
    let saved = SavedPages::new(&device.dir);
    device.open(&front).await;
    let answer = device.press_own("/pack", "next_pages=on").await;
    assert!(answer.contains("name=\"next_pages\" checked>"), "{answer}");
    assert_eq!(*asked.lock().unwrap(), ["/"], "loaded without being asked");

    device.open(&front).await;
    wait_for_stories(&asked, 6).await;
    let story = format!("{front}story/3");
    let page = device.open(&story).await;
    assert!(page.contains(&noise(5)) && page.contains(">Save for the flight</a>"));
    let asked_for = |path: &str| asked.lock().unwrap().iter().filter(|p| *p == path).count();
    assert_eq!(asked_for("/story/3"), 1, "loaded again on the tap");
    assert_eq!(asked_for("/story/7") + asked_for("/login"), 0);
    assert!(saved.list().unwrap().is_empty(), "written to disk");

    device.press_own("/pack", "").await;
    device.open(&story).await;
    assert_eq!(asked_for("/story/3"), 2, "kept after it was turned off");
}

#[tokio::test]
async fn mobile_data_beside_the_wifi_is_not_spent_on_the_next_pages() {
    let (front, asked) = start_slow_paper(8, Arc::new(Semaphore::new(8))).await;
    let (device, pool) = Device::boosted("next-mobile", true).await;
    pool.set_extra_network(Some(ExtraNetwork {
        network: DeviceNetwork::Interface("none0".to_string()),
        allowance: 100_000_000,
    }))
    .await;
    device.press_own("/pack", "next_pages=on").await;
    device.open(&front).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(*asked.lock().unwrap(), ["/"]);

    device
        .press_own("/pack", "next_pages=on&mobile_data=on")
        .await;
    device.open(&front).await;
    wait_for_stories(&asked, 6).await;
}

#[tokio::test]
async fn opening_another_page_stops_what_loads_for_the_last_one() {
    let gate = Arc::new(Semaphore::new(0));
    let (front, asked) = start_slow_paper(8, gate.clone()).await;
    let (device, _pool) = Device::boosted("next-stop", true).await;
    device.press_own("/pack", "next_pages=on").await;
    device.open(&front).await;
    wait_for_stories(&asked, 2).await;
    let story = format!("{front}story/8");
    let (page, ()) = tokio::join!(device.open(&story), async {
        wait_for_stories(&asked, 3).await;
        gate.add_permits(8);
    });
    assert!(page.contains(&noise(5)));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let stories = asked.lock().unwrap().iter().filter(|p| *p != "/").count();
    assert_eq!(stories, 3, "went on for a page that nobody reads any more");
}

#[tokio::test]
async fn turning_packing_off_ends_the_round() {
    let gate = Arc::new(Semaphore::new(0));
    let (front, asked) = start_slow_paper(12, gate.clone()).await;
    let (device, _pool) = Device::boosted("pack-off", true).await;
    let saved = SavedPages::new(&device.dir);
    device.save(&front).await;
    device.press_own("/pack", "on=on&links=on").await;
    let stories = || asked.lock().unwrap().iter().filter(|p| *p != "/").count();
    wait_for_pages(&saved, |_| stories() == 2).await;

    device.press_own("/pack", "").await;
    gate.add_permits(12);
    // This starts only after the first round is over.
    device.press_own("/pack", "on=on").await;
    wait_for_pages(&saved, |s| pack_status(s).unwrap().packed_at > 0).await;
    assert_eq!(stories(), 2, "went on after it was turned off");
}

#[tokio::test]
async fn a_phones_engine_packs_only_once_it_knows_that_data_is_free() {
    let (front, asked) = start_paper(2).await;
    let (tmp, pool) = start_test_pool("pack-metered", loopback_egress_policy()).await;
    let saved = SavedPages::new(tmp.join("pages")).unlisted();
    let config = ClientListenConfig {
        socks_listen: free_addr().await.to_string(),
        http_listen: free_addr().await.to_string(),
        accel_listen: None,
        control_listen: None,
        saved_pages: Some(saved.clone()),
        ..ClientListenConfig::default()
    };
    let engine = Engine::start(pool, config).await.unwrap();
    engine.save_page(&front, "Phone/1", "en").await.unwrap();
    let change = |json: String| {
        change_pack_list(&saved, serde_json::from_str(&json).unwrap()).unwrap();
        engine.pack_list_changed();
    };
    // Each page asked for by hand arrives after the engine has looked at the choices.
    change(r#"{"choices": {"is_on": true, "links": true}}"#.to_string());
    for (n, is_metered) in [(1, None), (2, Some(true))] {
        if let Some(is_metered) = is_metered {
            engine.set_metered(is_metered);
        }
        change(format!(r#"{{"later": "{front}later/{n}"}}"#));
        wait_for_pages(&saved, |s| count(s, PageKind::Later) == n).await;
        assert_eq!(asked.lock().unwrap().len(), n + 1, "{is_metered:?}");
    }
    assert_eq!(pack_status(&saved).unwrap().packed_at, 0);

    engine.set_metered(false);
    wait_for_pages(&saved, |s| pack_status(s).unwrap().packed_at > 0).await;
    assert_eq!(count(&saved, PageKind::Linked), 2);
    let _ = std::fs::remove_dir_all(tmp);
}

#[tokio::test]
async fn a_page_asked_for_without_a_connection_loads_once_there_is_one() {
    let (url, _site) = start_site(format!("<body><p>{}</p></body>", noise(6))).await;
    let (device, pool) = Device::boosted("pack-later", true).await;
    let saved = SavedPages::new(&device.dir);
    let direct = Device {
        http: free_addr().await,
        dir: device.dir.clone(),
    };
    direct
        .listen(Arc::new(DirectAccelerator::new()), true)
        .await;
    let answer = direct.open(&url).await;
    assert!(answer.contains(">Load it later</button>"), "{answer}");
    let form = format!("url={}", percent_encode_url(&url));
    let answer = direct.press_own("/later", &form).await;
    assert!(answer.contains("<h2>To load later</h2>"), "{answer}");
    let secret = direct
        .press_own("/later", &format!("{form}%3Ftoken%3D1"))
        .await;
    assert!(secret.starts_with("HTTP/1.1 403 "), "{secret}");
    assert!(saved.list().unwrap().is_empty());

    let connected = Device {
        http: free_addr().await,
        dir: device.dir.clone(),
    };
    connected.listen(pool, true).await;
    wait_for_pages(&saved, |s| pack_status(s).unwrap().later.is_empty()).await;
    assert_eq!(count(&saved, PageKind::Later), 1);
    assert!(direct.open(&url).await.contains(&noise(6)));
}

#[tokio::test]
async fn a_phone_packs_sites_it_opens_often_and_never_against_its_choices() {
    let (front, asked) = start_paper(2).await;
    let (tmp, pool) = start_test_pool("pack-phone", loopback_egress_policy()).await;
    let saved = SavedPages::new(tmp.join("pages")).unlisted();
    let change = |json: String| {
        let change: PackChange = serde_json::from_str(&json).unwrap();
        change_pack_list(&saved, change)
    };
    let pack = || async {
        let (agent, language) = ("Phone/1".to_string(), "en".to_string());
        let loader = ExpressLoader::Relay;
        pack_once(&pool, saved.clone(), loader, agent, language, false)
            .await
            .unwrap()
    };
    assert!(!wants_packing(&saved, false));
    assert_eq!(pack().await, PackReport::default());

    change(r#"{"choices": {"is_on": true, "links": true, "sites": true}}"#.to_string()).unwrap();
    assert!(wants_packing(&saved, false));
    assert!(!wants_packing(&saved, true), "mobile data was not allowed");
    // An address without a public name, such as this test's site, is not counted.
    for visited in [&*front, "https://paper.example/story/1?private=reading"] {
        change(format!(r#"{{"visited": "{visited}"}}"#)).unwrap();
    }
    let list = tmp.join("pages/pack.json");
    let text = std::fs::read_to_string(&list).unwrap();
    assert!(!text.contains("reading"), "kept more than the site: {text}");
    pack().await;
    assert!(asked.lock().unwrap().is_empty(), "one visit is not often");

    // Two more days.
    let mut json: serde_json::Value = serde_json::from_str(&text).unwrap();
    let site = front.trim_end_matches('/');
    assert!(json["sites"].get(site).is_none(), "{text}");
    let today = json["sites"]["https://paper.example"][0].as_u64().unwrap();
    json["sites"][site] = serde_json::json!([today - 2, today - 1, today]);
    std::fs::write(&list, json.to_string()).unwrap();
    let report = pack().await;
    assert_eq!((report.loaded, report.failed), (3, 0), "{report:?}");
    assert_eq!(count(&saved, PageKind::Visited), 1);
    assert_eq!(count(&saved, PageKind::Linked), 2);
    // Not due again so soon.
    assert_eq!(pack().await, PackReport::default());
    let _ = std::fs::remove_dir_all(tmp);
}

#[tokio::test]
async fn a_kept_page_loads_by_the_rules_for_mobile_data_and_is_news() {
    let (front, asked) = start_paper(2).await;
    let (tmp, pool) = start_test_pool("pack-kept", loopback_egress_policy()).await;
    let saved = SavedPages::new(tmp.join("pages")).unlisted();
    let change = |json: String| {
        let change: PackChange = serde_json::from_str(&json).unwrap();
        change_pack_list(&saved, change)
    };
    let pack = |is_metered| {
        let (agent, language) = ("Phone/1".to_string(), "en".to_string());
        let loader = ExpressLoader::Relay;
        pack_once(&pool, saved.clone(), loader, agent, language, is_metered)
    };
    // This test's site has no public name, so the app could not keep it.
    assert!(change(format!(r#"{{"keep": "{front}"}}"#)).is_err());
    change(r#"{"keep": "https://a.b/"}"#.to_string()).unwrap();
    change(format!(r#"{{"later": "{front}later/1"}}"#)).unwrap();
    let list = tmp.join("pages/pack.json");
    let text = std::fs::read_to_string(&list).unwrap();
    std::fs::write(&list, text.replace("https://a.b/", &front)).unwrap();

    assert!(!wants_packing(&saved, true));
    assert_eq!(pack(true).await.unwrap(), PackReport::default());
    change(r#"{"choices": {"kept_on_mobile_data": true}}"#.to_string()).unwrap();
    assert!(wants_packing(&saved, true));
    assert_eq!(pack(true).await.unwrap().loaded, 1);
    assert_eq!(*asked.lock().unwrap(), ["/"], "only the kept page");

    let status = pack_status(&saved).unwrap();
    assert_eq!(status.arrived.len(), 1);
    assert_eq!(status.arrived[0].url, front);
    assert_eq!(status.later.len(), 1);
    assert_eq!(count(&saved, PageKind::Kept), 1);
    assert!(saved
        .copy(&front)
        .unwrap()
        .html
        .contains("href=\"/page?url="));
    change(format!(r#"{{"seen": "{front}"}}"#)).unwrap();
    assert!(pack_status(&saved).unwrap().arrived.is_empty());

    assert_eq!(pack(false).await.unwrap().loaded, 1);
    assert_eq!(count(&saved, PageKind::Later), 1);
    let _ = std::fs::remove_dir_all(tmp);
}
