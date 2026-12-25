//! Express pages over whole carriers.

use super::sink::PageSink;
use super::{make_room, MAX_PAGES_PER_OWNER};
use crate::carrier::handle_carrier;
use crate::config::RelayConfig;
use crate::dns::{build_edge_tls_config, DnsCache};
use crate::origin::EdgeUpstream;
use crate::owner::Owner;
use skymux_net::EgressPolicy;
use skymux_proto::express::{
    ExpressReply, ExpressRequest, Piece, PieceReader, DOCUMENT, MAX_REQUEST_BYTES, REPLY,
};
use skymux_proto::session::is_counted;
use skymux_proto::{
    read_frame, write_frame, Frame, FrameType, DEFAULT_STREAM_WINDOW, MAX_CHUNK_LEN, PROTO_MAGIC,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// The client's end of a carrier.
struct Carrier {
    io: tokio::io::DuplexStream,
    /// Frames acknowledged so far.
    counted: u64,
}

impl Carrier {
    async fn send(&mut self, frame: &Frame) {
        write_frame(&mut self.io, frame).await.unwrap();
    }

    /// The next frame about a stream, acknowledged, or `None` if none comes.
    async fn next(&mut self, wait: Duration) -> Option<Frame> {
        loop {
            let read = tokio::time::timeout(wait, read_frame(&mut self.io)).await;
            let frame = read.ok()?.unwrap();
            if is_counted(frame.frame_type) {
                self.counted += 1;
                self.send(&Frame::ack(0, self.counted)).await;
                return Some(frame);
            }
        }
    }

    async fn next_soon(&mut self) -> Option<Frame> {
        self.next(Duration::from_millis(500)).await
    }
}

/// Connect a carrier whose relay may reach this machine.
async fn express_carrier(upstream: Arc<EdgeUpstream>, express_pages: bool) -> Carrier {
    let (mut client_io, server_io) = tokio::io::duplex(8 * 1024 * 1024);
    let config = RelayConfig {
        egress_policy: EgressPolicy {
            allow_loopback: true,
            allow_private: false,
            allowed_ports: None,
        },
        express_pages,
        ..RelayConfig::default()
    };
    tokio::spawn(handle_carrier(
        server_io,
        None,
        upstream,
        Arc::new(config),
        Arc::new(DnsCache::new(0, 16)),
        Arc::default(),
        None,
    ));
    client_io.write_all(PROTO_MAGIC).await.unwrap();
    Carrier {
        io: client_io,
        counted: 0,
    }
}

fn express_request(sid: u32, page: u8, url: &str, offset: usize) -> Frame {
    let request = ExpressRequest {
        page_id: [page; 16],
        offset,
        url: url.to_string(),
        user_agent: String::new(),
        accept_language: String::new(),
        is_for_later: false,
        ahead: Vec::new(),
        known: Vec::new(),
        picture_key: None,
        wanted_picture: None,
        plays_video: false,
    };
    let payload = serde_json::to_vec(&request).unwrap();
    Frame::express(sid, payload.into())
}

/// The HTML in a compressed document.
fn unpack(document: &[u8]) -> String {
    let mut pieces = PieceReader::default();
    pieces.add(&zstd::decode_all(document).unwrap());
    let html = pieces.take().unwrap().into_iter().filter_map(|p| match p {
        Piece::New(content) => Some(content),
        _ => None,
    });
    String::from_utf8(html.flatten().collect()).unwrap()
}

#[tokio::test]
async fn express_page_respects_credit_and_resumes_on_another_carrier() {
    // Text that barely compresses, so the page outgrows the first window of credit.
    let mut n = 1u64;
    let text: String = std::iter::repeat_with(|| {
        n = n.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        format!("{:08x}", n >> 32)
    })
    .take(350_000)
    .collect();
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", origin.local_addr().unwrap());
    let body = format!("<body>{text}</body>");
    let loads = Arc::new(AtomicUsize::new(0));
    let served = loads.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = origin.accept().await {
            served.fetch_add(1, Ordering::Relaxed);
            let _ = sock.read(&mut [0; 1024]).await;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            let _ = sock.write_all((head + &body).as_bytes()).await;
        }
    });

    let upstream = build_edge_tls_config(None).unwrap();
    let mut first = express_carrier(upstream.clone(), true).await;
    first.send(&express_request(1, 7, &url, 0)).await;
    let mut document = Vec::new();
    let window = DEFAULT_STREAM_WINDOW as usize;
    let mut wait = Duration::from_secs(15);
    while let Some(frame) = first.next(wait).await {
        assert_eq!(frame.frame_type, FrameType::Data);
        document.extend_from_slice(&frame.payload);
        wait = Duration::from_millis(500);
    }
    assert!((window..window + MAX_CHUNK_LEN).contains(&document.len()));
    assert_eq!(document.remove(0), DOCUMENT);
    drop(first);

    let mut second = express_carrier(upstream.clone(), true).await;
    second
        .send(&express_request(1, 7, &url, document.len()))
        .await;
    let mut rest = Vec::new();
    loop {
        let frame = second.next_soon().await.unwrap();
        if frame.frame_type == FrameType::Fin {
            break;
        }
        assert_eq!(frame.frame_type, FrameType::Data);
        rest.extend_from_slice(&frame.payload);
    }
    assert_eq!(rest.remove(0), DOCUMENT);
    document.append(&mut rest);
    assert!(unpack(&document).contains(&text));
    assert_eq!(loads.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn express_is_refused_unless_the_relay_allows_it() {
    let mut carrier = express_carrier(build_edge_tls_config(None).unwrap(), false).await;
    let request = express_request(3, 7, "http://127.0.0.1:1/", 0);
    carrier.send(&request).await;
    let frame = carrier.next_soon().await.unwrap();
    assert_eq!((frame.frame_type, frame.stream_id), (FrameType::Data, 3));
    assert_eq!(frame.payload[0], REPLY);
    let reply: ExpressReply = serde_json::from_slice(&frame.payload[1..]).unwrap();
    assert_eq!(reply, ExpressReply::TurnedOff);
}

#[tokio::test]
async fn a_very_long_request_is_refused_unread() {
    let mut carrier = express_carrier(build_edge_tls_config(None).unwrap(), true).await;
    let url = format!("http://127.0.0.1:1/{}", "a".repeat(MAX_REQUEST_BYTES));
    carrier.send(&express_request(3, 7, &url, 0)).await;
    let frame = carrier.next_soon().await.unwrap();
    assert_eq!((frame.frame_type, frame.stream_id), (FrameType::Rst, 3));
}

#[tokio::test]
async fn one_person_cannot_take_every_page_but_can_move_on() {
    // A site that accepts connections and never answers.
    let site = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", site.local_addr().unwrap());
    let upstream = build_edge_tls_config(None).unwrap();
    let mut greedy = express_carrier(upstream.clone(), true).await;
    let max = MAX_PAGES_PER_OWNER as u8;
    for n in 1..=max + 1 {
        let request = express_request(n.into(), 100 + n, &url, 0);
        greedy.send(&request).await;
    }
    for expected in [FrameType::Data, FrameType::Fin] {
        let refused = greedy.next_soon().await.unwrap();
        assert_eq!(
            (refused.stream_id, refused.frame_type),
            (u32::from(max) + 1, expected)
        );
    }
    assert!(greedy.next_soon().await.is_none());

    let mut other = express_carrier(upstream, true).await;
    other.send(&express_request(1, 90, &url, 0)).await;
    assert!(other.next_soon().await.is_none(), "refused");

    // Leaving a page makes room for the next at once.
    greedy
        .send(&Frame::new(FrameType::Rst, 1, Vec::new()))
        .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    greedy.send(&express_request(9, 99, &url, 0)).await;
    assert!(greedy.next_soon().await.is_none(), "refused");
}

#[tokio::test(start_paused = true)]
async fn room_for_a_page_comes_from_the_oldest_that_nobody_reads() {
    let mut pages = HashMap::new();
    for n in 0..20 {
        let (sink, _) = PageSink::new(Owner::Session(1));
        pages.insert([n; 16], Arc::new(sink));
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let _reader = pages[&[0; 16]].page.subscribe();
    for gone in 1..10 {
        let limit = pages.len();
        assert!(make_room(&mut pages, limit, |_| true));
        assert!(!pages.contains_key(&[gone; 16]), "kept page {gone}");
    }
    assert_eq!(pages.len(), 11);
}

#[tokio::test]
async fn images_show_small_first_unless_the_page_is_for_later() {
    let photo = image::RgbImage::from_fn(800, 600, |x, y| {
        image::Rgb([(x * y) as u8, (x ^ y) as u8, (x + y) as u8])
    });
    let mut png = std::io::Cursor::new(Vec::new());
    photo.write_to(&mut png, image::ImageFormat::Png).unwrap();
    let png = png.into_inner();
    let site = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", site.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = site.accept().await {
            let mut head = [0; 1024];
            let n = sock.read(&mut head).await.unwrap_or(0);
            let (kind, body) = if head[..n].starts_with(b"GET / ") {
                let page = b"<body><p>text<img src=/1.png><img src=/2.png></body>";
                ("text/html", &page[..])
            } else {
                ("image/png", &png[..])
            };
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            let _ = sock.write_all(&[head.as_bytes(), body].concat()).await;
        }
    });
    let mut carrier = express_carrier(build_edge_tls_config(None).unwrap(), true).await;
    for (sid, is_for_later) in [(1, false), (3, true)] {
        let request = ExpressRequest {
            page_id: [200 + sid as u8; 16],
            offset: 0,
            url: url.clone(),
            user_agent: String::new(),
            accept_language: String::new(),
            is_for_later,
            ahead: Vec::new(),
            known: Vec::new(),
            picture_key: None,
            wanted_picture: None,
            plays_video: false,
        };
        let payload = serde_json::to_vec(&request).unwrap();
        carrier.send(&Frame::express(sid, payload.into())).await;
        let mut document = Vec::new();
        loop {
            let frame = carrier.next(Duration::from_secs(15)).await.unwrap();
            if frame.frame_type == FrameType::Fin {
                break;
            }
            document.extend_from_slice(&frame.payload);
        }
        assert_eq!(document.remove(0), DOCUMENT);
        let html = unpack(&document);
        // By the rule that shows each image. The relay sends a full image before the preview of the
        // next one if that takes long, as it does on a busy computer.
        let mut sizes: HashMap<&str, Vec<usize>> = HashMap::new();
        let mut styles = html
            .split("{content:url(data:image/webp;base64,")
            .peekable();
        while let (Some(before), Some(after)) = (styles.next(), styles.peek()) {
            let rule = before.rsplit('.').next().unwrap();
            let size = after.find(')').unwrap();
            sizes.entry(rule).or_default().push(size);
        }
        assert_eq!(sizes.len(), 2);
        for sizes in sizes.values() {
            if is_for_later {
                assert_eq!(sizes.len(), 1);
            } else {
                assert!(sizes.len() == 2 && sizes[0] < sizes[1], "{sizes:?}");
            }
        }
    }
}

