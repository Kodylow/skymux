//! Records what a Wi-Fi link is really like: delay, packet loss, speed, which ports and protocols
//! get through. Needs no relay and no running engine, and sends its traffic straight to the
//! internet. The record stays on the device; see [`store`].

mod packets;
mod ports;
mod speed;
pub mod store;
mod summary;
mod targets;

pub use packets::PacketRun;
pub use ports::{PortCheck, PortResult};
pub use speed::{Direction, Transfer};
pub use summary::Summary;
pub use targets::{PacketTarget, Plan, PortTarget, Targets};

use serde::{Deserialize, Serialize};
use speed::{Connection, TransferSpec};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::task::JoinSet;

/// The most data a recording with the default [`Plan`] uses, for telling people beforehand.
pub const MAX_DATA_MB: u32 = 35;

const SCHEMA: &str = "skymux-wifi-record-v1";

/// What the recorder is doing, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(i32)]
pub enum Step {
    Connecting = 1,
    Ports = 2,
    Packets = 3,
    Download = 4,
    DownloadMany = 5,
    Upload = 6,
}

impl Step {
    pub const COUNT: i32 = Step::Upload as i32;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordError {
    /// The network answers with its own page until someone signs in.
    SignInNeeded,
    Offline,
}

impl std::fmt::Display for RecordError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::SignInNeeded => {
                "this Wi-Fi wants you to sign in first. Open its page in a browser, then try again"
            }
            Self::Offline => "nothing on the internet answered. Check the Wi-Fi, then try again",
        })
    }
}

impl std::error::Error for RecordError {}

/// One recording. It holds no addresses and no network name.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WifiRecord {
    pub schema: String,
    /// Seconds since 1970.
    pub recorded_at: u64,
    pub skymux_version: String,
    pub platform: String,
    /// What the caller knows about the flight, such as the airline or a note.
    pub context: serde_json::Value,
    pub seconds: f64,
    pub summary: Summary,
    /// Round trips of small encrypted requests on an open connection. Equipment on the plane can
    /// answer a handshake itself, but not these.
    pub reply_ms: Vec<f64>,
    pub ports: Vec<PortResult>,
    /// QUIC on UDP port 443, by host.
    pub quic: Vec<UdpCheck>,
    /// Time between two packets to one target.
    pub packet_interval_ms: f64,
    /// Small packets sent while nothing else was going on.
    pub quiet: Vec<PacketRun>,
    pub transfers: Vec<Transfer>,
    /// Connections opened at the start and left idle until the end.
    pub held: Vec<HeldConnection>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UdpCheck {
    pub host: String,
    pub port: u16,
    pub works: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeldConnection {
    pub port: u16,
    pub idle_seconds: f64,
    pub survived: bool,
}

/// Measure the network this device is on now. Takes about a minute with the default [`Plan`].
/// Dropping the future stops everything it started.
pub async fn record(
    targets: &Targets,
    plan: &Plan,
    context: serde_json::Value,
    on_step: impl Fn(Step),
) -> Result<WifiRecord, RecordError> {
    let started = Instant::now();
    let recorded_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());

    on_step(Step::Connecting);
    let (portal, main, held) = tokio::join!(
        ports::check_portal(targets, plan.timeout),
        Connection::open(targets, targets.speed_port, plan.timeout),
        open_held(targets, plan),
    );
    if portal == Some(false) {
        return Err(RecordError::SignInNeeded);
    }
    if portal.is_none() && main.is_err() {
        return Err(RecordError::Offline);
    }

    on_step(Step::Ports);
    let (ports, quic) = tokio::join!(
        in_order(targets.ports.iter().map(|t| ports::check(
            t.clone(),
            targets.tls.clone(),
            plan.timeout
        ))),
        in_order(
            targets
                .quic
                .iter()
                .map(|t| packets::check_quic(t.clone(), plan.timeout))
        ),
    );

    on_step(Step::Packets);
    let (quiet, reply_ms) = tokio::join!(
        packets::count(targets, plan, plan.quiet_packets, Arc::default()),
        time_replies(main.ok(), plan),
    );

    let mut transfers = Vec::new();
    for (step, spec) in [
        (
            Step::Download,
            TransferSpec {
                direction: Direction::Down,
                connections: 1,
                max_bytes: plan.download_bytes,
            },
        ),
        (
            Step::DownloadMany,
            TransferSpec {
                direction: Direction::Down,
                connections: 8,
                max_bytes: plan.download_many_bytes,
            },
        ),
        (
            Step::Upload,
            TransferSpec {
                direction: Direction::Up,
                connections: 1,
                max_bytes: plan.upload_bytes,
            },
        ),
    ] {
        on_step(step);
        let stop = Arc::new(AtomicBool::new(false));
        let (mut transfer, packets) = tokio::join!(
            async {
                let transfer = speed::transfer(targets, plan, spec).await;
                stop.store(true, Ordering::Relaxed);
                transfer
            },
            packets::count(targets, plan, u32::MAX, stop.clone()),
        );
        transfer.packets = packets;
        transfers.push(transfer);
    }

    let held = in_order(held.into_iter().map(|h| h.check(plan.timeout))).await;
    let mut record = WifiRecord {
        schema: SCHEMA.to_string(),
        recorded_at,
        skymux_version: env!("CARGO_PKG_VERSION").to_string(),
        platform: std::env::consts::OS.to_string(),
        context,
        seconds: round(started.elapsed().as_secs_f64(), 1),
        summary: Summary::default(),
        reply_ms,
        ports,
        quic,
        packet_interval_ms: millis(plan.packet_interval),
        quiet,
        transfers,
        held,
    };
    record.summary = Summary::of(&record);
    Ok(record)
}

