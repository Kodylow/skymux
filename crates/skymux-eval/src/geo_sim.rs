//! Deterministic GEO satellite link simulator written in pure Rust.
//!
//! Models:
//! - One-way propagation delay (`one_way_ms`) in each direction + seeded jitter
//! - Shared per-seat token-bucket bandwidth cap across all connections
//! - Optional cabin `:443` PEP middlebox resets under concurrent connection bursts
//! - Optional silent carrier blackhole injection (freezes a connection without FIN/RST)

use anyhow::Result;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinHandle;

#[derive(Debug, Clone)]
pub struct LinkProfile {
    pub one_way_ms: f64,
    pub jitter_ms: f64,
    pub bandwidth_mbps: f64,
    pub pep_reset_threshold: usize,
    pub pep_reset_prob: f64,
    pub blackhole_at_secs: Vec<f64>,
    pub seed: u64,
}

impl Default for LinkProfile {
    fn default() -> Self {
        Self {
            one_way_ms: 300.0,
            jitter_ms: 15.0,
            bandwidth_mbps: 4.5,
            pep_reset_threshold: 0,
            pep_reset_prob: 0.0,
            blackhole_at_secs: Vec::new(),
            seed: 42,
        }
    }
}

struct XorShift64(u64);

impl XorShift64 {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0x9e37_79b9_7f4a_7c15
        } else {
            seed
        })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / ((1u64 << 53) as f64)
    }

    fn uniform(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * self.next_f64()
    }
}

struct TokenBucketInner {
    tokens: f64,
    last: Instant,
}

struct TokenBucket {
    rate_bps: f64,
    capacity: f64,
    inner: Mutex<TokenBucketInner>,
}

impl TokenBucket {
    fn new(rate_bps: f64, capacity: f64) -> Self {
        Self::new_at(rate_bps, capacity, Instant::now())
    }

    fn new_at(rate_bps: f64, capacity: f64, now: Instant) -> Self {
        Self {
            rate_bps,
            capacity,
            inner: Mutex::new(TokenBucketInner {
                tokens: capacity,
                last: now,
            }),
        }
    }

    async fn reserve_wait_secs(&self, nbytes: usize, now: Instant) -> f64 {
        if self.rate_bps <= 0.0 {
            return 0.0;
        }
        let mut st = self.inner.lock().await;
        let elapsed = now.saturating_duration_since(st.last).as_secs_f64();
        st.last = now;
        st.tokens = (st.tokens + elapsed * self.rate_bps).min(self.capacity);
        let need = nbytes as f64;
        if st.tokens >= need {
            st.tokens -= need;
            0.0
        } else {
            let deficit = need - st.tokens;
            st.tokens = 0.0;
            deficit / self.rate_bps
        }
    }

    async fn consume(&self, nbytes: usize) {
        let wait_secs = self.reserve_wait_secs(nbytes, Instant::now()).await;
        if wait_secs > 0.0 {
            tokio::time::sleep(Duration::from_secs_f64(wait_secs)).await;
        }
    }
}

struct ConnState {
    alive: AtomicBool,
    blackholed: AtomicBool,
    bytes: AtomicU64,
}

struct SimInner {
    upstream_addr: String,
    profile: LinkProfile,
    rng: Mutex<XorShift64>,
    up_bucket: TokenBucket,
    down_bucket: TokenBucket,
    active_conns: Mutex<Vec<Arc<ConnState>>>,
    recent_opens: Mutex<Vec<Instant>>,
    blackholed_count: AtomicUsize,
    pep_resets: AtomicUsize,
}

pub struct GeoLinkSimulator {
    listen_port: u16,
    inner: Arc<SimInner>,
    tasks: Vec<JoinHandle<()>>,
}

