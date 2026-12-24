//! Fills the link for a moment, to see how fast it is and what that does to everything else.

use super::evidence::{Load, Span};
use crate::recorder::measure::{in_order, millis};
use crate::recorder::speed::Connection;
use crate::recorder::{Direction, Targets};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const SAMPLE: Duration = Duration::from_millis(50);

/// Open connections, ready to use. Opening them is not part of any measurement.
pub(super) async fn connect(
    targets: &Targets,
    addr: Option<SocketAddr>,
    count: usize,
    timeout: Duration,
) -> (Vec<Connection>, usize) {
    let Some(addr) = addr else {
        return (Vec::new(), count);
    };
    let opening = (0..count).map(|_| {
        let targets = targets.clone();
        async move { tokio::time::timeout(timeout, Connection::open_at(&targets, addr)).await }
    });
    let opened = in_order(opening).await;
    let open: Vec<_> = opened.into_iter().flatten().flatten().collect();
    let failed = count - open.len();
    (open, failed)
}

/// Move up to `max_bytes` over `connections` together, for at most `time`.
pub(super) async fn run(
    connections: Vec<Connection>,
    direction: Direction,
    max_bytes: u64,
    time: Duration,
    epoch: Instant,
) -> Load {
    let from = millis(epoch.elapsed());
    let started = Instant::now();
    let total = Arc::new(AtomicU64::new(0));
    // Each upload counts its own acknowledged bytes.
    let own: Vec<_> = connections.iter().map(|_| Arc::default()).collect();
    let counters: Vec<Arc<AtomicU64>> = match direction {
        Direction::Down => vec![total.clone()],
        Direction::Up => own.clone(),
    };
    let moving = in_order(connections.into_iter().zip(own).map(|(mut conn, own)| {
        let total = total.clone();
        async move {
            match direction {
                Direction::Down => {
                    conn.download(max_bytes, &total, &AtomicU64::new(0), started)
                        .await
                }
                Direction::Up => conn.upload(max_bytes, &own).await,
            }
        }
    }));
    let mut progress = Vec::new();
    let mut note = || {
        let moved: u64 = counters.iter().map(|c| c.load(Ordering::Relaxed)).sum();
        progress.push((millis(epoch.elapsed()), moved));
        moved
    };
    let mut sample = tokio::time::interval(SAMPLE);
    let end = tokio::time::sleep(time);
    tokio::pin!(moving, end);
    let mut failed_connections = 0;
    loop {
        tokio::select! {
            done = &mut moving => {
                failed_connections = done.iter().filter(|r| r.is_err()).count();
                break;
            }
            () = &mut end => break,
            _ = sample.tick() => if note() >= max_bytes { break },
        }
    }
    note();
    Load {
        span: Span {
            from,
            to: millis(epoch.elapsed()),
        },
        progress,
        failed_connections,
    }
}
