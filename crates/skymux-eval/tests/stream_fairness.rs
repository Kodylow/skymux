//! Streams that share a carrier must not block each other.
//!
//! The first tests are fast regressions on loopback. The `#[ignore]`d ones print timings over the
//! simulated satellite link:
//!
//! ```text
//! cargo test --release -p skymux-eval --test stream_fairness -- --ignored --nocapture geo_
//! cargo test --release -p skymux-eval --test stream_fairness -- --ignored --nocapture loopback_
//! ```

use skymux_core::{CarrierPool, MuxStream, PoolConfig, StreamEvent};
use skymux_eval::geo_sim::{GeoLinkSimulator, LinkProfile};
use skymux_eval::{free_port, wait_port, TempDir};
use skymux_proto::{
    build_client_tls_config, build_server_tls_config, generate_mtls_pki, EgressPolicy,
};
use skymux_relay::{run_relay, RelayConfig};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

const MIB: usize = 1024 * 1024;

enum Link {
    Satellite(LinkProfile),
    /// Bytes per second; see [`start_bottleneck`].
    Bottleneck(usize),
}

struct Fixture {
    pool: Arc<CarrierPool>,
    origin: SocketAddr,
    relay: JoinHandle<()>,
    sim: Option<GeoLinkSimulator>,
    _pki: TempDir,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.relay.abort();
        if let Some(sim) = self.sim.take() {
            sim.stop();
        }
    }
}

/// Origin protocol: the client sends an 8-byte length, then the origin returns that many bytes.
/// Length 0 means "never read again", which models a server that stops accepting an upload.
async fn serve_origin(mut sock: TcpStream) -> std::io::Result<()> {
    let want = sock.read_u64().await? as usize;
    if want == 0 {
        std::future::pending::<()>().await;
    }
    let chunk = vec![0x5A; 64 * 1024];
    let mut left = want;
    while left > 0 {
        let n = left.min(chunk.len());
        sock.write_all(&chunk[..n]).await?;
        left -= n;
    }
    Ok(())
}

/// One carrier, so every stream in the test is forced to share it.
async fn single_carrier(link: Option<Link>, watchdog: bool) -> Fixture {
    let pki = TempDir::new("skymux-fair-", None).unwrap();
    let names = ["127.0.0.1".to_string(), "localhost".to_string()];
    generate_mtls_pki(pki.path(), &names).unwrap();
    let file = |name: &str| pki.path().join(name);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            tokio::spawn(serve_origin(sock));
        }
    });

    let relay_port = free_port().unwrap();
    let relay_tls =
        build_server_tls_config(&file("ca.crt"), &file("relay.crt"), &file("relay.key")).unwrap();
    let relay_config = RelayConfig {
        listen_addr: format!("127.0.0.1:{relay_port}"),
        egress_policy: EgressPolicy {
            allow_loopback: true,
            allow_private: false,
            allowed_ports: None,
        },
        priority_scheduling: true,
        ..RelayConfig::default()
    };
    let relay = tokio::spawn(async move {
        run_relay(relay_config, relay_tls).await.unwrap();
    });
    assert!(wait_port(relay_port, Duration::from_secs(5)).await);

    let mut sim = None;
    let entry_port = match link {
        None => relay_port,
        Some(Link::Satellite(profile)) => {
            let started = GeoLinkSimulator::start("127.0.0.1", 0, "127.0.0.1", relay_port, profile);
            sim.insert(started.await.unwrap()).port()
        }
        Some(Link::Bottleneck(bytes_per_sec)) => {
            start_bottleneck(([127, 0, 0, 1], relay_port).into(), bytes_per_sec).await
        }
    };
    let client_tls =
        build_client_tls_config(&file("ca.crt"), &file("client.crt"), &file("client.key")).unwrap();
    let mut pool_config = PoolConfig::default();
    pool_config.relay_addr = format!("127.0.0.1:{entry_port}");
    pool_config.num_carriers = 1;
    pool_config.optimistic_open = true;
    pool_config.priority_scheduling = true;
    pool_config.blackhole_watchdog = watchdog;
    let pool = CarrierPool::start(pool_config, client_tls).unwrap();
    while pool.metrics().await.healthy_carriers == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Fixture {
        pool,
        origin,
        relay,
        sim,
        _pki: pki,
    }
}