#[tokio::test]
async fn a_page_gets_the_search_that_its_site_describes() {
    let site = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", site.local_addr().unwrap());
    let template = format!("{url}find?q={{searchTerms}}");
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = site.accept().await {
            let mut head = [0; 1024];
            let n = sock.read(&mut head).await.unwrap_or(0);
            let body = if head[..n].starts_with(b"GET / ") {
                "<link rel=search type=application/opensearchdescription+xml href=/os.xml><body>Hi"
                    .to_string()
            } else {
                format!("<Url type=\"text/html\" template=\"{template}\"/>")
            };
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            let _ = sock.write_all((head + &body).as_bytes()).await;
        }
    });
    let mut carrier = express_carrier(build_edge_tls_config(None).unwrap(), true).await;
    carrier.send(&express_request(1, 210, &url, 0)).await;
    let mut document = Vec::new();
    loop {
        let frame = carrier.next(Duration::from_secs(15)).await.unwrap();
        if frame.frame_type == FrameType::Fin {
            break;
        }
        document.extend_from_slice(&frame.payload);
    }
    assert_eq!(document.remove(0), DOCUMENT);
    let html = unpack(&document);
    let action = format!("name=\"url\" value=\"{url}find\"");
    assert!(html.contains(&action), "{html}");
}

