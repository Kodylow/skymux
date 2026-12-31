//! Sites that are nearer than the relay, over a real relay on this machine. The direct way and the
//! relay's lead to the same site, so what each of them counts tells which one was used.

use super::*;
use crate::direct::DirectAccelerator;
use skymux_eval::free_port;
use skymux_relay::{run_ws_relay, NoApp, RelayConfig};
use std::future::Future;
use std::net::IpAddr;

const HELLO: &[u8] = b"\x16\x03\x01\x00\x05hello";
const ANSWER: &[u8] = b"\x16\x03\x03\x00\x02ok";
const MORE: &[u8] = b"more of the download";
const HOST: &str = "localhost";
/// So long that a direct connection is in time however busy this machine is.
const FAR_RELAY: Duration = Duration::from_secs(60);

async fn relay() -> Arc<CarrierPool> {
    let address = SocketAddr::from(([127, 0, 0, 1], free_port().unwrap()));
    let config = RelayConfig {
        listen_addr: address.to_string(),
        egress_policy: EgressPolicy {
            allow_loopback: true,
            allow_private: false,
            allowed_ports: None,
        },
        ..RelayConfig::default()
    };
    let mut relay = Box::pin(run_ws_relay(config, TOKEN.to_string(), Arc::new(NoApp)));
    // It listens before it first waits for anything.
    let started = std::future::poll_fn(|cx| Poll::Ready(relay.as_mut().poll(cx))).await;
    if let Poll::Ready(ended) = started {
        panic!("the relay didn't start: {ended:?}");
    }
    tokio::spawn(relay);
    let pool = relay_at(address);
    tokio::time::timeout(Duration::from_secs(10), pool.connected())
        .await
        .expect("the relay lets nobody in");
    pool
}

/// Answers each hello, except the next one after `refuses` was set, and then echoes. Returns its port.
async fn tls_site(refuses: Arc<AtomicBool>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut conn, _)) = listener.accept().await {
            let refuses = refuses.clone();
            tokio::spawn(async move {
                let mut hello = [0; HELLO.len()];
                if conn.read_exact(&mut hello).await.is_err()
                    || refuses.swap(false, Ordering::Relaxed)
                {
                    return;
                }
                assert_eq!(hello, HELLO);
                let _ = conn.write_all(ANSWER).await;
                let (mut from, mut to) = conn.split();
                let _ = tokio::io::copy(&mut from, &mut to).await;
            });
        }
    });
    port
}

struct World {
    traffic: Arc<AppTraffic>,
    direct: Arc<DirectAccelerator>,
    pool: Arc<CarrierPool>,
    refuses: Arc<AtomicBool>,
    port: u16,
}

impl World {
    /// `address` is where this network says that every site is, if it answers at all.
    async fn new(
        address: Option<&str>,
        trip: Duration,
        change: impl FnOnce(AppTraffic) -> AppTraffic,
    ) -> Self {
        let address: Option<IpAddr> = address.map(|ip| ip.parse().unwrap());
        let direct = Arc::new(DirectAccelerator::with_answer(address).allow_loopback());
        let pool = relay().await;
        let mut traffic = AppTraffic::new(Some(pool.clone()), direct.clone()).relay_any_port();
        traffic.nearer = Some(Nearer::pretending(trip));
        let refuses = Arc::default();
        Self {
            traffic: Arc::new(change(traffic)),
            direct,
            pool,
            port: tls_site(Arc::clone(&refuses)).await,
            refuses,
        }
    }

    /// An app that has sent its hello and heard the answer.
    async fn talk(&self) -> TcpStream {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut app = TcpStream::connect(address).await.unwrap();
        let (ours, _) = listener.accept().await.unwrap();
        let (traffic, port) = (self.traffic.clone(), self.port);
        tokio::spawn(async move { traffic.carry(ours, HOST, port).await });
        app.write_all(HELLO).await.unwrap();
        let mut answer = [0; ANSWER.len()];
        tokio::time::timeout(Duration::from_secs(10), app.read_exact(&mut answer))
            .await
            .expect("no answer")
            .unwrap();
        assert_eq!(answer, ANSWER);
        app
    }

