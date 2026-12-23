//! Express pages over whole carriers.

use super::{Owner, MAX_PAGES_PER_OWNER};
use crate::carrier::{handle_carrier, Client};
use crate::config::RelayConfig;
use crate::dns::{build_edge_tls_config, DnsCache};
use crate::origin::EdgeUpstream;
use skymux_net::EgressPolicy;
use skymux_proto::express::{Chunk, ExpressReply, ExpressRequest, Piece, PieceReader};
use skymux_proto::{read_frame, write_frame, Frame, FrameType, DEFAULT_STREAM_WINDOW, PROTO_MAGIC};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// The next frame, or `None` if none comes.
async fn next_frame(io: &mut tokio::io::DuplexStream) -> Option<Frame> {
    let read = tokio::time::timeout(Duration::from_millis(500), read_frame(io)).await;
    read.ok().map(Result::unwrap)
}

/// Connect a carrier whose relay may reach this machine.
async fn express_carrier(
    upstream: Arc<EdgeUpstream>,
    express_pages: bool,
) -> tokio::io::DuplexStream {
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
        upstream,
        Arc::new(config),
        Arc::new(DnsCache::new(0, 16)),
        Client {
            active_interactive: Arc::default(),
            owner: Owner::new(None),
        },
    ));
    client_io.write_all(PROTO_MAGIC).await.unwrap();
    client_io
}

fn express_request(sid: u32, page: u8, url: &str) -> Frame {
    let request = ExpressRequest {
        page_id: [page; 16],
        have: None,
        url: url.to_string(),
        user_agent: String::new(),
        accept_language: String::new(),
        is_for_later: false,
        known: Vec::new(),
    };
    let payload = serde_json::to_vec(&request).unwrap();
    Frame::new(FrameType::ExpressReq, sid, payload)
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
async fn a_page_shared_by_two_carriers_survives_losing_both() {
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

    // One carrier brings the page until its credit runs out, then another joins in and is lost.
    let upstream = build_edge_tls_config(None).unwrap();
    let mut document = std::collections::BTreeMap::new();
    let mut first = express_carrier(upstream.clone(), true).await;
    write_frame(&mut first, &express_request(1, 7, &url))
        .await
        .unwrap();
    let mut got = 0;
    while got < DEFAULT_STREAM_WINDOW as usize {
        let frame = tokio::time::timeout(Duration::from_secs(15), read_frame(&mut first));
        let payload = frame.await.unwrap().unwrap().payload;
        got += payload.len();
        let chunk = Chunk::decode(&payload).unwrap();
        document.insert(chunk.offset, chunk.bytes);
    }
    assert!(
        next_frame(&mut first).await.is_none(),
        "sent past its credit"
    );
    let mut lost = express_carrier(upstream.clone(), true).await;
    write_frame(&mut lost, &express_request(1, 7, &url))
        .await
        .unwrap();
    let share = Chunk::decode(&next_frame(&mut lost).await.unwrap().payload).unwrap();
    assert!(!document.contains_key(&share.offset), "sent twice");
    drop((first, lost));

    let mut request = ExpressRequest {
        page_id: [7; 16],
        have: Some(document.iter().map(|(at, b)| *at..at + b.len()).collect()),
        url: url.clone(),
        user_agent: String::new(),
        accept_language: String::new(),
        is_for_later: false,
        known: Vec::new(),
    };
    let mut rounds = 0;
    let mut length = None;
    while length != Some(document.values().map(|b| b.len()).sum::<usize>()) {
        rounds += 1;
        assert!(rounds < 20, "the page never became complete");
        request.have = Some(document.iter().map(|(at, b)| *at..at + b.len()).collect());
        let payload = serde_json::to_vec(&request).unwrap();
        let mut again = express_carrier(upstream.clone(), true).await;
        write_frame(&mut again, &Frame::new(FrameType::ExpressReq, 1, payload))
            .await
            .unwrap();
        while let Some(frame) = next_frame(&mut again).await {
            assert_eq!(frame.frame_type, FrameType::Data);
            let chunk = Chunk::decode(&frame.payload).unwrap();
            if chunk.bytes.is_empty() {
                length = Some(chunk.offset);
            } else {
                document.insert(chunk.offset, chunk.bytes);
            }
        }
    }
    let html = unpack(&document.into_values().collect::<Vec<_>>().concat());
    assert!(html.contains(&text));
    assert_eq!(loads.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn express_is_refused_unless_the_relay_allows_it() {
    let mut carrier = express_carrier(build_edge_tls_config(None).unwrap(), false).await;
    let request = express_request(3, 7, "http://127.0.0.1:1/");
    write_frame(&mut carrier, &request).await.unwrap();
    let frame = next_frame(&mut carrier).await.unwrap();
    assert_eq!(
        (frame.frame_type, frame.stream_id),
        (FrameType::EdgeResp, 3)
    );
    let reply: ExpressReply = serde_json::from_slice(&frame.payload).unwrap();
    assert_eq!(reply, ExpressReply::TurnedOff);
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
        let request = express_request(n.into(), 100 + n, &url);
        write_frame(&mut greedy, &request).await.unwrap();
    }
    let refused = next_frame(&mut greedy).await.unwrap();
    assert_eq!(refused.stream_id, u32::from(max) + 1);
    assert!(next_frame(&mut greedy).await.is_none());

    let mut other = express_carrier(upstream, true).await;
    write_frame(&mut other, &express_request(1, 90, &url))
        .await
        .unwrap();
    assert!(next_frame(&mut other).await.is_none(), "refused");

    // Leaving a page makes room for the next at once.
    write_frame(&mut greedy, &Frame::new(FrameType::Rst, 1, Vec::new()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    write_frame(&mut greedy, &express_request(9, 99, &url))
        .await
        .unwrap();
    assert!(next_frame(&mut greedy).await.is_none(), "refused");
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
            have: None,
            url: url.clone(),
            user_agent: String::new(),
            accept_language: String::new(),
            is_for_later,
            known: Vec::new(),
        };
        let payload = serde_json::to_vec(&request).unwrap();
        write_frame(
            &mut carrier,
            &Frame::new(FrameType::ExpressReq, sid, payload),
        )
        .await
        .unwrap();
        let mut document = Vec::new();
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(15), read_frame(&mut carrier));
            let chunk = Chunk::decode(&frame.await.unwrap().unwrap().payload).unwrap();
            if chunk.bytes.is_empty() {
                break;
            }
            assert_eq!(chunk.offset, document.len());
            document.extend_from_slice(&chunk.bytes);
        }
        let html = unpack(&document);
        let sizes: Vec<usize> = html
            .split("url(data:image/webp;base64,")
            .skip(1)
            .map(|rest| rest.find(')').unwrap())
            .collect();
        if is_for_later {
            assert_eq!(sizes.len(), 2);
        } else {
            assert_eq!(sizes.len(), 4);
            assert!(sizes[..2].iter().max() < sizes[2..].iter().min());
        }
    }
}