impl GeoLinkSimulator {
    pub async fn start(
        listen_host: &str,
        listen_port: u16,
        upstream_host: &str,
        upstream_port: u16,
        profile: LinkProfile,
    ) -> Result<Self> {
        let listener = TcpListener::bind((listen_host, listen_port)).await?;
        let actual_port = listener.local_addr()?.port();
        let bps = (profile.bandwidth_mbps * 1_000_000.0) / 8.0;
        let burst = (bps * 0.15).max(32_768.0);
        let inner = Arc::new(SimInner {
            upstream_addr: format!("{upstream_host}:{upstream_port}"),
            rng: Mutex::new(XorShift64::new(profile.seed)),
            up_bucket: TokenBucket::new(bps, burst),
            down_bucket: TokenBucket::new(bps, burst),
            active_conns: Mutex::new(Vec::new()),
            recent_opens: Mutex::new(Vec::new()),
            blackholed_count: AtomicUsize::new(0),
            pep_resets: AtomicUsize::new(0),
            profile: profile.clone(),
        });

        let mut tasks = Vec::new();
        if !profile.blackhole_at_secs.is_empty() {
            let sched_inner = inner.clone();
            tasks.push(tokio::spawn(async move {
                let mut schedule = sched_inner.profile.blackhole_at_secs.clone();
                schedule.sort_by(|a, b| a.total_cmp(b));
                let t0 = Instant::now();
                for target_sec in schedule {
                    let elapsed = t0.elapsed().as_secs_f64();
                    if target_sec > elapsed {
                        tokio::time::sleep(Duration::from_secs_f64(target_sec - elapsed)).await;
                    }
                    sched_inner.blackhole_busiest(0).await;
                }
            }));
        }

        let accept_inner = inner.clone();
        tasks.push(tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let conn_inner = accept_inner.clone();
                tokio::spawn(async move {
                    handle_conn(conn_inner, stream).await;
                });
            }
        }));

        Ok(Self {
            listen_port: actual_port,
            inner,
            tasks,
        })
    }

    pub fn port(&self) -> u16 {
        self.listen_port
    }

    pub fn blackholed_count(&self) -> usize {
        self.inner.blackholed_count.load(Ordering::Relaxed)
    }

    pub fn pep_resets(&self) -> usize {
        self.inner.pep_resets.load(Ordering::Relaxed)
    }

    /// Freeze the busiest active non-blackholed connection if more than `min_remaining`
    /// healthy connections are active.
    pub async fn blackhole_busiest(&self, min_remaining: usize) -> bool {
        self.inner.blackhole_busiest(min_remaining).await
    }

    pub fn stop(self) {
        for task in self.tasks {
            task.abort();
        }
    }
}

impl SimInner {
    async fn jitter(&self) -> f64 {
        let mut rng = self.rng.lock().await;
        rng.uniform(-self.profile.jitter_ms, self.profile.jitter_ms)
    }

    async fn should_pep_reset(&self) -> bool {
        if self.profile.pep_reset_threshold == 0 {
            return false;
        }
        let now = Instant::now();
        let count = {
            let mut opens = self.recent_opens.lock().await;
            opens.retain(|t| now.saturating_duration_since(*t) < Duration::from_millis(1500));
            opens.push(now);
            opens.len()
        };
        if count <= self.profile.pep_reset_threshold {
            return false;
        }
        let roll = self.rng.lock().await.next_f64();
        roll < self.profile.pep_reset_prob
    }

    async fn blackhole_busiest(&self, min_remaining: usize) -> bool {
        let conns = self.active_conns.lock().await;
        let mut candidates: Vec<&Arc<ConnState>> = conns
            .iter()
            .filter(|c| c.alive.load(Ordering::Relaxed) && !c.blackholed.load(Ordering::Relaxed))
            .collect();
        if candidates.len() <= min_remaining {
            return false;
        }
        candidates.sort_by_key(|c| std::cmp::Reverse(c.bytes.load(Ordering::Relaxed)));
        if let Some(victim) = candidates.first() {
            victim.blackholed.store(true, Ordering::Relaxed);
            self.blackholed_count.fetch_add(1, Ordering::Relaxed);
            return true;
        }
        false
    }
}

