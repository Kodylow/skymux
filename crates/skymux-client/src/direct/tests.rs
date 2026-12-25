use super::accelerator::{DirectAccelerator, Resolver, MAX_HEDGE_DELAY};
use super::dial::{attempt_order, Attempt};
use super::dns::{DNS_FRESH, DNS_PRIVATE_TTL, DNS_STALE};
use crate::proxy::express::LocalPages;
use crate::proxy::http::handle_http;
use crate::proxy::read_proxy_head;
use crate::proxy::socks5::handle_socks5;
use crate::proxy::Route;
use std::net::IpAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

/// An accelerator whose DNS returns the current value of `answer`, plus a lookup counter.
fn with_dns(
    hedge: Duration,
    answer: Arc<Mutex<Vec<IpAddr>>>,
) -> (Arc<DirectAccelerator>, Arc<AtomicUsize>) {
    let lookups = Arc::new(AtomicUsize::new(0));
    let count = lookups.clone();
    let accel = DirectAccelerator::with_resolver(
        hedge,
        Box::new(move |_| {
            count.fetch_add(1, Ordering::Relaxed);
            let answer = answer.lock().unwrap().clone();
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                Ok(answer)
            })
        }),
    )
    .allow_loopback();
    (Arc::new(accel), lookups)
}

fn localhost_dns() -> Arc<Mutex<Vec<IpAddr>>> {
    Arc::new(Mutex::new(vec![ip("127.0.0.1")]))
}

fn age_dns(accel: &DirectAccelerator, host: &str, by: Duration) {
    let mut net = accel.network();
    let entry = net.dns.get_mut(&accel.name(host, 443)).unwrap();
    entry.resolved_at = entry.resolved_at.checked_sub(by).unwrap();
}

/// Serves one named origin that keeps connections open and echoes each request body.
async fn origin(name: &'static str) -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = accepted.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            count.fetch_add(1, Ordering::Relaxed);
            tokio::spawn(async move {
                let (rd, mut wr) = stream.into_split();
                let mut rd = BufReader::new(rd);
                while let Ok(Some((line, headers))) = read_proxy_head(&mut rd).await {
                    let len = headers
                        .iter()
                        .find_map(|h| h.strip_prefix("Content-Length: "))
                        .map_or(0, |v| v.trim().parse().unwrap());
                    let mut body = vec![0; len];
                    rd.read_exact(&mut body).await.unwrap();
                    let path = line.split(' ').nth(1).unwrap();
                    let body = format!("{name} {path} {}", String::from_utf8(body).unwrap());
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    wr.write_all(resp.as_bytes()).await.unwrap();
                }
            });
        }
    });
    (port, accepted)
}

async fn proxied_client(accel: &Arc<DirectAccelerator>) -> TcpStream {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (server, _) = listener.accept().await.unwrap();
    tokio::spawn(handle_http(
        server,
        accel.clone(),
        None,
        LocalPages::default(),
    ));
    client
}

async fn read_until(stream: &mut TcpStream, end: &str) -> String {
    let mut got = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !String::from_utf8_lossy(&got).ends_with(end) {
            assert_ne!(stream.read_buf(&mut got).await.unwrap(), 0, "closed early");
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "waiting for {end:?}, got {:?}",
            String::from_utf8_lossy(&got)
        )
    });
    String::from_utf8(got).unwrap()
}

#[tokio::test]
async fn connect_delivers_bytes_sent_along_with_the_request() {
    let (port, _) = origin("a").await;
    let (accel, _) = with_dns(MAX_HEDGE_DELAY, localhost_dns());
    let mut client = proxied_client(&accel).await;
    let req = format!("CONNECT a.test:{port} HTTP/1.1\r\n\r\nGET /early HTTP/1.1\r\n\r\n");
    client.write_all(req.as_bytes()).await.unwrap();
    let got = read_until(&mut client, "a /early ").await;
    assert!(got.starts_with("HTTP/1.1 200 Connection Established\r\n\r\n"));
    // Counted while the tunnel is still open.
    assert!(accel.metrics().bytes_rx > 0);
}

