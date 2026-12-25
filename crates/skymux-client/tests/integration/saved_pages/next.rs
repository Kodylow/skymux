//! The text of the next pages, loaded while someone reads.

use super::*;
use tokio::net::TcpStream;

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
async fn the_next_pages_load_while_someone_reads_until_they_turn_it_off() {
    let (front, asked) = start_paper(20).await;
    let (device, _pool) = Device::boosted("next-pages", true).await;
    let saved = SavedPages::new(&device.dir);
    device.open(&front).await;
    wait_for_stories(&asked, 12).await;
    let story = format!("{front}story/3");
    let page = device.open(&story).await;
    assert!(page.contains(&noise(5)) && page.contains(">Save for the flight</a>"));
    let asked_for = |path: &str| asked.lock().unwrap().iter().filter(|p| *p == path).count();
    assert_eq!(asked_for("/login"), 0);
    assert!(saved.list().unwrap().is_empty(), "written to disk");

    let stories = || asked.lock().unwrap().iter().filter(|p| *p != "/").count();
    let before = stories();
    let answer = device.press_own("/pack", "").await;
    assert!(answer.contains("name=\"next_pages\">"), "{answer}");
    device.open(&front).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(stories(), before, "went on after it was turned off");
}

#[tokio::test]
async fn turning_it_off_holds_even_if_the_choice_cannot_be_stored() {
    let (front, asked) = start_paper(5).await;
    let (device, _pool) = Device::boosted("next-full", true).await;
    // Nothing can replace a folder with a file.
    std::fs::create_dir_all(device.dir.join("pack.json/x")).unwrap();
    device.press_own("/pack", "").await;
    std::fs::remove_dir_all(device.dir.join("pack.json")).unwrap();
    device.open(&front).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(*asked.lock().unwrap(), ["/"]);
}

#[tokio::test]
async fn a_phone_loads_the_next_pages_only_while_its_app_says_so() {
    let (front, asked) = start_paper(20).await;
    let (_tmp, pool) = start_test_pool("next-phone", loopback_egress_policy()).await;
    let device = Device::new("next-phone", free_addr().await);
    let engine = Engine::start(pool, device.config(false).await)
        .await
        .unwrap();
    device.open(&front).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(*asked.lock().unwrap(), ["/"], "nobody turned it on");

    engine.load_next_pages(true);
    device.open(&front).await;
    wait_for_stories(&asked, 12).await;

    engine.load_next_pages(false);
    let count = asked.lock().unwrap().len();
    device.open(&front).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(asked.lock().unwrap().len(), count + 1, "went on");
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

/// A front page and one story with a picture. The story takes a permit from `gate` to arrive.
async fn start_illustrated(gate: Arc<Semaphore>) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let site = format!("http://{}/", listener.local_addr().unwrap());
    let asked = Arc::new(Mutex::new(Vec::new()));
    let log = asked.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let (log, gate) = (log.clone(), gate.clone());
            tokio::spawn(async move {
                let mut head = [0; 2048];
                let n = sock.read(&mut head).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&head[..n]).into_owned();
                let Some(path) = head.split(' ').nth(1) else {
                    return;
                };
                log.lock().unwrap().push(path.to_string());
                let (kind, body) = match path {
                    "/" => (
                        "text/html",
                        "<body><a href=/story/123>A story whose headline is long enough</a></body>"
                            .to_string(),
                    ),
                    "/p.svg" => (
                        "image/svg+xml",
                        "<svg xmlns=\"http://www.w3.org/2000/svg\"/>".to_string(),
                    ),
                    _ => {
                        gate.acquire().await.unwrap().forget();
                        (
                            "text/html",
                            format!("<body><p>{}</p><img src=/p.svg></body>", noise(5)),
                        )
                    }
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all((head + &body).as_bytes()).await;
            });
        }
    });
    (site, asked)
}

#[tokio::test]
async fn a_tap_shows_the_text_at_once_and_then_the_pictures() {
    let gate = Arc::new(Semaphore::new(1));
    let (front, asked) = start_illustrated(gate.clone()).await;
    let (device, pool) = Device::boosted("next-text", true).await;
    device.press_own("/pack", "next_pages=on").await;
    device.open(&front).await;
    wait_for_stories(&asked, 1).await;
    // Until the text is on the device and nothing more comes.
    let mut bytes = 0;
    while bytes == 0 || bytes != received_bytes(&pool).await {
        bytes = received_bytes(&pool).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    assert_eq!(
        *asked.lock().unwrap(),
        ["/", "/story/123"],
        "loaded pictures"
    );

    // The site doesn't answer now.
    let host = device.http;
    let story = percent_encode_url(&format!("{front}story/123"));
    let mut tap = TcpStream::connect(host).await.unwrap();
    let request = format!(
        "GET /page?url={story} HTTP/1.1\r\nHost: {host}\r\nSec-Fetch-Dest: document\r\n\r\n"
    );
    tap.write_all(request.as_bytes()).await.unwrap();
    let mut page = Vec::new();
    let text = noise(5);
    while !String::from_utf8_lossy(&page).contains(&text) {
        let read = tap.read_buf(&mut page);
        let read = tokio::time::timeout(Duration::from_secs(5), read).await;
        assert_ne!(read.expect("the text waits for the site").unwrap(), 0);
    }

    let page_text = String::from_utf8_lossy(&page).into_owned();
    let picture = page_text.split("url(/picture?").nth(1).unwrap();
    let picture = format!("/picture?{}", picture.split(')').next().unwrap());
    let request =
        format!("GET {picture} HTTP/1.1\r\nHost: {host}\r\nSec-Fetch-Dest: image\r\n\r\n");
    let (picture, ()) = tokio::join!(http_get_raw(host, &request), async {
        wait_for_stories(&asked, 2).await;
        gate.add_permits(1);
    });
    assert!(String::from_utf8_lossy(&picture).contains("<svg"));
    tap.read_to_end(&mut page).await.unwrap();
    let shown = String::from_utf8_lossy(&page).matches(&text).count();
    assert_eq!(shown, 1, "the text came twice");
}