    fn remember_as_near(&self) {
        let nearer = self.traffic.nearer.as_ref().unwrap();
        let trial = nearer.trial(&self.pool, HOST, self.port).unwrap();
        nearer.note(&trial, true);
    }

    fn is_known_as_far(&self) -> bool {
        let nearer = self.traffic.nearer.as_ref().unwrap();
        nearer.trial(&self.pool, HOST, self.port).is_none()
    }

    /// Bytes that came directly, and connections that were opened through the relay.
    async fn ways(&self) -> (u64, u64) {
        let direct = self.direct.metrics().bytes_rx;
        (direct, self.pool.metrics().await.total_streams_opened)
    }
}

/// Fails if `done` doesn't become true.
async fn eventually(what: &str, mut done: impl AsyncFnMut() -> bool) {
    let waited = tokio::time::timeout(Duration::from_secs(10), async {
        while !done().await {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    });
    waited.await.unwrap_or_else(|_| panic!("never {what}"));
}

#[tokio::test]
async fn a_near_site_goes_directly_and_leaves_nothing_on_the_relay() {
    let world = World::new(Some("127.0.0.1"), FAR_RELAY, |t| t.without_fallback()).await;
    let _first = world.talk().await;
    let (direct, relayed) = world.ways().await;
    assert_eq!(direct, ANSWER.len() as u64);
    assert_eq!(world.pool.metrics().await.active_streams, 0);

    // Now that it is known to be near, the relay isn't even asked.
    let _second = world.talk().await;
    assert_eq!(world.ways().await, (direct * 2, relayed));
}

#[tokio::test]
async fn a_far_site_goes_through_the_relay_and_is_tested_once() {
    let world = World::new(None, Duration::from_millis(10), |t| t.without_fallback()).await;
    for connections in 1..=2 {
        let _app = world.talk().await;
        assert_eq!(world.ways().await, (0, connections));
        eventually("known as far", async || world.is_known_as_far()).await;
    }
    assert_eq!(world.direct.counters().dns_cache_misses, 1);
}

#[tokio::test]
async fn a_site_that_the_network_blocks_goes_through_the_relay() {
    // Nothing listens on the first. The others are what filters answer for a site they block.
    for blocked in ["::1", "10.1.2.3", "0.0.0.0"] {
        let world = World::new(Some(blocked), FAR_RELAY, |t| t.without_fallback()).await;
        let _app = world.talk().await;
        assert_eq!(world.ways().await, (0, 1), "{blocked}");
        assert!(world.is_known_as_far(), "{blocked}");
    }
}

#[tokio::test]
async fn a_site_that_is_cut_off_after_the_hello_moves_to_the_relay_unnoticed() {
    let world = World::new(Some("127.0.0.1"), FAR_RELAY, |t| t.without_fallback()).await;
    world.remember_as_near();
    world.refuses.store(true, Ordering::Relaxed);
    let _app = world.talk().await;
    assert_eq!(world.ways().await, (0, 1));
    assert!(world.is_known_as_far());
}

#[tokio::test]
async fn a_certificate_that_the_app_turns_down_sends_the_next_try_to_the_relay() {
    let world = World::new(Some("127.0.0.1"), FAR_RELAY, |t| t.without_fallback()).await;
    let mut app = world.talk().await;
    assert!(!world.is_known_as_far());
    app.write_all(b"\x15\x03\x03\x00\x02\x02\x2a")
        .await
        .unwrap();
    drop(app);
    eventually("known as far", async || world.is_known_as_far()).await;
}

#[tokio::test]
async fn a_site_that_is_cut_off_after_its_answer_sends_the_next_try_to_the_relay() {
    let world = World::new(Some("127.0.0.1"), FAR_RELAY, |t| t.without_fallback()).await;
    drop(world.talk().await);
    eventually("known as far", async || world.is_known_as_far()).await;
}

#[tokio::test]
async fn a_direct_connection_ends_when_the_device_leaves_the_network() {
    let world = World::new(Some("127.0.0.1"), FAR_RELAY, |t| t.without_fallback()).await;
    let app = world.talk().await;
    // The connection may not be waiting for the news yet, so it is repeated.
    eventually("ended", async || {
        world.traffic.network_changed();
        matches!(app.try_read(&mut [0; 1]), Ok(0))
    })
    .await;
}

/// What phones rely on: a download goes on when they leave the Wi-Fi, however near its site is.
#[tokio::test]
async fn always_relay_keeps_a_connection_when_the_device_leaves_the_network() {
    let world = World::new(Some("127.0.0.1"), FAR_RELAY, |t| t.always_relay(true)).await;
    let mut app = world.talk().await;
    for _ in 0..3 {
        world.traffic.network_changed();
        world.pool.network_changed(true).await;
        app.write_all(MORE).await.unwrap();
        let mut echo = [0; MORE.len()];
        tokio::time::timeout(Duration::from_secs(30), app.read_exact(&mut echo))
            .await
            .expect("the connection stalled")
            .unwrap();
        assert_eq!(echo, MORE);
    }
}

#[tokio::test]
async fn always_relay_never_even_looks_a_site_up() {
    let world = World::new(Some("127.0.0.1"), FAR_RELAY, |t| {
        t.without_fallback().always_relay(true)
    })
    .await;
    let _app = world.talk().await;
    assert_eq!(world.ways().await, (0, 1));
    assert_eq!(world.direct.counters().dns_cache_misses, 0);
}

/// A phone finds what is on board the plane, also while nearby sites stay on the relay. On a computer
/// the Wi-Fi's name server must not be able to draw sites away from the relay.
#[tokio::test]
async fn only_a_phone_asks_the_wifi_about_a_site_that_gave_no_answer() {
    type Kind = fn(AppTraffic) -> AppTraffic;
    let computers: [Kind; 2] = [AppTraffic::without_fallback, AppTraffic::only_when_down];
    let phone: Kind = |t| t;
    for (kind, lookups) in [(phone, 1), (computers[0], 0), (computers[1], 0)] {
        let is_phone = lookups == 1;
        let world = World::new(Some("10.1.2.3"), Duration::ZERO, |t| {
            kind(t.always_relay(true))
        })
        .await;
        let (app, ours) = tokio::io::duplex(1024);
        let stream = world.pool.open_stream(HOST, world.port).await.unwrap();
        drop(app);
        let traffic = world.traffic.clone();
        let carried = traffic.tunnel_relayed(ours, Vec::new(), stream, HOST, world.port);
        let _ = tokio::time::timeout(Duration::from_secs(10), carried).await;
        assert_eq!(world.direct.counters().dns_cache_misses, lookups);
        assert_eq!(world.traffic.is_for_relay(HOST, 443), !is_phone);
    }
}

#[tokio::test]
async fn a_cut_off_near_site_recovers_while_the_relay_is_still_opening() {
    // Slow-opening relay: accepts TCP immediately, delays the WebSocket 101 so the carrier stays
    // opening while the near site cuts off the direct connection and triggers fallback to the relay.
    let relay_addr = SocketAddr::from(([127, 0, 0, 1], free_port().unwrap()));
    let config = RelayConfig {
        listen_addr: relay_addr.to_string(),
        egress_policy: EgressPolicy {
            allow_loopback: true,
            allow_private: false,
            allowed_ports: None,
        },
        ..RelayConfig::default()
    };
    let mut relay_fut = Box::pin(run_ws_relay(config, TOKEN.to_string(), Arc::new(NoApp)));
    let started = std::future::poll_fn(|cx| Poll::Ready(relay_fut.as_mut().poll(cx))).await;
    assert!(matches!(started, Poll::Pending));
    tokio::spawn(relay_fut);

    let gate = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gate_addr = gate.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = gate.accept().await {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(200)).await;
                if let Ok(mut upstream) = TcpStream::connect(relay_addr).await {
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                }
            });
        }
    });

    let address: Option<IpAddr> = Some("127.0.0.1".parse().unwrap());
    let direct = Arc::new(DirectAccelerator::with_answer(address).allow_loopback());
    let pool = relay_at(gate_addr);
    let mut traffic = AppTraffic::new(Some(pool.clone()), direct).relay_any_port();
    traffic.nearer = Some(Nearer::pretending(FAR_RELAY));
    let traffic = Arc::new(traffic);

    let refuses = Arc::new(AtomicBool::new(true));
    let port = tls_site(Arc::clone(&refuses)).await;
    // Mark HOST as near so `dial_nearer` takes the `AppConn::Near` path without waiting for relay.
    let trial = traffic
        .nearer
        .as_ref()
        .unwrap()
        .trial(&pool, HOST, port)
        .unwrap();
    traffic.nearer.as_ref().unwrap().note(&trial, true);

    assert!(!pool.is_connected().await);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut app = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (ours, _) = listener.accept().await.unwrap();
    let task = tokio::spawn(async move { traffic.carry(ours, HOST, port).await });

    app.write_all(HELLO).await.unwrap();
    let mut answer = [0; ANSWER.len()];
    tokio::time::timeout(Duration::from_secs(10), app.read_exact(&mut answer))
        .await
        .expect("no answer after near-site refusal during opening carrier")
        .unwrap();
    assert_eq!(answer, ANSWER);
    drop(app);
    let _ = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("carry task hung")
        .expect("carry task panicked");
}