#[tokio::test]
async fn socks5_connects_by_name_and_reports_a_failed_dial() {
    let (port, _) = origin("a").await;
    let (accel, _) = with_dns(MAX_HEDGE_DELAY, localhost_dns());
    // Taken but not listening, so that no other test gets the port.
    let closed = tokio::net::TcpSocket::new_v4().unwrap();
    closed.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let closed_port = closed.local_addr().unwrap().port();
    for (port, code) in [(port, 0), (closed_port, 4)] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (server, _) = listener.accept().await.unwrap();
        tokio::spawn(handle_socks5(server, accel.clone(), None));
        let mut hello = b"\x05\x01\x00\x05\x01\x00\x03\x06a.test".to_vec();
        hello.extend_from_slice(&port.to_be_bytes());
        client.write_all(&hello).await.unwrap();
        let mut reply = [0; 12];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, [5, 0, 5, code, 0, 1, 0, 0, 0, 0, 0, 0]);
        if code == 0 {
            client
                .write_all(b"GET /socks HTTP/1.1\r\n\r\n")
                .await
                .unwrap();
            read_until(&mut client, "a /socks ").await;
        }
    }
}

#[tokio::test]
async fn plain_http_requests_on_one_connection_reach_their_own_hosts() {
    let (port_a, accepted_a) = origin("a").await;
    let (port_b, accepted_b) = origin("b").await;
    let (accel, _) = with_dns(MAX_HEDGE_DELAY, localhost_dns());
    let mut client = proxied_client(&accel).await;
    for (port, path, body, want) in [
        (port_a, "/1", "", "a /1 "),
        (port_a, "/2", "hello", "a /2 hello"),
        (port_b, "/3", "", "b /3 "),
    ] {
        let req = format!(
            "POST http://x.test:{port}{path} HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        client.write_all(req.as_bytes()).await.unwrap();
        read_until(&mut client, want).await;
    }
    assert_eq!(accepted_a.load(Ordering::Relaxed), 1);
    assert_eq!(accepted_b.load(Ordering::Relaxed), 1);

    // Nothing may follow a chunked body, so it gets a connection of its own.
    let chunked = format!(
        "POST http://x.test:{port_b}/4 HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"
    );
    client.write_all(chunked.as_bytes()).await.unwrap();
    read_until(&mut client, "b /4 ").await;
    assert_eq!(accepted_b.load(Ordering::Relaxed), 2);

    // One that doesn't wait for the answer before it could get another server's.
    let mut client = proxied_client(&accel).await;
    let both = [(port_a, "/5"), (port_b, "/6")]
        .map(|(port, path)| format!("GET http://x.test:{port}{path} HTTP/1.1\r\n\r\n"));
    client.write_all(both.concat().as_bytes()).await.unwrap();
    let mut got = Vec::new();
    assert!(client.read_to_end(&mut got).await.is_err(), "no reset");
    assert_eq!(accepted_b.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn dns_lookups_are_shared_cached_and_refreshed_in_the_background() {
    let answer = localhost_dns();
    let (accel, lookups) = with_dns(MAX_HEDGE_DELAY, answer.clone());
    let public = vec![ip("93.184.216.34")];
    *answer.lock().unwrap() = public.clone();
    let (a, b) = tokio::join!(accel.resolve("a.test", 443), accel.resolve("a.test", 443));
    assert_eq!(
        (a.unwrap(), b.unwrap()),
        ((public.clone(), false), (public.clone(), false))
    );
    assert_eq!(lookups.load(Ordering::Relaxed), 1);

    // Past its fresh period the old answer still comes back at once, and a refresh starts.
    let moved = vec![ip("93.184.216.35")];
    *answer.lock().unwrap() = moved.clone();
    age_dns(&accel, "a.test", DNS_FRESH);
    assert_eq!(accel.resolve("a.test", 443).await.unwrap(), (public, true));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        accel.resolve("a.test", 443).await.unwrap(),
        (moved.clone(), true)
    );
    assert_eq!(lookups.load(Ordering::Relaxed), 2);

    age_dns(&accel, "a.test", DNS_STALE);
    assert_eq!(accel.resolve("a.test", 443).await.unwrap(), (moved, false));

    // A login page's private address must not outlive the login by much.
    *answer.lock().unwrap() = vec![ip("172.19.0.1")];
    accel.resolve("portal.test", 443).await.unwrap();
    age_dns(&accel, "portal.test", DNS_PRIVATE_TTL);
    assert!(!accel.resolve("portal.test", 443).await.unwrap().1);
}

#[tokio::test]
async fn delay_is_what_a_website_takes_to_answer_when_the_plane_answers_connections() {
    const SATELLITE: Duration = Duration::from_millis(300);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut site, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut hello = [0u8; 5];
                site.read_exact(&mut hello).await.unwrap();
                tokio::time::sleep(SATELLITE).await;
                site.write_all(b"reply").await.unwrap();
            });
        }
    });
    let delay_after = |port| async move {
        let (accel, _) = with_dns(MAX_HEDGE_DELAY, localhost_dns());
        let site = accel.dial_hedged("a.test", addr.port()).await.unwrap();
        let doorway = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut app = TcpStream::connect(doorway.local_addr().unwrap())
            .await
            .unwrap();
        let (local, _) = doorway.accept().await.unwrap();
        tokio::spawn(accel.clone().tunnel(local, vec![], site, "a.test", port));
        app.write_all(b"hello").await.unwrap();
        app.read_exact(&mut [0u8; 5]).await.unwrap();
        (accel.metrics().avg_rtt_ms, accel)
    };
    let (delay, accel) = delay_after(443).await;
    assert!(delay >= 300.0, "{delay} ms");
    accel.network_changed();
    assert_eq!(accel.metrics().avg_rtt_ms, 0.0);
    // A plain request may take long because the site is thinking.
    let (delay, _) = delay_after(80).await;
    assert!(delay < 300.0, "{delay} ms");
}

