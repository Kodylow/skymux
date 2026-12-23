#[path = "link.rs"]
mod link;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, ensure, Context, Result};
use skymux_core::{CarrierPool, MuxStream, PoolConfig, StreamEvent};
use skymux_proto::{
    build_client_tls_config, build_server_tls_config, generate_mtls_pki, EgressPolicy,
};
use skymux_quic::{QuicSettings, QuicTuning};
use skymux_relay::{run_quic_relay, run_relay, RelayConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use link::{Link, LinkProfile, Namespace, CLIENT_IP, RELAY_IP};

const RELAY_PORT: u16 = 8444;
const ORIGIN_PORT: u16 = 9000;
/// One page: 30 objects, about 1 MB in total.
const PAGE_OBJECTS: usize = 30;
/// More than any link here can deliver while a download is being timed.
const ENDLESS_BYTES: u32 = 200_000_000;
const BULK_WINDOW: Duration = Duration::from_secs(12);
const SMALL_BYTES: u32 = 2_000;

const USAGE: &str = "usage:
  lossy_link cell --transport tcp|quic --carriers N --cc CC --loss PCT --mbps N --seed N
                  [--block-udp] [--blackhole]
  lossy_link matrix --out FILE [--seeds N] [--jobs N] [--mbps A,B] [--loss A,B]
                    [--cells tcp:8:bbr,quic:2:bbr,...] [--block-udp] [--blackhole]

--cc is bbr or cubic for tcp, and satellite, bbr, cubic or newreno for quic.";

pub fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mode = args.next().ok_or_else(|| anyhow!(USAGE))?;
    let opts = Options::parse(args)?;
    match mode.as_str() {
        "cell" => run_cell(&opts),
        "matrix" => run_matrix(&opts),
        _ => bail!(USAGE),
    }
}

struct Options(BTreeMap<String, String>);

impl Options {
    fn parse(args: impl Iterator<Item = String>) -> Result<Self> {
        let mut map = BTreeMap::new();
        let mut args = args.peekable();
        while let Some(arg) = args.next() {
            let key = arg.strip_prefix("--").ok_or_else(|| anyhow!(USAGE))?;
            let value = args
                .next_if(|next| !next.starts_with("--"))
                .unwrap_or_else(|| "true".to_string());
            map.insert(key.to_string(), value);
        }
        Ok(Self(map))
    }

    fn get(&self, key: &str) -> Result<&str> {
        self.0
            .get(key)
            .map(String::as_str)
            .ok_or_else(|| anyhow!("missing --{key}\n{USAGE}"))
    }

    fn or<'a>(&'a self, key: &str, default: &'a str) -> &'a str {
        self.0.get(key).map_or(default, String::as_str)
    }

    fn flag(&self, key: &str) -> bool {
        self.0.contains_key(key)
    }
}

// ---------------------------------------------------------------- matrix

fn run_matrix(opts: &Options) -> Result<()> {
    let seeds: u64 = opts.or("seeds", "5").parse()?;
    let jobs: usize = opts.or("jobs", "12").parse()?;
    let cells = opts.or(
        "cells",
        "tcp:8:bbr,tcp:8:cubic,quic:1:bbr,quic:2:bbr,quic:2:cubic,quic:2:newreno",
    );
    let mut work = Vec::new();
    for seed in 1..=seeds {
        for mbps in opts.or("mbps", "2.5,20").split(',') {
            for loss in opts.or("loss", "0,1,3").split(',') {
                for cell in cells.split(',') {
                    let parts: Vec<&str> = cell.split(':').collect();
                    let [transport, carriers, cc] = parts[..] else {
                        bail!("bad cell {cell:?}\n{USAGE}");
                    };
                    let mut args = vec!["cell".to_string()];
                    for (key, value) in [
                        ("transport", transport),
                        ("carriers", carriers),
                        ("cc", cc),
                        ("loss", loss),
                        ("mbps", mbps),
                        ("seed", &seed.to_string()),
                    ] {
                        args.push(format!("--{key}"));
                        args.push(value.to_string());
                    }
                    for flag in ["block-udp", "blackhole"] {
                        if opts.flag(flag) {
                            args.push(format!("--{flag}"));
                        }
                    }
                    work.push(args);
                }
            }
        }
    }

    let exe = std::env::current_exe()?;
    let total = work.len();
    let queue = std::sync::Mutex::new(work.into_iter());
    let results = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..jobs {
            scope.spawn(|| loop {
                let Some(args) = queue.lock().unwrap().next() else {
                    return;
                };
                let line = match std::process::Command::new(&exe).args(&args).output() {
                    Ok(o) if o.status.success() => {
                        String::from_utf8_lossy(&o.stdout).trim().to_string()
                    }
                    Ok(o) => {
                        eprintln!("FAILED {args:?}: {}", String::from_utf8_lossy(&o.stderr));
                        continue;
                    }
                    Err(e) => {
                        eprintln!("FAILED {args:?}: {e}");
                        continue;
                    }
                };
                results.lock().unwrap().push(line);
            });
        }
    });
    let results = results.into_inner().unwrap();
    std::fs::write(opts.get("out")?, results.join("\n") + "\n")?;
    eprintln!("{}/{total} cells completed", results.len());
    ensure!(results.len() == total, "some cells failed");
    Ok(())
}

