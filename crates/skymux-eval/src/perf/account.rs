//! Per-side accounting of heap allocations and CPU time.
//!
//! The benchmark runs relay, client, origin and load generator in one process, each on its own
//! Tokio runtime. Every runtime thread is tagged with its [`Side`], so costs can be charged to the
//! code that caused them instead of to the whole process.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Other = 0,
    Relay = 1,
    Client = 2,
    Origin = 3,
    Load = 4,
}

impl Side {
    /// Thread name for this side. Linux truncates names to 15 bytes, so keep them short.
    pub fn thread_name(self) -> &'static str {
        match self {
            Side::Other => "bench-other",
            Side::Relay => "bench-relay",
            Side::Client => "bench-client",
            Side::Origin => "bench-origin",
            Side::Load => "bench-load",
        }
    }
}

const SIDES: usize = 5;

struct Counter {
    allocs: AtomicU64,
    bytes: AtomicU64,
}

static COUNTERS: [Counter; SIDES] = [const {
    Counter {
        allocs: AtomicU64::new(0),
        bytes: AtomicU64::new(0),
    }
}; SIDES];

thread_local! {
    static SIDE: Cell<usize> = const { Cell::new(0) };
}

/// Charge all later allocations on this thread to `side`.
pub fn tag_thread(side: Side) {
    SIDE.with(|s| s.set(side as usize));
}

fn charge(bytes: usize) {
    // `try_with` fails only while the thread is being torn down.
    let side = SIDE.try_with(Cell::get).unwrap_or(0);
    COUNTERS[side].allocs.fetch_add(1, Ordering::Relaxed);
    COUNTERS[side]
        .bytes
        .fetch_add(bytes as u64, Ordering::Relaxed);
}

/// System allocator that counts allocations per [`Side`]. Install it with `#[global_allocator]`.
pub struct CountingAllocator;

// SAFETY: every method forwards its arguments unchanged to `System`; `charge` never allocates.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        charge(layout.size());
        System.alloc(layout)
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        charge(layout.size());
        System.alloc_zeroed(layout)
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        charge(new_size);
        System.realloc(ptr, layout, new_size)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout);
    }
}

/// Counter values for one side at one moment; subtract two to get the cost of a run.
#[derive(Debug, Clone, Copy, Default)]
pub struct Usage {
    pub allocs: u64,
    pub alloc_bytes: u64,
    /// CPU nanoseconds, or `None` where the platform does not expose per-thread times.
    pub cpu_ns: Option<u64>,
}

impl Usage {
    pub fn now(side: Side) -> Self {
        let c = &COUNTERS[side as usize];
        Self {
            allocs: c.allocs.load(Ordering::Relaxed),
            alloc_bytes: c.bytes.load(Ordering::Relaxed),
            cpu_ns: cpu_ns(side),
        }
    }

    pub fn since(self, start: Self) -> Self {
        Self {
            allocs: self.allocs.saturating_sub(start.allocs),
            alloc_bytes: self.alloc_bytes.saturating_sub(start.alloc_bytes),
            cpu_ns: self
                .cpu_ns
                .zip(start.cpu_ns)
                .map(|(a, b)| a.saturating_sub(b)),
        }
    }
}

/// Sum user and kernel time of every live thread that belongs to `side`.
#[cfg(target_os = "linux")]
fn cpu_ns(side: Side) -> Option<u64> {
    let mut total = 0;
    for entry in std::fs::read_dir("/proc/self/task").ok()?.flatten() {
        let dir = entry.path();
        let name = std::fs::read_to_string(dir.join("comm")).unwrap_or_default();
        if name.trim_end() != side.thread_name() {
            continue;
        }
        let stat = std::fs::read_to_string(dir.join("schedstat")).unwrap_or_default();
        total += stat
            .split_whitespace()
            .next()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
    }
    Some(total)
}

#[cfg(not(target_os = "linux"))]
fn cpu_ns(_side: Side) -> Option<u64> {
    None
}