#[tokio::test]
async fn network_change_forgets_everything_including_lookups_in_progress() {
    let answer = localhost_dns();
    let (accel, _) = with_dns(MAX_HEDGE_DELAY, answer.clone());
    accel.resolve("old.test", 443).await.unwrap();
    accel.network().connect_ewma = Some(Duration::from_millis(5));
    let pending = tokio::spawn({
        let accel = accel.clone();
        async move { accel.resolve("pending.test", 443).await }
    });
    tokio::time::sleep(Duration::from_millis(5)).await;
    accel.network_changed();
    pending.await.unwrap().unwrap();
    let net = accel.network();
    assert!(net.dns.is_empty() && net.lookups.is_empty() && net.connect_ewma.is_none());
}

#[tokio::test]
async fn dial_tries_every_address_and_remembers_the_one_that_worked() {
    let (port, _) = origin("a").await;
    let live = ip("127.0.0.1");
    // Nothing listens on these, so they refuse at once.
    let addrs = vec![ip("127.0.0.2"), ip("127.0.0.3"), live];
    let (accel, _) = with_dns(MAX_HEDGE_DELAY, Arc::new(Mutex::new(addrs)));
    accel.dial_hedged("a.test", port).await.unwrap();
    assert_eq!(accel.resolve("a.test", 443).await.unwrap().0[0], live);
    assert_eq!(accel.metrics().hedged_failovers, 1);
}

#[tokio::test]
async fn dial_looks_up_again_when_a_cached_address_stops_working() {
    let (port, _) = origin("a").await;
    let answer = Arc::new(Mutex::new(vec![ip("127.0.0.2")]));
    let (accel, _) = with_dns(MAX_HEDGE_DELAY, answer.clone());
    accel.resolve("a.test", 443).await.unwrap();
    *answer.lock().unwrap() = vec![ip("127.0.0.1")];
    accel.dial_hedged("a.test", port).await.unwrap();
}