// ---------------------------------------------------------------- one cell

fn run_cell(opts: &Options) -> Result<()> {
    let transport = opts.get("transport")?.to_string();
    let cc = opts.get("cc")?.to_string();
    let carriers: usize = opts.get("carriers")?.parse()?;
    let loss: f64 = opts.get("loss")?.parse()?;
    let mbps: f64 = opts.get("mbps")?.parse()?;
    let seed: u64 = opts.get("seed")?.parse()?;
    let blackhole = opts.flag("blackhole");
    let quic = match transport.as_str() {
        "quic" => Some(QuicTuning {
            congestion_control: cc.parse()?,
            ..QuicTuning::default()
        }),
        "tcp" => None,
        _ => bail!(USAGE),
    };
    let tcp_cc = if quic.is_none() { cc.as_str() } else { "bbr" };
    ensure!(
        matches!(tcp_cc, "bbr" | "cubic"),
        "TCP cells support bbr and cubic"
    );

    skymux_proto::install_crypto_provider();
    let pki = std::env::temp_dir().join(format!("skymux-lossy-{}", std::process::id()));
    generate_mtls_pki(&pki, &["localhost".to_string()])?;
    let server_tls = build_server_tls_config(
        &pki.join("ca.crt"),
        &pki.join("relay.crt"),
        &pki.join("relay.key"),
    )?;
    let client_tls = build_client_tls_config(
        &pki.join("ca.crt"),
        &pki.join("client.crt"),
        &pki.join("client.key"),
    )?;
    std::fs::remove_dir_all(&pki)?;

    let (tun_tx, tun_rx) = mpsc::channel();
    let relay_tun = tun_tx.clone();
    let relay_cc = tcp_cc.to_string();
    std::thread::spawn(move || {
        let res = (|| {
            let ns = Namespace::enter(RELAY_IP, &relay_cc)?;
            relay_tun.send((true, ns.tun))?;
            ns.runtime.block_on(relay_side(server_tls, quic))
        })();
        eprintln!("relay side stopped: {res:?}");
        std::process::exit(1);
    });

    let (go_tx, go_rx) = mpsc::channel::<Arc<Link>>();
    let client_cc = tcp_cc.to_string();
    let client = std::thread::spawn(move || {
        let ns = Namespace::enter(CLIENT_IP, &client_cc)?;
        tun_tx.send((false, ns.tun))?;
        let link = go_rx.recv()?;
        let settings = quic.map(|tuning| QuicSettings {
            relay_addr: format!("{RELAY_IP}:{RELAY_PORT}"),
            connections: carriers,
            tuning,
        });
        // A QUIC pool still has eight slots, so its TCP fallback matches the TCP pool.
        let slots = if quic.is_some() { 8 } else { carriers };
        ns.runtime
            .block_on(client_side(client_tls, slots, settings, link, blackhole))
    });

    let (first, second) = (tun_rx.recv()?, tun_rx.recv()?);
    let (relay_tun, client_tun) = if first.0 {
        (first.1, second.1)
    } else {
        (second.1, first.1)
    };
    let link = Link::start(
        client_tun,
        relay_tun,
        LinkProfile {
            one_way: Duration::from_millis(300),
            down_mbps: mbps,
            up_mbps: (mbps / 4.0).max(1.0),
            loss: loss / 100.0,
            block_udp: opts.flag("block-udp"),
            seed,
        },
    );
    go_tx.send(link)?;
    let mut report = client
        .join()
        .map_err(|_| anyhow!("client side panicked"))??;
    let fields = report.as_object_mut().context("report is an object")?;
    fields.insert(
        "transport".into(),
        format!("{transport}{carriers}-{cc}").into(),
    );
    fields.insert("loss_pct".into(), loss.into());
    fields.insert("mbps".into(), mbps.into());
    fields.insert("seed".into(), seed.into());
    println!("{report}");
    Ok(())
}

