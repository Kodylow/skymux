//! Express pages over whole carriers.

use super::{Owner, MAX_PAGES_PER_OWNER};
use crate::carrier::{handle_carrier, Client};
use crate::config::RelayConfig;
use crate::dns::{build_edge_tls_config, DnsCache};
use crate::origin::EdgeUpstream;
use skymux_net::EgressPolicy;
use skymux_proto::express::{ExpressReply, ExpressRequest, Piece, PieceReader};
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

fn express_request(sid: u32, page: u8, url: &str, offset: usize) -> Frame {
    let request = ExpressRequest {
        page_id: [page; 16],
        offset,
        url: url.to_string(),
        user_agent: String::new(),
        accept_language: String::new(),
        known: Vec::new(),
    };
    let payload = serde_json::to_vec(&request).unwrap();
    Frame::new(FrameType::ExpressReq, sid, payload)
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
    write_frame(&mut first, &express_request(1, 7, &url, 0))
        .await
        .unwrap();
    let mut document = Vec::new();
    let window = DEFAULT_STREAM_WINDOW as usize;
    while document.len() < window {
        let frame = tokio::time::timeout(Duration::from_secs(15), read_frame(&mut first));
        document.extend_from_slice(&frame.await.unwrap().unwrap().payload);
    }
    assert!(
        next_frame(&mut first).await.is_none(),
        "sent past its credit"
    );
    drop(first);

    let mut second = express_carrier(upstream.clone(), true).await;
    write_frame(&mut second, &express_request(1, 7, &url, document.len()))
        .await
        .unwrap();
    loop {
        let frame = next_frame(&mut second).await.unwrap();
        if frame.frame_type == FrameType::Fin {
            break;
        }
        assert_eq!(frame.frame_type, FrameType::Data);
        document.extend_from_slice(&frame.payload);
    }
    let mut pieces = PieceReader::default();
    pieces.add(&zstd::decode_all(&document[..]).unwrap());
    let html = pieces
        .take()
        .unwrap()
        .into_iter()
        .filter_map(|piece| match piece {
            Piece::New(content) => Some(content),
            _ => None,
        });
    let html: Vec<u8> = html.flatten().collect();
    assert!(String::from_utf8(html).unwrap().contains(&text));
    assert_eq!(loads.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn express_is_refused_unless_the_relay_allows_it() {
    let mut carrier = express_carrier(build_edge_tls_config(None).unwrap(), false).await;
    let request = express_request(3, 7, "http://127.0.0.1:1/", 0);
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
        let request = express_request(n.into(), 100 + n, &url, 0);
        write_frame(&mut greedy, &request).await.unwrap();
    }
    let refused = next_frame(&mut greedy).await.unwrap();
    assert_eq!(refused.stream_id, u32::from(max) + 1);
    assert!(next_frame(&mut greedy).await.is_none());

    let mut other = express_carrier(upstream, true).await;
    write_frame(&mut other, &express_request(1, 90, &url, 0))
        .await
        .unwrap();
    assert!(next_frame(&mut other).await.is_none(), "refused");

    // Leaving a page makes room for the next at once.
    write_frame(&mut greedy, &Frame::new(FrameType::Rst, 1, Vec::new()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    write_frame(&mut greedy, &express_request(9, 99, &url, 0))
        .await
        .unwrap();
    assert!(next_frame(&mut greedy).await.is_none(), "refused");
}