#[tokio::test]
async fn a_busy_site_is_worth_another_try_when_nobody_waits() {
    let site = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", site.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = site.accept().await {
            let mut request = [0; 1024];
            let n = sock.read(&mut request).await.unwrap_or(0);
            let status = if request[..n].starts_with(b"GET /search ") {
                "202 Accepted"
            } else {
                "429 Too Many Requests"
            };
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: 0\r\n\r\n"
            );
            let _ = sock.write_all(head.as_bytes()).await;
        }
    });
    let mut carrier = express_carrier(build_edge_tls_config(None).unwrap(), true).await;
    for (sid, path, is_for_later, expected) in [
        (1, "", false, "original"),
        (3, "", true, "too busy"),
        (5, "search", true, "too busy"),
    ] {
        let mut frame = express_request(sid, 220 + sid as u8, &format!("{url}{path}"), 0);
        let mut request: ExpressRequest = serde_json::from_slice(&frame.payload).unwrap();
        request.is_for_later = is_for_later;
        frame.payload = serde_json::to_vec(&request).unwrap().into();
        carrier.send(&frame).await;
        let mut reply = Vec::new();
        loop {
            let frame = carrier.next(Duration::from_secs(15)).await.unwrap();
            if frame.frame_type == FrameType::Fin {
                break;
            }
            reply.extend_from_slice(&frame.payload);
        }
        let reply = String::from_utf8_lossy(&reply).to_lowercase();
        assert!(reply.contains(expected), "{reply}");
    }
}

