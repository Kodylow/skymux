//! What the shared sender costs for each frame, without sockets or encryption.
//!
//! `cargo run --release -p skymux-proto --example outbox [-- runs]`
//!
//! One thread fills streams, takes frames for every carrier in turn and acknowledges them, so the
//! numbers are the bookkeeping alone: finding streams, carriers and unacknowledged frames.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::VecDeque;
use std::future::Future;
use std::pin::pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use bytes::Bytes;
use skymux_proto::session::{is_counted, Outbox};
use skymux_proto::{Frame, Network};

struct Counting;

static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);

// SAFETY: every call goes to the system allocator unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const FRAMES: u64 = 400_000;
const PIECE: usize = 4 * 1024;

/// `backlog` is how many rounds of frames stay unacknowledged, as on a long link.
fn run(streams: u32, lanes: u32, backlog: usize) -> (f64, f64) {
    let outbox = Outbox::new(1 << 30, true);
    for lane in 0..lanes {
        outbox.open_lane(lane, Network::Main);
    }
    let halves: Vec<_> = (0..streams)
        .map(|id| outbox.stream(id, u64::MAX, None))
        .collect();
    let chunk = Bytes::from(vec![7; PIECE]);
    let mut cx = Context::from_waker(Waker::noop());
    let mut sent = vec![0; lanes as usize];
    let mut unacknowledged: VecDeque<(u32, u64)> = VecDeque::new();
    let mut out: Vec<Frame> = Vec::with_capacity(256);
    let (mut frames, mut turn) = (0, 0);
    let mut measured = None;
    while frames < FRAMES {
        // The first tenth warms up buffers and the link's estimates.
        if measured.is_none() && frames > FRAMES / 10 {
            measured = Some((Instant::now(), ALLOCATIONS.load(Ordering::Relaxed), frames));
        }
        for _ in 0..lanes {
            halves[turn % halves.len()].write(chunk.clone()).unwrap();
            turn += 1;
        }
        for lane in 0..lanes {
            if let Poll::Ready(open) = pin!(outbox.next(lane, &mut out)).poll(&mut cx) {
                assert!(open);
            }
            let counted = out.iter().filter(|f| is_counted(f.frame_type)).count() as u64;
            sent[lane as usize] += counted;
            frames += counted;
            out.clear();
        }
        for (lane, &count) in (0..).zip(&sent) {
            unacknowledged.push_back((lane, count));
        }
        if unacknowledged.len() > backlog * sent.len() {
            for (lane, count) in unacknowledged.drain(..sent.len()) {
                outbox.acknowledge(lane, count, Duration::ZERO);
            }
        }
    }
    let (started, allocations, before) = measured.unwrap();
    let measured_frames = (frames - before) as f64;
    let ns = started.elapsed().as_nanos() as f64 / measured_frames;
    let allocated = ALLOCATIONS.load(Ordering::Relaxed) - allocations;
    (ns, allocated as f64 / measured_frames)
}

fn main() {
    let runs: usize = std::env::args().nth(1).map_or(5, |a| a.parse().unwrap());
    // Waiting carriers set timers.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    println!("streams  carriers  backlog  ns/frame  allocations/frame");
    for (streams, lanes, backlog) in [
        (1, 1, 1),
        (8, 8, 1),
        (64, 8, 1),
        (64, 8, 200),
        (1000, 8, 50),
    ] {
        let mut samples: Vec<_> = (0..runs).map(|_| run(streams, lanes, backlog)).collect();
        samples.sort_by(|a, b| a.0.total_cmp(&b.0));
        let (ns, allocations) = samples[runs / 2];
        println!("{streams:>7}  {lanes:>8}  {backlog:>7}  {ns:>8.0}  {allocations:>17.2}");
    }
}