#[tokio::test]
async fn a_near_site_wins_without_waiting_for_a_stalled_relay_upgrade() {
    // Stalled relay: accepts TCP immediately (so open_timed returns EarlyRelay) and never answers
    // the WebSocket upgrade. A nearby site must win its direct race immediately instead of waiting
    // for the 2s RELAY_WAIT fallback timeout.
    let stalled = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stalled_addr = stalled.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((sock, _)) = stalled.accept().await {
            held.push(sock);
        }
    });

    let address: Option<IpAddr> = Some("127.0.0.1".parse().unwrap());
    let direct = Arc::new(DirectAccelerator::with_answer(address).allow_loopback());
    let pool = relay_at(stalled_addr);
    let mut traffic = AppTraffic::new(Some(pool), direct.clone()).relay_any_port();
    traffic.nearer = Some(Nearer::pretending(FAR_RELAY));
    let traffic = Arc::new(traffic);

    let port = tls_site(Arc::default()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut app = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (ours, _) = listener.accept().await.unwrap();
    tokio::spawn(async move { traffic.carry(ours, HOST, port).await });

    let started = tokio::time::Instant::now();
    app.write_all(HELLO).await.unwrap();
    let mut answer = [0; ANSWER.len()];
    tokio::time::timeout(Duration::from_secs(5), app.read_exact(&mut answer))
        .await
        .expect("no answer from nearby site")
        .unwrap();
    assert_eq!(answer, ANSWER);
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(500),
        "nearby site waited for stalled relay upgrade instead of winning direct race: {elapsed:?}"
    );
    assert_eq!(direct.metrics().bytes_rx, ANSWER.len() as u64);
}

#[tokio::test]
async fn chosen_sites_and_sign_in_pages_stay_off_the_relay_untested() {
    // Even an endless trial would have been over at once.
    let sites = Arc::new(DirectSites::new(&["chosen.example"]).unwrap());
    let world = World::new(Some("127.0.0.1"), Duration::ZERO, |t| {
        t.with_direct_sites(sites)
    })
    .await;
    let dial = async |host| world.traffic.dial(host, world.port).await.unwrap();
    let chosen = dial("WWW.Chosen.example.").await;
    assert!(matches!(chosen, AppConn::Chosen(_)));
    for page in ["captive.apple.com", "Captive.Apple.com."] {
        assert!(matches!(dial(page).await, AppConn::Direct(_)), "{page}");
    }
    assert_eq!(world.ways().await.1, 0);
}