/// An idle connection, and since when.
struct Held(Connection, u16, Instant);

impl Held {
    async fn check(mut self, timeout: Duration) -> HeldConnection {
        let idle_seconds = round(self.2.elapsed().as_secs_f64(), 1);
        HeldConnection {
            port: self.1,
            idle_seconds,
            survived: self.0.reply(timeout).await.is_ok(),
        }
    }
}

async fn open_held(targets: &Targets, plan: &Plan) -> Vec<Held> {
    let opening = targets.held_ports.iter().map(|&port| {
        let (targets, timeout) = (targets.clone(), plan.timeout);
        async move {
            let mut conn = Connection::open(&targets, port, timeout).await.ok()?;
            conn.reply(timeout).await.ok()?;
            Some(Held(conn, port, Instant::now()))
        }
    });
    in_order(opening).await.into_iter().flatten().collect()
}

async fn time_replies(conn: Option<Connection>, plan: &Plan) -> Vec<f64> {
    let Some(mut conn) = conn else {
        return Vec::new();
    };
    let mut times = Vec::new();
    for _ in 0..plan.replies {
        match conn.reply(plan.timeout).await {
            Ok(took) => times.push(millis(took)),
            Err(_) => break,
        }
    }
    times
}

/// Run `work` side by side and return the results in the order given. Stops it all when dropped.
async fn in_order<T: Send + 'static>(
    work: impl IntoIterator<Item = impl Future<Output = T> + Send + 'static>,
) -> Vec<T> {
    let mut tasks = JoinSet::new();
    for (i, job) in work.into_iter().enumerate() {
        tasks.spawn(async move { (i, job.await) });
    }
    let mut done = Vec::new();
    while let Some(result) = tasks.join_next().await {
        done.extend(result);
    }
    done.sort_by_key(|(i, _)| *i);
    done.into_iter().map(|(_, value)| value).collect()
}

fn millis(d: Duration) -> f64 {
    round(d.as_secs_f64() * 1000.0, 1)
}

fn round(value: f64, digits: i32) -> f64 {
    let scale = 10f64.powi(digits);
    (value * scale).round() / scale
}
