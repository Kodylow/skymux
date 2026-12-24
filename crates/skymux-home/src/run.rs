//! The loop that measures and adjusts, until told to stop.

use crate::args::Options;
use crate::control::{Control, Count, Limits};
use crate::delay::{Added, Delay, Time};
use crate::network;
use crate::ping::Pinger;
use crate::service::need_root;
use crate::shaper::Shaper;
use crate::state::{unix_time, State};
use anyhow::{Context, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const TICK: Time = 0.1;
/// Seconds between pings while something is being sent, and otherwise. Watching a busy line costs
/// about 10 kbps each way, and a quiet one next to nothing.
const PING_BUSY: Time = 0.05;
const PING_QUIET: Time = 1.0;
/// Bytes per second above which the line is watched closely, and for how long after.
const ACTIVE: f64 = 20_000.0;
const STAYS_ACTIVE: Time = 5.0;
const SAVE_EVERY: Time = 2.0;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

pub fn run(options: &Options) -> Result<()> {
    need_root()?;
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: the handler only stores a flag.
        unsafe {
            libc::signal(
                signal,
                stop as extern "C" fn(libc::c_int) as libc::sighandler_t,
            )
        };
    }
    let interface = match &options.interface {
        Some(name) => name.clone(),
        None => network::internet_interface()?,
    };
    let mut last = network::traffic(&interface)?;
    let pinger = Arc::new(Pinger::new(&interface, &options.ping).context("can't send pings")?);
    let answers = pinger.listen();
    let mut shaper = Shaper::install(&interface)?;
    let mut state = State {
        started_at: unix_time(),
        router: network::is_router(),
        interface: interface.clone(),
        ..State::default()
    };

    let started = Instant::now();
    let now = || started.elapsed().as_secs_f64();
    let mut delay = Delay::new(pinger.servers());
    let mut control = Control::default();
    let mut limits = Limits::default();
    let (mut next_ping, mut next_tick, mut next_save) = (0.0, 0.0, 0.0);
    let (mut last_at, mut active_until) = (0.0, STAYS_ACTIVE);
    let mut seq = 0u16;
    while !STOP.load(Ordering::Relaxed) {
        if now() >= next_ping {
            let server = usize::from(seq) % pinger.servers();
            delay.sent(server, seq, now());
            pinger.send(server, seq);
            seq = seq.wrapping_add(1);
            let busy = now() < active_until;
            next_ping = now() + if busy { PING_BUSY } else { PING_QUIET };
        }
        let at = now();
        if at < next_tick {
            let wait = next_tick.min(next_ping) - at;
            std::thread::sleep(Duration::from_secs_f64(wait.max(0.0)));
            continue;
        }
        next_tick = at + TICK;
        for a in answers.try_iter() {
            let at = a.at.duration_since(started).as_secs_f64();
            delay.answered(a.server, a.seq, at, a.stamps);
        }

        let traffic = network::traffic(&interface)?;
        let rate = |from: Count, to: Count| {
            to.bytes.saturating_sub(from.bytes) as f64 / (at - last_at).max(TICK / 2.0)
        };
        if rate(last.down, traffic.down).max(rate(last.up, traffic.up)) > ACTIVE {
            if at > active_until {
                next_ping = at;
            }
            active_until = at + STAYS_ACTIVE;
        }
        (last, last_at) = (traffic, at);

        let added = delay.added(at);
        let new = control.tick(at, traffic, added, delay.base().unwrap_or(0.05));
        shaper.apply(new)?;
        if options.log && new != limits {
            println!("{}", log_line(at, new, added));
        }
        limits = new;

        state.added_ms = added.map(|a| (a.total * 1000.0).round());
        if limits == Limits::default() {
            let seen = [state.added_ms, state.worst_before_ms];
            state.worst_before_ms = seen.into_iter().flatten().max_by(f64::total_cmp);
        }
        if at >= next_save {
            next_save = at + SAVE_EVERY;
            state.set_limits(limits);
            state.save();
        }
    }
    State::clear();
    Ok(())
}

fn log_line(at: Time, limits: Limits, added: Option<Added>) -> String {
    let mbps = |rate: Option<f64>| rate.map_or("-".into(), |r| format!("{:.2}", r * 8.0 / 1e6));
    let ms = |s: f64| (s * 1000.0).round();
    let queue = match added {
        None => "unknown".to_string(),
        Some(Added { total, split: None }) => format!("{} ms", ms(total)),
        Some(Added {
            total,
            split: Some((down, up)),
        }) => format!("{} ms (down {}, up {})", ms(total), ms(down), ms(up)),
    };
    format!(
        "{at:.1} s  down {} up {} Mbps  waiting {queue}",
        mbps(limits.down),
        mbps(limits.up)
    )
}
