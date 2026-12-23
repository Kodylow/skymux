//! Time from a browser opening a connection to the first byte of the reply, over a
//! simulated 600 ms link, at the moments when carriers are not already up.
//!
//! `cargo run --release -p skymux-eval --example page_open`
//!
//! Each trial drives the real SOCKS5 proxy, pool and mTLS relay. Like a browser, it
//! opens a new connection when one closes before replying, and counts those failures.
//! It also moves a file each way while a handoff freezes every connection.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{ensure, Result};
use skymux_client::{run_client_listeners, ClientListenConfig};
use skymux_core::{CarrierPool, PoolConfig};
use skymux_eval::geo_sim::{GeoLinkSimulator, LinkProfile};
use skymux_eval::{free_port, wait_port, TempDir};
use skymux_net::{
    build_client_tls_config, build_server_tls_config, generate_mtls_pki, EgressPolicy,
};
use skymux_relay::{run_relay, RelayConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;

const TRIALS: u64 = 5;
const HANDOFFS: usize = 6;
const HANDOFF_SPACING: Duration = Duration::from_secs(8);
const OUTAGE: Duration = Duration::from_secs(25);
const GIVE_UP: Duration = Duration::from_secs(60);
const FILE: usize = 4 << 20;

struct Open {
    ms: f64,
    failed_connections: usize,
}

struct Bench {
    relay_port: u16,
    sim_port: u16,
    socks_port: u16,
    origin_port: u16,
    seed: u64,
    sim: Option<GeoLinkSimulator>,
}

impl Bench {
    async fn start(pki: &Path, seed: u64) -> Result<Self> {
        let origin = TcpListener::bind("127.0.0.1:0").await?;
        let origin_port = origin.local_addr()?.port();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = origin.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 64 * 1024];
                    let mut kind = 0;
                    let mut received = 0;
                    while let Ok(n @ 1..) = s.read(&mut buf).await {
                        received += n;
                        kind = if received == n { buf[0] } else { kind };
                        if kind == b'D' {
                            let _ = s.write_all(&vec![0; FILE]).await;
                            break;
                        }
                        if kind == b'U' && received < FILE {
                            continue;
                        }
                        if s.write_all(b"reply").await.is_err() {
                            break;
                        }
                    }
                });
            }
        });

        let relay_port = free_port()?;
        let server_tls = build_server_tls_config(
            &pki.join("ca.crt"),
            &pki.join("relay.crt"),
            &pki.join("relay.key"),
        )?;
        tokio::spawn(run_relay(
            RelayConfig {
                listen_addr: format!("127.0.0.1:{relay_port}"),
                egress_policy: EgressPolicy {
                    allow_loopback: true,
                    allow_private: false,
                    allowed_ports: None,
                },
                ..RelayConfig::default()
            },
            server_tls,
        ));
        ensure!(
            wait_port(relay_port, Duration::from_secs(5)).await,
            "relay did not start"
        );

        let mut bench = Self {
            relay_port,
            sim_port: 0,
            socks_port: free_port()?,
            origin_port,
            seed,
            sim: None,
        };
        bench.link_up().await?;
        let pool = CarrierPool::start(
            PoolConfig {
                relay_addr: format!("127.0.0.1:{}", bench.sim_port),
                num_carriers: 8,
                optimistic_open: true,
                priority_scheduling: true,
                blackhole_watchdog: true,
                server_name: "localhost".to_string(),
                mss: Some(1280),
                auth_token: None,
                allow_insecure_ws: false,
                relay_spki_pin_sha256: None,
            },
            build_client_tls_config(
                &pki.join("ca.crt"),
                &pki.join("client.crt"),
                &pki.join("client.key"),
            )?,
        )?;
        let listen = ClientListenConfig {
            socks_listen: format!("127.0.0.1:{}", bench.socks_port),
            http_listen: "127.0.0.1:0".to_string(),
            accel_listen: None,
            control_listen: None,
            ..ClientListenConfig::default()
        };
        tokio::spawn(run_client_listeners(pool, listen));
        ensure!(
            wait_port(bench.socks_port, Duration::from_secs(5)).await,
            "proxy did not start"
        );
        Ok(bench)
    }

    async fn link_up(&mut self) -> Result<()> {
        let profile = LinkProfile {
            seed: self.seed,
            ..LinkProfile::default()
        };
        let sim = GeoLinkSimulator::start(
            "127.0.0.1",
            self.sim_port,
            "127.0.0.1",
            self.relay_port,
            profile,
        )
        .await?;
        self.sim_port = sim.port();
        self.sim = Some(sim);
        Ok(())
    }

    /// Silently freeze every open connection, as a satellite handoff does. New ones work.
    async fn handoff(&self) {
        if let Some(sim) = &self.sim {
            while sim.blackhole_busiest(0).await {}
        }
    }

    async fn link_down(&mut self) {
        self.handoff().await;
        if let Some(sim) = self.sim.take() {
            sim.stop();
        }
    }

    async fn open_page(&self) -> Result<Open> {
        let t0 = Instant::now();
        let mut failed_connections = 0;
        loop {
            let left = GIVE_UP.saturating_sub(t0.elapsed());
            if let Ok(Ok(())) = tokio::time::timeout(left, self.connect_once()).await {
                return Ok(Open {
                    ms: t0.elapsed().as_secs_f64() * 1000.0,
                    failed_connections,
                });
            }
            ensure!(t0.elapsed() < GIVE_UP, "page never opened");
            failed_connections += 1;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Move a file with a handoff halfway, and return how long it took if it arrived whole.
    async fn transfer(&self, kind: u8) -> Result<Option<f64>> {
        let mut s = self.connect().await?;
        let t0 = Instant::now();
        let moving = async {
            if kind == b'U' {
                s.write_all(&vec![kind; FILE]).await?;
                s.read_exact(&mut [0u8; 5]).await?;
                return Ok(());
            }
            s.write_all(&[kind]).await?;
            s.read_exact(&mut vec![0; FILE]).await?;
            Ok::<(), std::io::Error>(())
        };
        let cut = async {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            self.handoff().await;
        };
        let (moved, ()) = tokio::join!(tokio::time::timeout(GIVE_UP, moving), cut);
        let whole = matches!(moved, Ok(Ok(())));
        Ok(whole.then(|| t0.elapsed().as_secs_f64()))
    }

    async fn connect_once(&self) -> Result<()> {
        let mut s = self.connect().await?;
        // The proxy only looks at the record header, so an otherwise empty hello will do.
        let mut hello = vec![0x16, 3, 1, 1, 0, 1];
        hello.resize(5 + 256, 0);
        s.write_all(&hello).await?;
        s.read_exact(&mut [0u8; 5]).await?;
        Ok(())
    }

    async fn connect(&self) -> Result<TcpStream> {
        let mut s = TcpStream::connect(("127.0.0.1", self.socks_port)).await?;
        s.write_all(&[5, 1, 0]).await?;
        s.read_exact(&mut [0u8; 2]).await?;
        let mut req = vec![5, 1, 0, 1, 127, 0, 0, 1];
        req.extend(self.origin_port.to_be_bytes());
        s.write_all(&req).await?;
        let mut resp = [0u8; 10];
        s.read_exact(&mut resp).await?;
        ensure!(resp[1] == 0, "proxy refused");
        Ok(s)
    }
}

async fn startup_and_handoffs(pki: &Path, seed: u64) -> Result<Vec<(String, Open)>> {
    let bench = Bench::start(pki, seed).await?;
    let mut out = vec![("app just started".to_string(), bench.open_page().await?)];
    tokio::time::sleep(Duration::from_secs(5)).await;
    out.push(("connected".to_string(), bench.open_page().await?));
    for nth in 1..=HANDOFFS {
        // Vary where in the heartbeat cycle the handoff lands.
        tokio::time::sleep(HANDOFF_SPACING + Duration::from_millis(150 * seed)).await;
        bench.handoff().await;
        out.push((format!("handoff {nth}"), bench.open_page().await?));
    }
    Ok(out)
}

async fn outage(pki: &Path, seed: u64) -> Result<Vec<(String, Open)>> {
    let mut bench = Bench::start(pki, seed).await?;
    tokio::time::sleep(Duration::from_secs(5)).await;
    bench.link_down().await;
    tokio::time::sleep(OUTAGE + Duration::from_millis(700 * seed)).await;
    bench.link_up().await?;
    let label = format!("link back after {} s", OUTAGE.as_secs());
    Ok(vec![(label, bench.open_page().await?)])
}

async fn transfers(pki: &Path, seed: u64) -> Result<Vec<(&'static str, Option<f64>)>> {
    let bench = Bench::start(pki, seed).await?;
    tokio::time::sleep(Duration::from_secs(5)).await;
    let download = bench.transfer(b'D').await?;
    tokio::time::sleep(HANDOFF_SPACING).await;
    let upload = bench.transfer(b'U').await?;
    Ok(vec![("download", download), ("upload", upload)])
}

#[tokio::main]
async fn main() -> Result<()> {
    let td = TempDir::new("skymux-page-open-", None)?;
    let pki = td.path().to_path_buf();
    generate_mtls_pki(&pki, &["127.0.0.1".to_string(), "localhost".to_string()])?;

    let mut trials = JoinSet::new();
    for seed in 1..=TRIALS {
        let p = pki.clone();
        trials.spawn(async move { startup_and_handoffs(&p, seed).await });
        let p = pki.clone();
        trials.spawn(async move { outage(&p, seed).await });
    }
    let mut moving = JoinSet::new();
    for seed in 1..=TRIALS {
        let p = pki.clone();
        moving.spawn(async move { transfers(&p, seed).await });
    }
    let mut results: Vec<(String, Vec<Open>)> = Vec::new();
    while let Some(trial) = trials.join_next().await {
        for (label, open) in trial?? {
            match results.iter_mut().find(|(l, _)| *l == label) {
                Some((_, opens)) => opens.push(open),
                None => results.push((label, vec![open])),
            }
        }
    }

    println!("first byte of a new page, 600 ms RTT, {TRIALS} trials");
    println!(
        "{:<24}{:>10}{:>10}{:>20}",
        "page opened when", "median ms", "worst ms", "failed connections"
    );
    for (label, mut opens) in results {
        opens.sort_by(|a, b| a.ms.total_cmp(&b.ms));
        println!(
            "{label:<24}{:>10.0}{:>10.0}{:>20}",
            opens[opens.len() / 2].ms,
            opens[opens.len() - 1].ms,
            opens.iter().map(|o| o.failed_connections).sum::<usize>()
        );
    }

    let mut moved: Vec<(&str, Option<f64>)> = Vec::new();
    while let Some(trial) = moving.join_next().await {
        moved.extend(trial??);
    }
    println!("\n{} MiB file with a handoff on the way", FILE >> 20);
    println!("{:<24}{:>10}{:>10}", "", "median s", "cut off");
    for kind in ["download", "upload"] {
        let all = moved.iter().filter(|(k, _)| *k == kind);
        let mut whole: Vec<f64> = all.clone().filter_map(|(_, secs)| *secs).collect();
        whole.sort_by(f64::total_cmp);
        let median = whole.get(whole.len() / 2).copied().unwrap_or(f64::NAN);
        let cut_off = format!("{} of {TRIALS}", all.count() - whole.len());
        println!("{kind:<24}{median:>10.1}{cut_off:>10}");
    }
    Ok(())
}
