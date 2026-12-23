//! The same stack across a packet-level 600 ms link, compared with a direct connection.

use super::link::PacketProfile;
use super::load::{fetch_on, Route};
use super::stack::{Stack, CARRIERS, SITES};
use super::Report;
use anyhow::{anyhow, Context, Result};
use std::time::{Duration, Instant};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;
/// How long a user would wait before giving up; longer requests count as failed.
const PATIENCE: Duration = Duration::from_secs(40);

const CLEAN: PacketProfile = PacketProfile {
    name: "600 ms, 20/5 Mbps",
    rtt_ms: 600,
    down_mbps: 20.0,
    up_mbps: 5.0,
    loss: 0.0,
    per_flow_mbps: None,
};
const LOSSY: PacketProfile = PacketProfile {
    name: "600 ms, 20/5 Mbps, 1% loss",
    loss: 0.01,
    ..CLEAN
};
const VERY_LOSSY: PacketProfile = PacketProfile {
    name: "600 ms, 20/5 Mbps, 5% loss",
    loss: 0.05,
    ..CLEAN
};
/// The rate `eval-geo` uses.
const SLOW: PacketProfile = PacketProfile {
    name: "600 ms, 2.5/2.5 Mbps",
    down_mbps: 2.5,
    up_mbps: 2.5,
    ..CLEAN
};
/// Each connection is held to an eighth of the link: the case the eight carriers are meant for.
const THROTTLED: PacketProfile = PacketProfile {
    name: "600 ms, 20/5 Mbps, 2.5 Mbps per connection",
    per_flow_mbps: Some(2.5),
    ..CLEAN
};

type Scenario = fn(&mut Report, &Stack, PacketProfile) -> Result<()>;

/// Runs every scenario on a link of its own. They run at the same time because they spend nearly
/// all of it waiting for the simulated satellite.
pub fn run() -> Result<Report> {
    let jobs: [(PacketProfile, Scenario); 21] = [
        (CLEAN, visits),
        (CLEAN, page),
        (CLEAN, bulk),
        (CLEAN, beside_idle_connection),
        (CLEAN, under_load::<0>),
        (CLEAN, under_load::<1>),
        (CLEAN, under_load::<2>),
        (CLEAN, blackhole_before_requests),
        (CLEAN, blackhole_during_download),
        (LOSSY, false_alarms),
        (THROTTLED, throttled),
        (LOSSY, visits),
        (VERY_LOSSY, visits),
        (LOSSY, page),
        (LOSSY, bulk),
        (SLOW, visits),
        (SLOW, page),
        (SLOW, beside_idle_connection),
        (SLOW, under_load::<0>),
        (SLOW, under_load::<1>),
        (SLOW, under_load::<2>),
    ];
    let workers: Vec<_> = jobs
        .into_iter()
        .map(|(profile, scenario)| {
            std::thread::spawn(move || {
                let stack = Stack::satellite(profile)?;
                let mut r = Report::default();
                scenario(&mut r, &stack, profile)?;
                anyhow::Ok(r)
            })
        })
        .collect();
    let mut all = Report::default();
    for w in workers {
        let part = w
            .join()
            .map_err(|_| anyhow!("a satellite scenario panicked"))?;
        all.merge(part.context("satellite scenario")?);
    }
    Ok(all)
}