#[tokio::test]
async fn text_does_not_wait_long_for_a_late_stylesheet() {
    let site = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", site.local_addr().unwrap());
    // Each page's late files come only once the test lets them.
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let held = release.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = site.accept().await {
            let held = held.clone();
            tokio::spawn(async move {
                let mut head = [0; 1024];
                let n = sock.read(&mut head).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&head[..n]);
                let (kind, body) = match head.split(' ').nth(1).unwrap_or("") {
                    "/" => (
                        "text/html",
                        "<head><link rel=stylesheet href=/late.css><link rel=stylesheet href=/soon.css>\
                         <style>p{c:own}</style></head><body><p>Hello",
                    ),
                    "/late.css" => ("text/css", "@import 'import.css';p{b:late}"),
                    "/import.css" => ("text/css", "p{a:import}"),
                    _ => ("text/css", "p{b:soon}"),
                };
                if body.contains("late}") {
                    held.acquire().await.unwrap().forget();
                }
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all((head + body).as_bytes()).await;
            });
        }
    });
    let mut carrier = express_carrier(build_edge_tls_config(None).unwrap(), true).await;
    let all = ["p{a:import}", "p{b:late}", "p{b:soon}", "p{c:own}"].concat();
    // Pictures apart, pictures inside the page, a page to save, and one that nobody asked for yet.
    let modes = [
        (Some([3; 16]), false, false),
        (None, false, false),
        (None, true, false),
        (None, false, true),
    ];
    for (sid, (picture_key, is_for_later, is_ahead)) in (1..).step_by(2).zip(modes) {
        let has_reader = !is_for_later && !is_ahead;
        let mut request = ExpressRequest {
            page_id: [230 + sid as u8; 16],
            offset: 0,
            url: url.clone(),
            user_agent: String::new(),
            accept_language: String::new(),
            is_for_later,
            known: Vec::new(),
            picture_key,
            wanted_picture: None,
            plays_video: false,
            ahead: Vec::from_iter(is_ahead.then(|| url.clone())),
        };
        let payload = serde_json::to_vec(&request).unwrap();
        carrier.send(&Frame::express(sid, payload.into())).await;
        let mut document = Vec::new();
        if !has_reader {
            let early = carrier.next(Duration::from_secs(2)).await;
            assert!(early.is_none(), "a page came without its styles");
        } else {
            let frame = carrier.next(Duration::from_secs(4)).await;
            document.extend_from_slice(&frame.expect("no text without the stylesheet").payload);
            let mut start = zstd::stream::write::Decoder::new(Vec::new()).unwrap();
            std::io::Write::write_all(&mut start, &document[1..]).unwrap();
            std::io::Write::flush(&mut start).unwrap();
            let start = String::from_utf8_lossy(start.get_ref()).into_owned();
            assert!(start.contains("<p>Hello") && start.contains("p{b:soon}p{c:own}"));
            assert!(!start.contains("late"), "{start}");
        }
        if picture_key.is_some() {
            // The connection breaks before the style is there, and the client comes back on another.
            carrier = express_carrier(build_edge_tls_config(None).unwrap(), true).await;
            request.offset = document.len() - 1;
            let payload = serde_json::to_vec(&request).unwrap();
            carrier.send(&Frame::express(sid, payload.into())).await;
            assert_eq!(document.remove(0), DOCUMENT);
        }
        release.add_permits(1);
        loop {
            let frame = carrier.next(Duration::from_secs(15)).await.unwrap();
            if frame.frame_type == FrameType::Fin {
                break;
            }
            document.extend_from_slice(&frame.payload);
        }
        if picture_key.is_some() {
            assert_eq!(document.remove(request.offset), DOCUMENT);
        } else {
            assert_eq!(document.remove(0), DOCUMENT);
        }
        let html = unpack(&document);
        let last = html.rsplit("<style>").next().unwrap();
        assert!(last.starts_with(&all), "{html}");
        let styles = html.matches("<style>").count();
        assert_eq!(styles, if has_reader { 2 } else { 1 }, "{html}");
    }
}

