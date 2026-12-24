//! Videos of Express pages, with a real `ffmpeg`:
//! `SKYMUX_TEST_VIDEO_ENCODER=/usr/bin/ffmpeg cargo test`. Without that variable these pass without
//! checking anything.

use crate::common::{
    free_addr, http_get_raw, loopback_egress_policy, percent_encode_url, start_engine,
    start_test_pool_with_relay,
};
use skymux_client::ClientListenConfig;
use skymux_relay::{prepare_express, RelayConfig};
use std::net::SocketAddr;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Six seconds that are larger than one part, so that the relay has to ask more than once.
fn make_video(ffmpeg: &str, movflags: &str) -> Vec<u8> {
    let input = "-v error -f lavfi -i testsrc2=size=1280x720:rate=30:duration=6 -f lavfi \
        -i sine=duration=6 -c:v libx264 -preset ultrafast -b:v 6M -c:a aac -f mp4";
    let made = Command::new(ffmpeg)
        .args(input.split_whitespace())
        .args(["-movflags", movflags, "-y", "/dev/stdout"])
        .stderr(Stdio::inherit())
        .output()
        .unwrap();
    assert!(made.stdout.len() > 1024 * 1024, "{}", made.stdout.len());
    made.stdout
}

/// A site with a page and its video. Records the requests.
async fn start_site(video: Vec<u8>) -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let (log, video) = (requests.clone(), Arc::new(video));
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let (log, video) = (log.clone(), video.clone());
            tokio::spawn(async move {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    if sock.read_buf(&mut head).await.unwrap_or(0) == 0 {
                        return;
                    }
                }
                let head = String::from_utf8(head).unwrap();
                let range = head.to_ascii_lowercase();
                let range = range.split_once("range: bytes=").map(|(_, rest)| {
                    let (start, rest) = rest.split_once('-').unwrap();
                    let end = rest.split("\r\n").next().unwrap();
                    let end = end.parse::<usize>().unwrap().min(video.len() - 1);
                    (start.parse::<usize>().unwrap(), end)
                });
                let page = b"<body><h1>Talk</h1><p>About it</p><video controls src=/talk.mp4>\
                    </video><video controls src=/broken.mp4></video></body>";
                let (status, body) = match head.split(' ').nth(1).unwrap() {
                    "/" => ("200 OK\r\nContent-Type: text/html".to_string(), &page[..]),
                    "/talk.mp4" => {
                        let (start, end) = range.unwrap();
                        let status = format!(
                            "206 Partial Content\r\nContent-Type: video/mp4\r\n\
                             Content-Range: bytes {start}-{end}/{}",
                            video.len()
                        );
                        (status, &video[start..=end])
                    }
                    _ => ("200 OK".to_string(), &b"not a video"[..]),
                };
                log.lock().unwrap().push(head.clone());
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(&[head.as_bytes(), body].concat()).await;
            });
        }
    });
    (addr, requests)
}

async fn get(proxy: SocketAddr, path: &str, dest: &str) -> (String, Vec<u8>) {
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {proxy}\r\nUser-Agent: Test/1\r\nCookie: secret=1\r\n\
         Sec-Fetch-Dest: {dest}\r\n\r\n"
    );
    let answer = http_get_raw(proxy, &request).await;
    let end = answer.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    let head = String::from_utf8(answer[..end].to_vec()).unwrap();
    (head, answer[end..].to_vec())
}

/// Every address after `before`.
fn addresses(page: &[u8], before: &str) -> Vec<String> {
    let page = String::from_utf8_lossy(page).into_owned();
    let parts = page.split(before).skip(1);
    parts
        .map(|part| part.split('"').next().unwrap().to_string())
        .collect()
}

async fn proxy(relay: RelayConfig, tag: &str) -> SocketAddr {
    let (_tmp, _, pool) = start_test_pool_with_relay(tag, relay).await;
    let http = free_addr().await;
    let config = ClientListenConfig {
        socks_listen: free_addr().await.to_string(),
        http_listen: http.to_string(),
        accel_listen: None,
        control_listen: None,
        ..ClientListenConfig::default()
    };
    start_engine(pool, config).await;
    http
}

#[tokio::test]
async fn a_video_plays_as_a_small_copy() {
    let Ok(ffmpeg) = std::env::var("SKYMUX_TEST_VIDEO_ENCODER") else {
        return;
    };
    let video = make_video(&ffmpeg, "frag_keyframe+empty_moov");
    let full = video.len();
    let (site, requests) = start_site(video).await;
    let relay = RelayConfig {
        egress_policy: loopback_egress_policy(),
        zero_knowledge: false,
        express_pages: true,
        express_video_encoder: Some(ffmpeg.into()),
        ..RelayConfig::default()
    };
    let relay = prepare_express(relay).await;
    assert!(relay.express_video_encoder.is_some());
    let proxy = proxy(relay, "express-video").await;

    let page = format!(
        "/page?url={}",
        percent_encode_url(&format!("http://{site}/"))
    );
    let (_, page) = get(proxy, &page, "document").await;
    let links = addresses(&page, "href=\"/watch?");
    assert_eq!(links.len(), 2, "{}", String::from_utf8_lossy(&page));
    assert_eq!(requests.lock().unwrap().len(), 1);

    let (head, player) = get(proxy, &format!("/watch?{}", links[0]), "document").await;
    assert!(
        head.contains(&format!("media-src http://{proxy}/video;")),
        "{head}"
    );
    // The page alone loads nothing from the site.
    assert_eq!(requests.lock().unwrap().len(), 1);
    let source = addresses(&player, "src=\"/video?").remove(0);
    let (head, small) = get(proxy, &format!("/video?{source}"), "video").await;
    assert!(head.contains("Content-Type: video/webm"), "{head}");
    assert!(small.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]));
    assert!(
        small.len() > 5_000 && small.len() < full / 20,
        "{} of {full}",
        small.len()
    );
    let asked = requests.lock().unwrap().clone();
    assert!(asked.len() > 2);
    assert!(asked.iter().all(|request| !request.contains("secret")));

    // No other page can start it, and what cannot be read is refused.
    let (head, _) = get(proxy, &format!("/video?{source}"), "image").await;
    assert!(head.contains(" 403 "), "{head}");
    let (head, _) = get(proxy, "/video?0", "video").await;
    assert!(head.contains(" 403 "), "{head}");
    let (_, player) = get(proxy, &format!("/watch?{}", links[1]), "document").await;
    let source = addresses(&player, "src=\"/video?").remove(0);
    let (head, _) = get(proxy, &format!("/video?{source}"), "video").await;
    assert!(head.contains(" 403 "), "{head}");
}