#[tokio::test]
async fn losing_connection_serves_the_next_dial_unless_the_server_closed_it() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (accel, _) = with_dns(MAX_HEDGE_DELAY, localhost_dns());
    let lose_race = || async {
        let mut attempts = JoinSet::new();
        attempts.spawn(async move {
            Attempt {
                ip: ip("127.0.0.1"),
                is_first: true,
                took: Duration::ZERO,
                res: TcpStream::connect(("127.0.0.1", port)).await,
            }
        });
        let generation = accel.network().generation;
        accel.keep_loser(attempts, "a.test", port, generation);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let net = accel.network();
        let spare = &net.spares[&("a.test".to_string(), port)];
        spare.stream.local_addr().unwrap()
    };

    let kept = lose_race().await;
    let dialed = accel.dial_hedged("a.test", port).await.unwrap();
    assert_eq!(dialed.local_addr().unwrap(), kept);
    let _open = listener.accept().await.unwrap();

    let closed = lose_race().await;
    drop(listener.accept().await.unwrap());
    tokio::time::sleep(Duration::from_millis(20)).await;
    let dialed = accel.dial_hedged("a.test", port).await.unwrap();
    assert_ne!(dialed.local_addr().unwrap(), closed);
}

#[test]
fn destinations_on_this_device_are_blocked_and_private_ones_limited() {
    let accel = DirectAccelerator::new();
    let ok = |addr: &str, port, spelled_out| {
        accel.check_destination(ip(addr), port, spelled_out).is_ok()
    };
    for addr in [
        "127.0.0.1",
        "0.0.0.0",
        "169.254.169.254",
        "::1",
        "::",
        "::ffff:127.0.0.1",
        "64:ff9b::7f00:1",
        "fe80::1",
    ] {
        assert!(!ok(addr, 80, false) && !ok(addr, 80, true), "{addr}");
    }
    for addr in ["172.19.0.1", "100.64.0.1", "fd00::1", "::ffff:10.0.0.1"] {
        assert!(ok(addr, 443, false) && ok(addr, 8123, true), "{addr}");
        assert!(!ok(addr, 8123, false), "{addr}");
    }
    for addr in ["1.1.1.1", "2606:4700::1111", "64:ff9b::101:101"] {
        assert!(ok(addr, 8123, false), "{addr}");
    }
    let mixed = [ip("192.168.1.1"), ip("127.0.0.1"), ip("1.1.1.1")];
    assert_eq!(accel.allowed_addrs(&mixed, 80).unwrap(), [ip("1.1.1.1")]);
    assert!(accel.allowed_addrs(&[ip("127.0.0.1")], 80).is_err());
}

#[tokio::test]
async fn a_public_name_server_has_no_say_about_connections_without_https() {
    let answer = localhost_dns();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let seen = asked.clone();
    let resolver: Resolver = Box::new(move |name| {
        seen.lock().unwrap().push(name.is_local);
        let answer = answer.lock().unwrap().clone();
        Box::pin(async move { Ok(answer) })
    });
    let accel = Arc::new(DirectAccelerator::with_resolver(MAX_HEDGE_DELAY, resolver));
    accel.use_public_names(true);
    // The answer for one port must not be reused for the other.
    for port in [443, 80, 443, 80] {
        accel.resolve("a.test", port).await.unwrap();
    }
    assert_eq!(*asked.lock().unwrap(), [false, true]);
    // Nor may it outlive the permission to use that server.
    accel.use_public_names(false);
    accel.resolve("b.test", 443).await.unwrap();
    assert_eq!(*asked.lock().unwrap(), [false, true, true]);
}

#[tokio::test]
async fn a_name_pointing_at_this_device_is_never_dialed() {
    let (port, accepted) = origin("a").await;
    let resolver: Resolver = Box::new(|_| Box::pin(async { Ok(vec![ip("127.0.0.1")]) }));
    let accel = Arc::new(DirectAccelerator::with_resolver(MAX_HEDGE_DELAY, resolver));
    for _ in 0..2 {
        assert!(accel.dial_hedged("evil.test", port).await.is_err());
    }
    assert_eq!(accepted.load(Ordering::Relaxed), 0);
}

#[test]
fn attempts_alternate_families_and_repeat_short_lists() {
    let (v4, v4b, v6, v6b) = (ip("1.1.1.1"), ip("1.0.0.1"), ip("2606::1"), ip("2606::2"));
    assert_eq!(attempt_order(&[v4], false), [v4, v4, v4]);
    assert_eq!(
        attempt_order(&[v6, v6b, v4, v4b], false),
        [v6, v4, v6b, v4b]
    );
    assert_eq!(attempt_order(&[v6, v6b, v4], true), [v4, v6, v6b]);
    assert_eq!(attempt_order(&[v6], true), [v6, v6, v6]);
}