impl Fixture {
    async fn request(&self, len: usize) -> MuxStream {
        let host = self.origin.ip().to_string();
        let mut stream = self
            .pool
            .open_stream(&host, self.origin.port())
            .await
            .unwrap();
        stream.send_data(&(len as u64).to_be_bytes()).await.unwrap();
        stream
    }

    async fn fetch(&self, len: usize) -> Duration {
        let start = Instant::now();
        let mut stream = self.request(len).await;
        assert_eq!(drain(&mut stream).await, len);
        start.elapsed()
    }
}

/// Reads to the end and returns the number of bytes received.
async fn drain(stream: &mut MuxStream) -> usize {
    let mut got = 0;
    loop {
        match stream.recv().await {
            Some(StreamEvent::Data(data)) => got += data.len(),
            Some(StreamEvent::Fin) => return got,
            other => panic!("stream ended early after {got} bytes: {other:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn paused_download_does_not_block_other_streams() {
    let fx = single_carrier(None, false).await;
    let mut paused = fx.request(32 * MIB).await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    tokio::time::timeout(Duration::from_secs(5), fx.fetch(64 * 1024))
        .await
        .expect("a paused download must not block another stream on the same carrier");

    // Pausing is not failing: the download must still complete once its reader resumes.
    let resumed = tokio::time::timeout(Duration::from_secs(20), drain(&mut paused)).await;
    assert_eq!(resumed.expect("paused download must resume"), 32 * MIB);
}

/// The watchdog treats a silent carrier as dead, so a paused reader must not silence it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn paused_download_survives_the_blackhole_watchdog() {
    let fx = single_carrier(None, true).await;
    let mut paused = fx.request(32 * MIB).await;
    tokio::time::sleep(Duration::from_secs(4)).await;

    assert_eq!(fx.pool.metrics().await.blackhole_evictions, 0);
    let resumed = tokio::time::timeout(Duration::from_secs(20), drain(&mut paused)).await;
    assert_eq!(resumed.expect("paused download must resume"), 32 * MIB);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stalled_upload_does_not_block_other_streams() {
    let fx = single_carrier(None, false).await;
    let mut upload = fx.request(0).await;
    let uploading = tokio::spawn(async move {
        let chunk = vec![0u8; 64 * 1024];
        for _ in 0..(32 * MIB / chunk.len()) {
            upload.send_data(&chunk).await.unwrap();
        }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;

    tokio::time::timeout(Duration::from_secs(5), fx.fetch(64 * 1024))
        .await
        .expect("a stalled upload must not block another stream on the same carrier");
    uploading.abort();
}

fn geo(bandwidth_mbps: f64) -> Link {
    Link::Satellite(LinkProfile {
        bandwidth_mbps,
        ..LinkProfile::default()
    })
}

fn median(mut samples: Vec<Duration>) -> Duration {
    samples.sort();
    samples[samples.len() / 2]
}

/// How long page-sized fetches take while a large download runs on the same carrier.
async fn pages_during_bulk_download(mbps: f64, page_len: usize) {
    let fx = single_carrier(Some(geo(mbps)), false).await;
    let mut bulk = fx.request(1024 * MIB).await;
    let reading = tokio::spawn(async move { drain(&mut bulk).await });
    tokio::time::sleep(Duration::from_secs(6)).await;
    let mut samples = Vec::new();
    for _ in 0..5 {
        let fetch = tokio::time::timeout(Duration::from_secs(30), fx.fetch(page_len)).await;
        samples.push(fetch.unwrap_or(Duration::from_secs(30)));
    }
    reading.abort();
    println!(
        "page_during_bulk link={mbps}Mbps page={}KiB: median {:.2}s max {:.2}s",
        page_len / 1024,
        median(samples.clone()).as_secs_f64(),
        samples.iter().max().unwrap().as_secs_f64(),
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "measurement"]
async fn geo_pages_during_bulk_download() {
    tokio::join!(
        pages_during_bulk_download(4.5, 8 * 1024),
        pages_during_bulk_download(4.5, 100 * 1024),
        pages_during_bulk_download(20.0, 8 * 1024),
        pages_during_bulk_download(20.0, 100 * 1024),
    );
}

/// A page fetch while another download on the same carrier is paused by its reader.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "measurement"]
async fn geo_page_during_paused_download() {
    let fx = single_carrier(Some(geo(20.0)), false).await;
    let _paused = fx.request(1024 * MIB).await;
    tokio::time::sleep(Duration::from_secs(8)).await;
    match tokio::time::timeout(Duration::from_secs(30), fx.fetch(8 * 1024)).await {
        Ok(took) => println!("page_during_paused link=20Mbps: {:.2}s", took.as_secs_f64()),
        Err(_) => println!("page_during_paused link=20Mbps: not finished after 30s"),
    }
}

/// Flow control must not cost throughput when a single download has the link to itself.
async fn single_download(mbps: f64, len: usize) {
    let fx = single_carrier(Some(geo(mbps)), false).await;
    let took = fx.fetch(len).await.as_secs_f64();
    let rate = len as f64 * 8.0 / took / 1e6;
    println!(
        "single_download link={mbps}Mbps size={}MiB: {rate:.1} Mbps ({took:.1}s)",
        len / MIB
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "measurement"]
async fn geo_single_download() {
    tokio::join!(
        single_download(4.5, 6 * MIB),
        single_download(20.0, 24 * MIB),
        single_download(50.0, 48 * MIB),
        single_download(50.0, 144 * MIB),
    );
}

/// A link that is slow to accept data, as a congested TCP path is, so that a backlog collects in
/// the relay's own socket. The satellite simulator reads eagerly and hides that queue.
async fn start_bottleneck(upstream: SocketAddr, bytes_per_sec: usize) -> u16 {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let listener = socket.listen(64).unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let upstream_socket = tokio::net::TcpSocket::new_v4().unwrap();
            upstream_socket.set_recv_buffer_size(32 * 1024).unwrap();
            let (mut up_rd, mut up_wr) = upstream_socket
                .connect(upstream)
                .await
                .unwrap()
                .into_split();
            let (mut client_rd, mut client_wr) = client.into_split();
            tokio::spawn(async move { tokio::io::copy(&mut client_rd, &mut up_wr).await });
            tokio::spawn(async move {
                let mut buf = vec![0u8; 16 * 1024];
                while let Ok(n @ 1..) = up_rd.read(&mut buf).await {
                    if client_wr.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                    let pace = Duration::from_secs_f64(n as f64 / bytes_per_sec as f64);
                    tokio::time::sleep(pace).await;
                }
            });
        }
    });
    port
}

/// Several downloads together must not queue ahead of a page inside the relay's socket.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "measurement"]
async fn geo_page_behind_congested_relay_socket() {
    let fx = single_carrier(Some(Link::Bottleneck(562_500)), false).await;
    let mut readers = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let mut bulk = fx.request(1024 * MIB).await;
        readers.spawn(async move { drain(&mut bulk).await });
    }
    tokio::time::sleep(Duration::from_secs(8)).await;
    let mut samples = Vec::new();
    for _ in 0..5 {
        let fetch = tokio::time::timeout(Duration::from_secs(15), fx.fetch(8 * 1024)).await;
        samples.push(fetch.unwrap_or(Duration::from_secs(15)));
    }
    let median = median(samples).as_secs_f64();
    println!("page_behind_8_downloads link=4.5Mbps, congested: median {median:.2}s");
}

/// Uses every core, so run it apart from the satellite measurements.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "measurement"]
async fn loopback_single_download() {
    let fx = single_carrier(None, false).await;
    let mut rates = Vec::new();
    for _ in 0..5 {
        rates.push(fx.fetch(512 * MIB).await);
    }
    let rate = 512.0 * MIB as f64 / median(rates).as_secs_f64() / 1e6;
    println!("single_download link=loopback: {rate:.0} MB/s");
}