#[tokio::test]
async fn pictures_that_never_answer_do_not_hold_up_the_others() {
    let site = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", site.local_addr().unwrap());
    let (asked, mut requests) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = site.accept().await {
            let asked = asked.clone();
            tokio::spawn(async move {
                let mut head = [0; 1024];
                let n = sock.read(&mut head).await.unwrap_or(0);
                if head[..n].starts_with(b"GET / ") {
                    let dead: String = (0..8).map(|i| format!("<img src=/dead{i}>")).collect();
                    let page = format!("<body><p>text{dead}<img src=/good></body>");
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: ";
                    let answer = format!("{head}{}\r\n\r\n{page}", page.len());
                    let _ = sock.write_all(answer.as_bytes()).await;
                } else {
                    let _ = asked.send(head[..n].starts_with(b"GET /good "));
                    // Never answered.
                    let _ = sock.read(&mut head).await;
                }
            });
        }
    });
    let mut carrier = express_carrier(build_edge_tls_config(None).unwrap(), true).await;
    for (sid, picture_key) in [(1, None), (3, Some([1; 16]))] {
        let request = ExpressRequest {
            page_id: [240 + sid as u8; 16],
            offset: 0,
            url: url.clone(),
            user_agent: String::new(),
            accept_language: String::new(),
            is_for_later: false,
            known: Vec::new(),
            picture_key,
            wanted_picture: None,
            plays_video: false,
            ahead: Vec::new(),
        };
        let payload = serde_json::to_vec(&request).unwrap();
        carrier.send(&Frame::express(sid, payload.into())).await;
        for _ in 0..8 {
            assert_eq!(requests.recv().await, Some(false));
        }
        // Less than the time after which the dead ones are given up.
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::time::resume();
        let next = tokio::time::timeout(Duration::from_secs(3), requests.recv()).await;
        assert_eq!(next, Ok(Some(true)));
    }
}