fn routes(stack: &Stack, tls: bool) -> [(&'static str, Route); 3] {
    [
        ("relay", stack.via_skymux(tls)),
        ("Direct Mode", stack.via_direct_mode(tls)),
        ("no SkyMux", stack.direct(tls)),
    ]
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

/// Fetch and record `metric`, or count a failure. A failure never vanishes from the report.
fn record(r: &mut Report, scenario: &str, metric: &str, value: Result<f64>) {
    r.add(scenario, "failed", f64::from(u8::from(value.is_err())));
    match value {
        Ok(v) => r.add(scenario, metric, v),
        Err(e) => eprintln!("{scenario}: {e:#}"),
    }
}

async fn patient<T>(fut: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(PATIENCE, fut)
        .await
        .map_err(|_| anyhow!("gave up after {PATIENCE:?}"))?
}

/// Open a new HTTPS connection to each of [`SITES`] sites, then a second one to the same site.
fn visits(r: &mut Report, stack: &Stack, p: PacketProfile) -> Result<()> {
    for (who, route) in routes(stack, true) {
        let tasks: Vec<_> = (0..SITES)
            .map(|site| {
                let route = stack.to_site(route.clone(), site);
                stack.spawn(async move {
                    // Spread out, so that visits do not compete for the link.
                    tokio::time::sleep(Duration::from_millis(250) * site as u32).await;
                    let first = patient(route.fetch(KIB)).await;
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    [first, patient(route.fetch(KIB)).await]
                })
            })
            .collect();
        for task in tasks {
            let got = stack.run(async move { Ok(task.await?) })?;
            for (kind, fetched) in ["first", "repeat"].into_iter().zip(got) {
                let name = format!("{}: {kind} HTTPS connection to a site, {who}", p.name);
                record(r, &name, "first byte ms", fetched.map(|f| ms(f.first_byte)));
            }
        }
    }
    Ok(())
}

fn page(r: &mut Report, stack: &Stack, p: PacketProfile) -> Result<()> {
    for (who, route) in routes(stack, true) {
        let name = format!("{}: page of 12 x 32 KiB, {who}", p.name);
        let got = stack.run(patient(async move {
            let start = Instant::now();
            let mut tasks = tokio::task::JoinSet::new();
            for _ in 0..12 {
                let route = route.clone();
                tasks.spawn(async move { route.fetch(32 * KIB).await });
            }
            while let Some(done) = tasks.join_next().await {
                done??;
            }
            Ok(ms(start.elapsed()))
        }));
        record(r, &name, "all loaded ms", got);
    }
    Ok(())
}

fn mbps(bytes: u64, took: Duration) -> f64 {
    bytes as f64 * 8.0 / 1e6 / took.as_secs_f64()
}

fn bulk(r: &mut Report, stack: &Stack, p: PacketProfile) -> Result<()> {
    const LEN: u64 = 16 * MIB;
    for (who, route) in routes(stack, false) {
        let name = format!("{}: 16 MiB download, {who}", p.name);
        let got = stack.run(patient(async move { route.fetch(LEN).await }));
        record(r, &name, "Mbps", got.map(|f| mbps(LEN, f.total)));
    }
    Ok(())
}

fn beside_idle_connection(r: &mut Report, stack: &Stack, p: PacketProfile) -> Result<()> {
    let len = (p.down_mbps * 125_000.0 * 6.0) as u64;
    let quiet = stack.via_skymux(false);
    let held = stack.run(async move {
        let mut s = quiet.connect().await?;
        fetch_on(&mut s, 1, Instant::now()).await?;
        Ok(s)
    })?;
    let route = stack.via_skymux(false);
    let got = stack.run(patient(async move { route.fetch(len).await }));
    record(
        r,
        &format!("{}: 6 s download beside 1 idle connection, relay", p.name),
        "Mbps",
        got.map(|f| mbps(len, f.total)),
    );
    drop(held);
    Ok(())
}

/// One route per link, so that no route inherits the queue another one built up.
fn under_load<const ROUTE: usize>(r: &mut Report, stack: &Stack, p: PacketProfile) -> Result<()> {
    let (who, route) = routes(stack, true)[ROUTE].clone();
    let (_, bulk) = routes(stack, false)[ROUTE].clone();
    let downloads: Vec<_> = (0..2)
        .map(|_| {
            let bulk = bulk.clone();
            stack.spawn(async move { bulk.fetch(1 << 40).await.map(drop) })
        })
        .collect();
    std::thread::sleep(Duration::from_secs(5));
    let name = format!("{}: new HTTPS connection during 2 downloads, {who}", p.name);
    for _ in 0..5 {
        let route = route.clone();
        let got = stack.run(patient(async move { route.fetch(KIB).await }));
        record(r, &name, "first byte ms", got.map(|f| ms(f.first_byte)));
    }
    for d in downloads {
        d.abort();
    }
    Ok(())
}

fn blackhole_before_requests(r: &mut Report, stack: &Stack, p: PacketProfile) -> Result<()> {
    let link = stack.link.as_ref().context("satellite stack has a link")?;
    let name = format!("{}: 8 requests right after 2 of 8 carriers freeze", p.name);
    link.blackhole_busiest(2);
    let frozen_at = Instant::now();
    let route = stack.via_skymux(true);
    let tasks: Vec<_> = (0..8)
        .map(|_| {
            let route = route.clone();
            stack.spawn(patient(async move { route.fetch(KIB).await }))
        })
        .collect();
    stack
        .wait_for(PATIENCE, |m| m.blackhole_evictions >= 2)
        .context("frozen carriers were never evicted")?;
    r.add(&name, "frozen carriers dropped ms", ms(frozen_at.elapsed()));
    stack.wait_for(PATIENCE, |m| m.live_carriers == CARRIERS)?;
    r.add(&name, "all carriers back ms", ms(frozen_at.elapsed()));
    for t in tasks {
        let got = stack.run(async move { t.await? });
        record(r, &name, "first byte ms", got.map(|f| ms(f.first_byte)));
    }
    Ok(())
}

fn blackhole_during_download(r: &mut Report, stack: &Stack, p: PacketProfile) -> Result<()> {
    let link = stack.link.as_ref().context("satellite stack has a link")?;
    let name = format!("{}: carrier freezes 3 s into a 16 MiB download", p.name);
    let route = stack.via_skymux(false);
    link.reset_flow_bytes();
    let download = stack.spawn(patient(async move { route.fetch(16 * MIB).await }));
    std::thread::sleep(Duration::from_secs(3));
    link.blackhole_busiest(1);
    let frozen_at = Instant::now();
    let got = stack.run(async move { Ok(download.await?) })?;
    r.add(&name, "download ended after ms", ms(frozen_at.elapsed()));
    r.add(&name, "download survived", f64::from(u8::from(got.is_ok())));
    if let Err(e) = got {
        let clean = e.to_string().contains("connection closed after");
        r.add(
            &name,
            "cut off without an error",
            f64::from(u8::from(clean)),
        );
    }
    Ok(())
}

fn throttled(r: &mut Report, stack: &Stack, p: PacketProfile) -> Result<()> {
    const TOTAL: u64 = 4 * MIB;
    for streams in [1, 8] {
        for (who, route) in routes(stack, false) {
            let name = format!("{}: 4 MiB in {streams} download(s), {who}", p.name);
            let got = stack.run(patient(async move {
                let start = Instant::now();
                let mut tasks = tokio::task::JoinSet::new();
                for _ in 0..streams {
                    let route = route.clone();
                    tasks.spawn(async move { route.fetch(TOTAL / streams).await });
                }
                while let Some(done) = tasks.join_next().await {
                    done??;
                }
                Ok(mbps(TOTAL, start.elapsed()))
            }));
            record(r, &name, "Mbps", got);
        }
    }
    Ok(())
}

/// Idle carriers on a link that loses packets but never freezes: every eviction is a mistake.
fn false_alarms(r: &mut Report, stack: &Stack, p: PacketProfile) -> Result<()> {
    const WATCH: Duration = Duration::from_secs(40);
    let before = stack.metrics().blackhole_evictions;
    std::thread::sleep(WATCH);
    let evicted = stack.metrics().blackhole_evictions - before;
    let name = format!("{}: 8 idle carriers", p.name);
    let per_minute = evicted as f64 * 60.0 / WATCH.as_secs_f64();
    r.add(&name, "healthy carriers evicted/minute", per_minute);
    Ok(())
}