async fn relay_side(tls: Arc<rustls::ServerConfig>, quic: Option<QuicTuning>) -> Result<()> {
    let origin = TcpListener::bind(("127.0.0.1", ORIGIN_PORT)).await?;
    tokio::spawn(async move {
        while let Ok((mut conn, _)) = origin.accept().await {
            tokio::spawn(async move {
                let mut left = conn.read_u32().await? as usize;
                let chunk = [0x5a; 16 * 1024];
                while left > 0 {
                    let n = left.min(chunk.len());
                    conn.write_all(&chunk[..n]).await?;
                    left -= n;
                }
                conn.shutdown().await
            });
        }
    });
    let config = RelayConfig {
        listen_addr: format!("{RELAY_IP}:{RELAY_PORT}"),
        egress_policy: EgressPolicy {
            allow_loopback: true,
            allow_private: false,
            allowed_ports: None,
        },
        ..RelayConfig::default()
    };
    if let Some(tuning) = quic {
        let (config, tls) = (config.clone(), tls.clone());
        tokio::spawn(async move {
            let res = run_quic_relay(config, tls, tuning).await;
            eprintln!("QUIC relay stopped: {res:?}");
        });
    }
    run_relay(config, tls).await
}

struct Fetch {
    first_byte: Duration,
    done: Duration,
}

/// Fetch `size` bytes, retrying on a fresh stream when a carrier dies underneath it.
async fn fetch(pool: &CarrierPool, size: u32) -> Result<Fetch> {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(120) {
        let Ok(mut stream) = pool.open_stream("127.0.0.1", ORIGIN_PORT).await else {
            continue;
        };
        if stream.send_data(&size.to_be_bytes()).await.is_err() {
            continue;
        }
        if let Some(first_byte) = receive(&mut stream, size, start).await {
            return Ok(Fetch {
                first_byte,
                done: start.elapsed(),
            });
        }
    }
    bail!("fetch of {size} bytes gave up after 120 s")
}

/// Download until cancelled, counting the bytes delivered.
async fn endless_download(pool: Arc<CarrierPool>, received: Arc<AtomicUsize>) -> Result<()> {
    loop {
        let mut stream = pool.open_stream("127.0.0.1", ORIGIN_PORT).await?;
        stream.send_data(&ENDLESS_BYTES.to_be_bytes()).await?;
        while let Some(StreamEvent::Data(data)) = stream.recv().await {
            received.fetch_add(data.len(), Ordering::Relaxed);
        }
    }
}

