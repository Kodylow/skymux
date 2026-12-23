//! The few numbers that answer "what is this Wi-Fi like?".

use super::{round, Direction, PacketRun, PortCheck, WifiRecord};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Summary {
    /// Median round trip to a server on the ground.
    pub delay_ms: Option<f64>,
    /// Something on the way accepts connections itself, long before the server could have.
    pub handshakes_answered_early: bool,
    /// Packets lost on a quiet link, there and back together.
    pub loss_percent: Option<f64>,
    /// Where the true figure lies, with 95% confidence.
    pub loss_range_percent: Option<(f64, f64)>,
    /// The longest run of packets lost one after another, which spare repair data has to cover.
    pub most_lost_in_a_row: Option<usize>,
    /// Packets lost while downloading over eight connections.
    pub loss_busy_percent: Option<f64>,
    pub download_mbps: Option<f64>,
    pub download_one_connection_mbps: Option<f64>,
    pub upload_mbps: Option<f64>,
    pub udp_works: bool,
    pub quic_works: bool,
    pub ports_open: Vec<u16>,
    pub ports_blocked: Vec<u16>,
    pub idle_connections_dropped: bool,
}

impl Summary {
    pub(super) fn of(r: &WifiRecord) -> Self {
        let delay_ms = median(r.reply_ms.clone());
        let connects = r.ports.iter().filter_map(|p| p.connect_ms).collect();
        let quiet = shared_loss(&r.quiet);
        let speed = |direction, connections| {
            r.transfers
                .iter()
                .find(|t| t.direction == direction && t.connections == connections)
        };
        let ports = |open: bool| {
            r.ports
                .iter()
                .filter(|p| p.result != PortCheck::LookupFailed)
                .filter(|p| (p.result == PortCheck::Works) == open)
                .map(|p| p.port)
                .collect()
        };
        Self {
            delay_ms,
            handshakes_answered_early: matches!(
                (delay_ms, median(connects)),
                (Some(delay), Some(connect)) if delay > 100.0 && connect < delay / 2.0
            ),
            loss_percent: quiet.map(|(lost, sent)| percent(lost, sent)),
            loss_range_percent: quiet.map(|(lost, sent)| {
                let (low, high) = wilson(lost, sent, 1.96);
                (round(low * 100.0, 1), round(high * 100.0, 1))
            }),
            most_lost_in_a_row: most_lost_in_a_row(&r.quiet),
            loss_busy_percent: speed(Direction::Down, 8)
                .and_then(|t| shared_loss(&t.packets))
                .map(|(lost, sent)| percent(lost, sent)),
            download_mbps: speed(Direction::Down, 8).and_then(|t| t.mbps),
            download_one_connection_mbps: speed(Direction::Down, 1).and_then(|t| t.mbps),
            upload_mbps: speed(Direction::Up, 1).and_then(|t| t.mbps),
            udp_works: r.quic.iter().any(|q| q.works)
                || r.quiet
                    .iter()
                    .any(|run| run.kind == "udp" && run.answered()),
            quic_works: r.quic.iter().any(|q| q.works),
            ports_open: ports(true),
            ports_blocked: ports(false),
            idle_connections_dropped: r.held.iter().any(|h| !h.survived),
        }
    }
}

/// Every answering target but those far worse than the middle one. Loss on the plane's link hits
/// them all alike, while a server that limits how often it answers stands out. "Far" matters:
/// dropping targets for ordinary bad luck would make every link look too good.
fn trusted(runs: &[PacketRun]) -> Vec<&PacketRun> {
    const FAR: f64 = 3.0;
    let mut runs: Vec<_> = runs.iter().filter(|run| run.answered()).collect();
    let rate = |run: &PacketRun| run.lost() as f64 / run.rtt_ms.len() as f64;
    runs.sort_by(|a, b| rate(a).total_cmp(&rate(b)));
    if let Some(last) = runs.len().checked_sub(1) {
        let middle = runs[last / 2];
        let limit = wilson(middle.lost(), middle.rtt_ms.len(), FAR).1;
        runs.retain(|run| wilson(run.lost(), run.rtt_ms.len(), FAR).0 <= limit);
    }
    runs
}

/// Packets lost and sent, over the trusted targets.
fn shared_loss(runs: &[PacketRun]) -> Option<(usize, usize)> {
    trusted(runs)
        .iter()
        .map(|run| (run.lost(), run.rtt_ms.len()))
        .reduce(|sum, run| (sum.0 + run.0, sum.1 + run.1))
}

fn most_lost_in_a_row(runs: &[PacketRun]) -> Option<usize> {
    let gaps = |run: &&PacketRun| {
        let gaps = run.rtt_ms.split(Option::is_some).map(<[_]>::len);
        gaps.max().unwrap_or(0)
    };
    trusted(runs).iter().map(gaps).max()
}

/// The Wilson interval for a rate, `z` standard deviations wide. It stays sensible at no losses.
fn wilson(lost: usize, sent: usize, z: f64) -> (f64, f64) {
    let (n, p) = (sent as f64, lost as f64 / sent as f64);
    let centre = p + z * z / (2.0 * n);
    let spread = z * (p * (1.0 - p) / n + z * z / (4.0 * n * n)).sqrt();
    let scale = 1.0 + z * z / n;
    (
        ((centre - spread) / scale).max(0.0),
        ((centre + spread) / scale).min(1.0),
    )
}

fn percent(lost: usize, sent: usize) -> f64 {
    round(lost as f64 * 100.0 / sent as f64, 1)
}

fn median(mut values: Vec<f64>) -> Option<f64> {
    values.sort_by(f64::total_cmp);
    values.get(values.len() / 2).copied()
}
