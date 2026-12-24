#[path = "../lossy_link/link.rs"]
#[allow(dead_code)]
mod link;

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;
use clap::Parser;
use futures_util::future::BoxFuture;
use skymux_client::{ClientListenConfig, Engine, LearningConfig, Pace};
use skymux_core::{CarrierPool, PoolConfig, StreamEvent};
use skymux_net::{EgressPolicy, Signer};
use skymux_proto::learning::{Lesson, Note, Reach, Trial, LESSON_PURPOSE};
use skymux_proto::tuning::Changes;
use skymux_relay::{run_ws_relay, Admission, App, Guest, HttpRequest, HttpResponse, RelayConfig};
use skymux_service::learning::{Learning, Rules};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::watch;

use link::{Link, LinkProfile, Namespace, CLIENT_IP, RELAY_IP};

const RELAY_PORT: u16 = 8444;
const ORIGIN_PORT: u16 = 9000;
const OPERATOR_TOKEN: &str = "field-trial-operator-token-0123456789";

#[derive(Parser, Clone)]
struct Options {
    #[arg(long, default_value_t = 12)]
    phones: u64,
    #[arg(long, default_value_t = 300)]
    seconds: u64,
    /// Round trip in milliseconds
    #[arg(long, default_value_t = 600)]
    rtt: u64,
    /// Speeds that the phones take turns in having
    #[arg(long, default_value = "3,8,20", value_delimiter = ',')]
    mbps: Vec<f64>,
    /// Percent of packets lost
    #[arg(long, default_value_t = 0.5)]
    loss: f64,
    #[arg(long, default_value_t = 15)]
    turn: u64,
    /// Compare these settings instead of learning, as JSON
    #[arg(long, default_value = "{}")]
    old: String,
    #[arg(long)]
    new: Option<String>,
    /// People that a decision needs
    #[arg(long, default_value_t = 8)]
    people: usize,
    #[arg(long, default_value_t = 1)]
    seed: u64,
}

/// Lets every phone in by the name it gives, and passes on what they find out.
enum Teacher {
    Learning(Arc<Learning>),
    /// Always the same trial.
    Fixed {
        lesson: watch::Sender<Bytes>,
        gains: Mutex<Vec<f64>>,
    },
}

impl App for Teacher {
    fn respond<'a>(&'a self, _: &'a HttpRequest) -> BoxFuture<'a, Option<HttpResponse>> {
        Box::pin(async { None })
    }

    fn admit<'a>(&'a self, _: std::net::IpAddr, token: &'a str) -> BoxFuture<'a, Admission> {
        Box::pin(async move {
            Admission::Admitted(Guest {
                id: token.to_string(),
                ended: Box::pin(std::future::pending()),
            })
        })
    }

    fn lessons(&self) -> Option<watch::Receiver<Bytes>> {
        Some(match self {
            Self::Learning(learning) => learning.lessons(),
            Self::Fixed { lesson, .. } => lesson.subscribe(),
        })
    }

    fn learn(&self, person: &str, note: Note) {
        match self {
            Self::Learning(learning) => learning.learn(person, &note),
            Self::Fixed { gains, .. } => {
                if let Note::Trial(result) = note {
                    gains.lock().unwrap().push(result.gain);
                }
            }
        }
    }
}

fn unix_now() -> u64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    since.unwrap_or_default().as_secs()
}

fn fixed(old: Changes, new: Changes, reach: Reach) -> Teacher {
    let lesson = Lesson {
        number: 1,
        good_until: unix_now() + 24 * 60 * 60,
        best: Default::default(),
        trials: vec![Trial {
            id: 1,
            reach,
            old,
            new,
            share: 1.0,
        }],
    };
    let json = serde_json::to_vec(&lesson).expect("valid JSON");
    let signed = Signer::new(b"trial", LESSON_PURPOSE).sign(&json);
    Teacher::Fixed {
        lesson: watch::Sender::new(signed.into()),
        gains: Mutex::default(),
    }
}

pub fn main() -> Result<()> {
    let opts = Options::parse();
    skymux_net::install_crypto_provider();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let _entered = runtime.enter();
    let reach = Reach::of(Duration::from_millis(opts.rtt));
    let teacher = Arc::new(match &opts.new {
        Some(new) => fixed(
            serde_json::from_str(&opts.old)?,
            serde_json::from_str(new)?,
            reach,
        ),
        None => {
            let rules = Rules {
                people: opts.people,
                per_say: 2,
                between_results: Duration::ZERO,
                between_lessons: Duration::ZERO,
                first_comparisons: 20,
                first_share: 0.5,
                ..Rules::default()
            };
            Teacher::Learning(Learning::start(OPERATOR_TOKEN, None, rules))
        }
    });
    for phone in 0..opts.phones {
        let (opts, teacher) = (opts.clone(), teacher.clone());
        std::thread::spawn(move || {
            if let Err(error) = run_phone(phone, &opts, teacher) {
                eprintln!("phone {phone} stopped: {error:#}");
            }
        });
    }
    let start = Instant::now();
    let mut decisions = 0;
    while start.elapsed().as_secs() < opts.seconds {
        std::thread::sleep(Duration::from_secs(1));
        if let Teacher::Learning(learning) = &*teacher {
            let coach = learning.coach().unwrap_or_default();
            for event in coach.events().skip(decisions) {
                decisions += 1;
                let time = start.elapsed().as_secs();
                println!("{time:5} s {}", serde_json::to_string(event)?);
            }
        }
    }
    let pages = PAGES.load(Ordering::Relaxed);
    match &*teacher {
        Teacher::Learning(learning) => {
            println!("{}", learning.coach().unwrap_or_default().report());
        }
        Teacher::Fixed { gains, .. } => {
            let gains = gains.lock().unwrap();
            let n = gains.len() as f64;
            let mean = gains.iter().sum::<f64>() / n;
            let var = gains.iter().map(|g| (g - mean).powi(2)).sum::<f64>() / (n - 1.0);
            println!(
                "rtt {} loss {} new {}: gain {mean:+.3} +- {:.3}, sd {:.3}, {n} comparisons, {pages} pages",
                opts.rtt,
                opts.loss,
                opts.new.as_deref().unwrap_or_default(),
                1.96 * (var / n).sqrt(),
                var.sqrt(),
            );
        }
    }
    std::process::exit(0);
}