/// First-byte latencies of `count` small requests started 150 ms apart, sorted.
async fn trickle(pool: &Arc<CarrierPool>, count: usize) -> Result<Vec<Duration>> {
    let mut tasks = Vec::new();
    for _ in 0..count {
        let pool = pool.clone();
        tasks.push(tokio::spawn(async move { fetch(&pool, SMALL_BYTES).await }));
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    let mut latencies = Vec::with_capacity(count);
    for task in tasks {
        latencies.push(task.await??.first_byte);
    }
    latencies.sort_unstable();
    Ok(latencies)
}

async fn receive(stream: &mut MuxStream, size: u32, start: Instant) -> Option<Duration> {
    let mut first_byte = None;
    let mut received = 0;
    loop {
        match stream.recv().await? {
            StreamEvent::Data(data) => {
                first_byte.get_or_insert_with(|| start.elapsed());
                received += data.len();
            }
            StreamEvent::Fin if received == size as usize => return first_byte,
            _ => return None,
        }
    }
}

async fn client_side(
    tls: Arc<rustls::ClientConfig>,
    slots: usize,
    quic: Option<QuicSettings>,
    link: Arc<Link>,
    blackhole: bool,
) -> Result<serde_json::Value> {
    let expected = quic.as_ref().map_or(slots, |q| q.connections);
    let mut config = PoolConfig::default();
    config.relay_addr = format!("{RELAY_IP}:{RELAY_PORT}");
    config.num_carriers = slots;
    config.optimistic_open = true;
    config.priority_scheduling = true;
    config.blackhole_watchdog = true;
    let start = Instant::now();
    let pool = match quic {
        Some(settings) => CarrierPool::start_with_quic(config, tls, settings)?,
        None => CarrierPool::start(config, tls)?,
    };

    // Launch to first response, as a user opening one small page would see it.
    let first = fetch(&pool, SMALL_BYTES).await?;
    while pool.metrics().await.live_carriers < expected && start.elapsed().as_secs() < 15 {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;

    let ms = |d: Duration| (d.as_secs_f64() * 1000.0).round();
    let carrier_names = |m: skymux_core::PoolMetrics| -> Vec<String> {
        m.carriers
            .into_iter()
            .map(|c| c.congestion_control)
            .collect()
    };
    let mut report = serde_json::json!({
        "first_response_ms": ms(first.done),
        "carriers": carrier_names(pool.metrics().await),
    });

    let received = Arc::new(AtomicUsize::new(0));
    if blackhole {
        // Freeze the busiest flow silently, then load eight small objects.
        let bulk = tokio::spawn(endless_download(pool.clone(), received));
        tokio::time::sleep(Duration::from_secs(3)).await;
        link.blackhole_busiest_flow();
        let mut done = parallel(&pool, &[SMALL_BYTES; 8]).await?;
        done.sort_unstable();
        report["blackhole_small_p50_ms"] = ms(done[done.len() / 2]).into();
        report["blackhole_small_max_ms"] = ms(done[done.len() - 1]).into();
        bulk.abort();
        return Ok(report);
    }

    let sizes: Vec<u32> = (0..PAGE_OBJECTS)
        .map(|i| 5_000 + 2_000 * i as u32)
        .collect();
    let mut page = parallel(&pool, &sizes).await?;
    page.sort_unstable();
    report["page_p50_ms"] = ms(page[page.len() / 2]).into();
    report["page_done_ms"] = ms(page[page.len() - 1]).into();

    // One download on its own, including its ramp-up.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let first = tokio::spawn(endless_download(pool.clone(), received.clone()));
    tokio::time::sleep(BULK_WINDOW).await;
    let bits = received.load(Ordering::Relaxed) as f64 * 8.0;
    report["bulk_mbps"] = (bits / 1e6 / BULK_WINDOW.as_secs_f64()).into();

    // Small requests while two downloads fill the link, then after both are cancelled.
    let second = tokio::spawn(endless_download(pool.clone(), received));
    tokio::time::sleep(Duration::from_secs(3)).await;
    let busy = trickle(&pool, 10).await?;
    report["busy_small_p50_ms"] = ms(busy[busy.len() / 2]).into();
    report["busy_small_max_ms"] = ms(busy[busy.len() - 1]).into();
    first.abort();
    second.abort();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let after = trickle(&pool, 10).await?;
    report["after_cancel_p50_ms"] = ms(after[after.len() / 2]).into();
    report["after_cancel_max_ms"] = ms(after[after.len() - 1]).into();
    Ok(report)
}

async fn parallel(pool: &Arc<CarrierPool>, sizes: &[u32]) -> Result<Vec<Duration>> {
    let tasks: Vec<_> = sizes
        .iter()
        .map(|&size| {
            let pool = pool.clone();
            tokio::spawn(async move { fetch(&pool, size).await })
        })
        .collect();
    let mut done = Vec::with_capacity(tasks.len());
    for task in tasks {
        done.push(task.await??.done);
    }
    Ok(done)
}