fn syn_delay_secs(one_way_ms: f64, jitter_ms: f64) -> f64 {
    ((one_way_ms * 2.0 + jitter_ms) / 1000.0).max(0.001)
}

fn chunk_delay_secs(one_way_ms: f64, jitter_ms: f64) -> f64 {
    ((one_way_ms + jitter_ms) / 1000.0).max(0.001)
}

async fn handle_conn(inner: Arc<SimInner>, mut client: TcpStream) {
    let _ = client.set_nodelay(true);
    if inner.should_pep_reset().await {
        inner.pep_resets.fetch_add(1, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_secs_f64(
            (inner.profile.one_way_ms / 1000.0).max(0.001),
        ))
        .await;
        let _ = client.shutdown().await;
        return;
    }

    let syn_jitter = inner.jitter().await;
    let syn_delay_s = syn_delay_secs(inner.profile.one_way_ms, syn_jitter);
    tokio::time::sleep(Duration::from_secs_f64(syn_delay_s)).await;

    let Ok(upstream) = TcpStream::connect(&inner.upstream_addr).await else {
        let _ = client.shutdown().await;
        return;
    };
    let _ = upstream.set_nodelay(true);

    let state = Arc::new(ConnState {
        alive: AtomicBool::new(true),
        blackholed: AtomicBool::new(false),
        bytes: AtomicU64::new(0),
    });
    inner.active_conns.lock().await.push(state.clone());

    let (c_rd, c_wr) = client.into_split();
    let (u_rd, u_wr) = upstream.into_split();

    let up_task = tokio::spawn(pipe_half(inner.clone(), state.clone(), c_rd, u_wr, true));
    let dn_task = tokio::spawn(pipe_half(inner.clone(), state.clone(), u_rd, c_wr, false));

    let _ = tokio::join!(up_task, dn_task);
    state.alive.store(false, Ordering::Relaxed);
    inner
        .active_conns
        .lock()
        .await
        .retain(|c| !Arc::ptr_eq(c, &state));
}

async fn pipe_half(
    inner: Arc<SimInner>,
    state: Arc<ConnState>,
    mut reader: tokio::net::tcp::OwnedReadHalf,
    mut writer: tokio::net::tcp::OwnedWriteHalf,
    is_up: bool,
) {
    let (tx, mut rx) = mpsc::channel::<(Instant, Option<Vec<u8>>)>(256);

    let r_inner = inner.clone();
    let r_state = state.clone();
    let r_task = tokio::spawn(async move {
        let mut buf = vec![0u8; 16_384];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) => {
                    let deliver_at = Instant::now()
                        + Duration::from_secs_f64((r_inner.profile.one_way_ms / 1000.0).max(0.001));
                    let _ = tx.send((deliver_at, None)).await;
                    return;
                }
                Ok(n) => {
                    r_state.bytes.fetch_add(n as u64, Ordering::Relaxed);
                    if is_up {
                        r_inner.up_bucket.consume(n).await;
                    } else {
                        r_inner.down_bucket.consume(n).await;
                    }
                    let jitter = r_inner.jitter().await;
                    let delay_s = chunk_delay_secs(r_inner.profile.one_way_ms, jitter);
                    let deliver_at = Instant::now() + Duration::from_secs_f64(delay_s);
                    if tx
                        .send((deliver_at, Some(buf[..n].to_vec())))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                Err(_) => {
                    let _ = tx.send((Instant::now(), None)).await;
                    return;
                }
            }
        }
    });

    let w_task = tokio::spawn(async move {
        while let Some((deliver_at, chunk)) = rx.recv().await {
            let now = Instant::now();
            if deliver_at > now {
                tokio::time::sleep(deliver_at - now).await;
            }
            while state.blackholed.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            match chunk {
                Some(data) => {
                    if writer.write_all(&data).await.is_err() {
                        return;
                    }
                }
                None => {
                    let _ = writer.shutdown().await;
                    return;
                }
            }
        }
    });

    let _ = tokio::join!(r_task, w_task);
}

#[cfg(test)]
#[path = "geo_sim_tests.rs"]
mod tests;