static PAGES: AtomicU32 = AtomicU32::new(0);

fn run_phone(phone: u64, opts: &Options, teacher: Arc<Teacher>) -> Result<()> {
    let (tun_tx, tun_rx) = mpsc::channel();
    let relay_tun = tun_tx.clone();
    std::thread::spawn(move || -> Result<()> {
        let ns = Namespace::enter(RELAY_IP, "bbr")?;
        relay_tun.send((true, ns.tun))?;
        ns.runtime.block_on(relay_side(teacher))
    });
    let (go_tx, go_rx) = mpsc::channel::<Arc<Link>>();
    let (turn, seed) = (opts.turn, opts.seed * 1000 + phone);
    let client = std::thread::spawn(move || -> Result<()> {
        let ns = Namespace::enter(CLIENT_IP, "bbr")?;
        tun_tx.send((false, ns.tun))?;
        let _link = go_rx.recv()?;
        ns.runtime.block_on(browse(phone, seed, turn))
    });
    let (first, second) = (tun_rx.recv()?, tun_rx.recv()?);
    let (relay_tun, client_tun) = if first.0 {
        (first.1, second.1)
    } else {
        (second.1, first.1)
    };
    let mbps = opts.mbps[phone as usize % opts.mbps.len()];
    let profile = LinkProfile {
        one_way: Duration::from_millis(opts.rtt / 2),
        down_mbps: mbps,
        up_mbps: (mbps / 4.0).max(1.0),
        loss: opts.loss / 100.0,
        seed,
    };
    go_tx.send(Link::start(client_tun, relay_tun, profile))?;
    client.join().ok().context("client panicked")?
}

async fn relay_side(teacher: Arc<Teacher>) -> Result<()> {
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
    run_ws_relay(config, OPERATOR_TOKEN.to_string(), teacher).await
}

/// Opens pages like a reader, sometimes beside a download.
async fn browse(phone: u64, seed: u64, turn: u64) -> Result<()> {
    let mut config = PoolConfig::default();
    config.relay_addr = format!("ws://{RELAY_IP}:{RELAY_PORT}/mux");
    config.num_carriers = 8;
    config.optimistic_open = true;
    config.priority_scheduling = true;
    config.blackhole_watchdog = true;
    config.auth_token = Some(format!("phone-{phone}"));
    config.allow_insecure_ws = true;
    let pool = CarrierPool::start_ws(config)?;
    let learning = LearningConfig {
        file: None,
        share: true,
        pace: Pace {
            settle: Duration::from_secs(3),
            turn: Duration::from_secs(turn),
            answers: 12,
            longest_turn: Duration::from_secs(120),
            rest: Duration::from_millis(500),
        },
    };
    let listen = ClientListenConfig {
        learning,
        ..ClientListenConfig::default()
    };
    let _engine = Engine::start(pool.clone(), listen).await?;
    let mut dice = Dice(seed);
    if phone.is_multiple_of(2) {
        let pool = pool.clone();
        let mut dice = Dice(seed ^ 0xabcdef);
        tokio::spawn(async move {
            loop {
                let _ = fetch(&pool, 1_000_000 + (dice.roll() * 9e6) as u32).await;
                tokio::time::sleep(Duration::from_secs_f64(dice.roll() * 10.0)).await;
            }
        });
    }
    loop {
        let _ = fetch(&pool, 20_000 + (dice.roll() * 60_000.0) as u32).await;
        let objects = 6 + (dice.roll() * 14.0) as usize;
        let mut parts = tokio::task::JoinSet::new();
        for _ in 0..objects {
            let pool = pool.clone();
            // Most are small, a few are large.
            let size = 2_000.0 * (dice.roll() * 5.0).exp();
            parts.spawn(async move { fetch(&pool, size as u32).await });
        }
        while parts.join_next().await.is_some() {}
        PAGES.fetch_add(1, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_secs_f64(0.5 + dice.roll() * 2.5)).await;
    }
}

async fn fetch(pool: &CarrierPool, size: u32) -> Result<()> {
    let mut stream = pool.open_stream("127.0.0.1", ORIGIN_PORT).await?;
    stream.send_data(&size.to_be_bytes()).await?;
    while let Some(StreamEvent::Data(_)) = stream.recv().await {}
    Ok(())
}

struct Dice(u64);

impl Dice {
    fn roll(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64
    }
}
