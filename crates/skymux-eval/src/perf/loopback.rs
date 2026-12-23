//! What SkyMux itself costs: every hop on loopback.

use super::account::{Side, Usage};
use super::load::{fetch_on, Route};
use super::stack::{Stack, Transport};
use super::Report;
use anyhow::Result;
use std::time::{Duration, Instant};

const MIB: u64 = 1024 * 1024;

#[derive(Clone, Copy)]
enum Direction {
    Down,
    Up,
}

pub fn run() -> Result<Report> {
    let mut r = Report::default();
    let stack = Stack::loopback(Transport::Mtls)?;

    let direct = stack.direct(false);
    let (rate, _) = move_bytes(&stack, &direct, Direction::Down, 1, 512 * MIB)?;
    r.add("loopback without SkyMux, 1 download", "MB/s", rate);

    let route = stack.via_skymux(false);
    // One discarded transfer, so that buffers and socket windows are warm.
    move_bytes(&stack, &route, Direction::Down, 1, 32 * MIB)?;
    for (name, dir, streams) in [
        ("1 download", Direction::Down, 1),
        ("8 downloads", Direction::Down, 8),
        ("1 upload", Direction::Up, 1),
        ("8 uploads", Direction::Up, 8),
    ] {
        transfer(&mut r, &stack, name, dir, streams, 256 * MIB);
    }

    // One quiet connection, such as an idle WebSocket or a keep-alive HTTP connection.
    let quiet = stack.via_skymux(false);
    let held = stack.run(async move {
        let mut s = quiet.connect().await?;
        fetch_on(&mut s, 1, Instant::now()).await?;
        Ok(s)
    })?;
    transfer(
        &mut r,
        &stack,
        "1 download beside 1 idle connection",
        Direction::Down,
        1,
        16 * MIB,
    );
    drop(held);
    std::thread::sleep(Duration::from_millis(200));

    opens(&mut r, &stack)?;
    drop(stack);

    let ws = Stack::loopback(Transport::PlainWs)?;
    move_bytes(&ws, &ws.via_skymux(false), Direction::Down, 1, 32 * MIB)?;
    transfer(
        &mut r,
        &ws,
        "WebSocket (no TLS), 1 download",
        Direction::Down,
        1,
        256 * MIB,
    );
    Ok(r)
}

/// Move `total` bytes split over `streams` connections; returns MB/s and the elapsed time.
fn move_bytes(
    stack: &Stack,
    route: &Route,
    dir: Direction,
    streams: u64,
    total: u64,
) -> Result<(f64, Duration)> {
    let route = route.clone();
    let took = stack.run(async move {
        let start = Instant::now();
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..streams {
            let route = route.clone();
            tasks.spawn(async move {
                match dir {
                    Direction::Down => route.fetch(total / streams).await.map(drop),
                    Direction::Up => route.upload(total / streams).await,
                }
            });
        }
        while let Some(done) = tasks.join_next().await {
            done??;
        }
        Ok(start.elapsed())
    })?;
    Ok((total as f64 / 1e6 / took.as_secs_f64(), took))
}

fn transfer(r: &mut Report, stack: &Stack, name: &str, dir: Direction, streams: u64, total: u64) {
    let before = [Side::Relay, Side::Client].map(|s| (s, Usage::now(s)));
    let (rate, _) = match move_bytes(stack, &stack.via_skymux(false), dir, streams, total) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{name}: {e:#}");
            r.add(name, "failed runs", 1.0);
            // Give evicted carriers time to reconnect before the next scenario.
            std::thread::sleep(Duration::from_secs(2));
            return;
        }
    };
    r.add(name, "MB/s", rate);
    for (side, start) in before {
        let used = Usage::now(side).since(start);
        let who = if side == Side::Relay {
            "relay"
        } else {
            "client"
        };
        if let Some(cpu) = used.cpu_ns {
            r.add(
                name,
                &format!("{who} CPU ns/byte"),
                cpu as f64 / total as f64,
            );
        }
        let mib = total as f64 / MIB as f64;
        r.add(
            name,
            &format!("{who} allocations/MiB"),
            used.allocs as f64 / mib,
        );
        r.add(
            name,
            &format!("{who} bytes allocated/byte"),
            used.alloc_bytes as f64 / total as f64,
        );
    }
}

fn opens(r: &mut Report, stack: &Stack) -> Result<()> {
    const COUNT: u32 = 200;
    for (name, route) in [
        ("open + 1 byte, plain", stack.via_skymux(false)),
        ("open + 1 byte, TLS", stack.via_skymux(true)),
        ("open + 1 byte, TLS without SkyMux", stack.direct(true)),
    ] {
        let start = Usage::now(Side::Client);
        let mut us = stack.run(async move {
            let mut us = Vec::new();
            for _ in 0..COUNT {
                us.push(route.fetch(1).await?.first_byte.as_secs_f64() * 1e6);
            }
            Ok(us)
        })?;
        us.sort_by(f64::total_cmp);
        r.add(name, "p50 µs", us[us.len() / 2]);
        r.add(name, "p95 µs", us[us.len() * 95 / 100]);
        let allocs = Usage::now(Side::Client).since(start).allocs;
        if allocs > u64::from(COUNT) {
            r.add(
                name,
                "client allocations/open",
                allocs as f64 / f64::from(COUNT),
            );
        }
    }

    let route = stack.via_skymux(false);
    let rate = stack.run(async move {
        const WORKERS: u32 = 32;
        const EACH: u32 = 60;
        let start = Instant::now();
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..WORKERS {
            let route = route.clone();
            tasks.spawn(async move {
                for _ in 0..EACH {
                    route.fetch(1).await?;
                }
                anyhow::Ok(())
            });
        }
        while let Some(done) = tasks.join_next().await {
            done??;
        }
        Ok(f64::from(WORKERS * EACH) / start.elapsed().as_secs_f64())
    })?;
    r.add("open + 1 byte, 32 at a time", "opens/s", rate);
    Ok(())
}
