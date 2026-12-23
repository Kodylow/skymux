use super::*;
use tokio::time::timeout;

async fn start_echo_upstream(
    accept_counter: Option<Arc<AtomicUsize>>,
) -> Result<(u16, JoinHandle<()>)> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    let handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            if let Some(counter) = &accept_counter {
                counter.fetch_add(1, Ordering::Relaxed);
            }
            tokio::spawn(async move {
                let mut buf = vec![0u8; 16_384];
                loop {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if stream.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            });
        }
    });
    Ok((port, handle))
}

#[tokio::test]
async fn token_bucket_non_positive_rate_never_waits() {
    let t0 = Instant::now();
    for rate in [0.0, -500.0] {
        let bucket = TokenBucket::new_at(rate, 64.0, t0);
        let wait = bucket.reserve_wait_secs(1_000_000, t0).await;
        assert_eq!(wait, 0.0);
    }
}

#[tokio::test]
async fn token_bucket_burst_refill_cap_and_deficit_math() {
    let t0 = Instant::now();
    let bucket = TokenBucket::new_at(1000.0, 1000.0, t0);

    // Within initial burst: no wait, tokens decrease accordingly.
    assert_eq!(bucket.reserve_wait_secs(600, t0).await, 0.0);
    assert!((bucket.inner.lock().await.tokens - 400.0).abs() < 1e-9);

    assert_eq!(bucket.reserve_wait_secs(400, t0).await, 0.0);
    assert!((bucket.inner.lock().await.tokens - 0.0).abs() < 1e-9);

    // Over-budget at same instant: 250 short -> wait 0.25s, and the debt is remembered.
    let wait_deficit = bucket.reserve_wait_secs(250, t0).await;
    assert!((wait_deficit - 0.25).abs() < 1e-9);
    assert!((bucket.inner.lock().await.tokens + 250.0).abs() < 1e-9);

    // Advance 0.6s -> refills to 350; consuming 300 leaves 50 without waiting.
    let t1 = t0 + Duration::from_millis(600);
    assert_eq!(bucket.reserve_wait_secs(300, t1).await, 0.0);
    assert!((bucket.inner.lock().await.tokens - 50.0).abs() < 1e-9);

    // Advance 10s -> tokens cap at capacity (1000), not 10050; consuming 1500 waits 0.5s.
    let t2 = t1 + Duration::from_secs(10);
    let wait_capped = bucket.reserve_wait_secs(1500, t2).await;
    assert!((wait_capped - 0.5).abs() < 1e-9);
}

#[tokio::test]
async fn token_bucket_shares_one_rate_between_concurrent_connections() {
    let t0 = Instant::now();
    let bucket = TokenBucket::new_at(1000.0, 1000.0, t0);
    assert_eq!(bucket.reserve_wait_secs(1000, t0).await, 0.0);
    // Four connections each send 500 bytes at once: 2000 bytes at 1000 B/s take 2 s in total.
    let mut last = 0.0;
    for _ in 0..4 {
        last = bucket.reserve_wait_secs(500, t0).await;
    }
    assert!((last - 2.0).abs() < 1e-9, "last connection waited {last}s");
}

#[tokio::test]
async fn token_bucket_real_clock_throttles_deficit() {
    let bucket = TokenBucket::new(10_000.0, 1_000.0);
    // Drain initial burst immediately.
    bucket.consume(1_000).await;

    let t0 = Instant::now();
    bucket.consume(2_000).await;
    let elapsed = t0.elapsed();

    assert!(
        elapsed >= Duration::from_millis(160),
        "expected >= 160ms throttle, got {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(1),
        "expected < 1s throttle, got {elapsed:?}"
    );
}

#[tokio::test]
async fn simulator_enforces_bandwidth_cap_end_to_end() -> Result<()> {
    let (upstream_port, upstream_task) = start_echo_upstream(None).await?;
    // 1.0 Mbps = 125,000 B/s, burst = max(32768, 18750) = 32,768 B.
    // Transferring 65,536 B exceeds the burst by 32,768 B => >= ~262ms throttle.
    let sim = GeoLinkSimulator::start(
        "127.0.0.1",
        0,
        "127.0.0.1",
        upstream_port,
        LinkProfile {
            one_way_ms: 1.0,
            jitter_ms: 0.0,
            bandwidth_mbps: 1.0,
            seed: 42,
            ..LinkProfile::default()
        },
    )
    .await?;

    let mut stream = TcpStream::connect(("127.0.0.1", sim.port())).await?;
    let payload: Vec<u8> = (0..65_536).map(|i| (i % 251) as u8).collect();
    let mut echoed = vec![0u8; payload.len()];

    let t0 = Instant::now();
    stream.write_all(&payload).await?;
    timeout(Duration::from_secs(5), stream.read_exact(&mut echoed)).await??;
    let elapsed = t0.elapsed();

    assert_eq!(echoed, payload);
    assert!(
        elapsed >= Duration::from_millis(220),
        "expected bandwidth cap >= 220ms, got {elapsed:?}"
    );

    sim.stop();
    upstream_task.abort();
    Ok(())
}

#[tokio::test]
async fn pep_reset_triggers_above_threshold_and_skips_upstream() -> Result<()> {
    let accepts = Arc::new(AtomicUsize::new(0));
    let (upstream_port, upstream_task) = start_echo_upstream(Some(accepts.clone())).await?;
    let sim = GeoLinkSimulator::start(
        "127.0.0.1",
        0,
        "127.0.0.1",
        upstream_port,
        LinkProfile {
            one_way_ms: 25.0,
            jitter_ms: 0.0,
            bandwidth_mbps: 10.0,
            pep_reset_threshold: 2,
            pep_reset_prob: 1.0,
            seed: 42,
            ..LinkProfile::default()
        },
    )
    .await?;

    // First two connections within the 1.5s window are at or below threshold=2.
    let mut open_streams = Vec::new();
    for idx in 0..2 {
        let mut stream = TcpStream::connect(("127.0.0.1", sim.port())).await?;
        let msg = format!("ok{idx}");
        stream.write_all(msg.as_bytes()).await?;
        let mut buf = vec![0u8; msg.len()];
        timeout(Duration::from_secs(2), stream.read_exact(&mut buf)).await??;
        assert_eq!(buf, msg.as_bytes());
        open_streams.push(stream);
    }

    assert_eq!(sim.pep_resets(), 0);
    assert_eq!(accepts.load(Ordering::Relaxed), 2);

    // Third connection within 1.5s exceeds threshold=2 and triggers a PEP reset
    // after hanging for one_way_ms without connecting to upstream.
    let t0 = Instant::now();
    let mut stream3 = TcpStream::connect(("127.0.0.1", sim.port())).await?;
    let mut buf = [0u8; 16];
    let n = timeout(Duration::from_secs(2), stream3.read(&mut buf)).await??;
    let elapsed = t0.elapsed();

    assert_eq!(n, 0, "PEP reset should close client stream with EOF");
    assert_eq!(sim.pep_resets(), 1);
    assert_eq!(accepts.load(Ordering::Relaxed), 2);
    assert!(
        elapsed >= Duration::from_millis(18),
        "expected PEP hang >= 18ms, got {elapsed:?}"
    );

    drop(open_streams);
    sim.stop();
    upstream_task.abort();
    Ok(())
}

#[tokio::test]
async fn pep_reset_disabled_when_threshold_or_prob_zero() -> Result<()> {
    let (upstream_port, upstream_task) = start_echo_upstream(None).await?;

    for (threshold, prob) in [(0, 1.0), (1, 0.0)] {
        let sim = GeoLinkSimulator::start(
            "127.0.0.1",
            0,
            "127.0.0.1",
            upstream_port,
            LinkProfile {
                one_way_ms: 2.0,
                jitter_ms: 0.0,
                bandwidth_mbps: 10.0,
                pep_reset_threshold: threshold,
                pep_reset_prob: prob,
                seed: 42,
                ..LinkProfile::default()
            },
        )
        .await?;

        for idx in 0..4 {
            let mut stream = TcpStream::connect(("127.0.0.1", sim.port())).await?;
            let msg = format!("p{idx}");
            stream.write_all(msg.as_bytes()).await?;
            let mut buf = vec![0u8; msg.len()];
            timeout(Duration::from_secs(2), stream.read_exact(&mut buf)).await??;
            assert_eq!(buf, msg.as_bytes());
        }
        assert_eq!(sim.pep_resets(), 0);
        sim.stop();
    }

    upstream_task.abort();
    Ok(())
}

#[tokio::test]
async fn pep_recent_opens_prunes_stale_entries_outside_window() -> Result<()> {
    let (upstream_port, upstream_task) = start_echo_upstream(None).await?;
    let sim = GeoLinkSimulator::start(
        "127.0.0.1",
        0,
        "127.0.0.1",
        upstream_port,
        LinkProfile {
            one_way_ms: 5.0,
            jitter_ms: 0.0,
            bandwidth_mbps: 10.0,
            pep_reset_threshold: 2,
            pep_reset_prob: 1.0,
            seed: 42,
            ..LinkProfile::default()
        },
    )
    .await?;

    // Seed recent_opens with timestamps older than the 1.5s PEP window.
    if let Some(stale) = Instant::now().checked_sub(Duration::from_secs(2)) {
        let mut opens = sim.inner.recent_opens.lock().await;
        opens.extend([stale, stale, stale, stale]);
    }

    let mut stream = TcpStream::connect(("127.0.0.1", sim.port())).await?;
    stream.write_all(b"ping").await?;
    let mut buf = [0u8; 4];
    timeout(Duration::from_secs(2), stream.read_exact(&mut buf)).await??;
    assert_eq!(&buf, b"ping");
    assert_eq!(sim.pep_resets(), 0);
    assert_eq!(sim.inner.recent_opens.lock().await.len(), 1);

    sim.stop();
    upstream_task.abort();
    Ok(())
}

#[tokio::test]
async fn pep_reset_probability_is_deterministic_with_seed() -> Result<()> {
    let (upstream_port, upstream_task) = start_echo_upstream(None).await?;

    async fn run_burst(upstream_port: u16, seed: u64) -> Result<(Vec<bool>, usize)> {
        let sim = GeoLinkSimulator::start(
            "127.0.0.1",
            0,
            "127.0.0.1",
            upstream_port,
            LinkProfile {
                one_way_ms: 3.0,
                jitter_ms: 0.0,
                bandwidth_mbps: 10.0,
                pep_reset_threshold: 1,
                pep_reset_prob: 0.5,
                seed,
                ..LinkProfile::default()
            },
        )
        .await?;

        let mut outcomes = Vec::new();
        for _ in 0..8 {
            let mut stream = TcpStream::connect(("127.0.0.1", sim.port())).await?;
            let _ = stream.write_all(b"hi").await;
            let mut buf = [0u8; 2];
            let ok = matches!(
                timeout(Duration::from_secs(2), stream.read_exact(&mut buf)).await,
                Ok(Ok(_)) if &buf == b"hi"
            );
            outcomes.push(ok);
        }
        let resets = sim.pep_resets();
        sim.stop();
        Ok((outcomes, resets))
    }

    let (outcomes_a, resets_a) = run_burst(upstream_port, 777).await?;
    let (outcomes_b, resets_b) = run_burst(upstream_port, 777).await?;

    assert_eq!(outcomes_a, outcomes_b);
    assert_eq!(resets_a, resets_b);
    // First connection is always accepted (len == 1 <= threshold=1).
    assert!(outcomes_a[0]);
    // With seed=777 and prob=0.5 over 7 burst opens, both accepts and resets occur.
    assert!(resets_a > 0 && resets_a < 7);

    upstream_task.abort();
    Ok(())
}

#[tokio::test]
async fn seeded_delay_and_jitter_are_deterministic_and_clamped() -> Result<()> {
    let (upstream_port, upstream_task) = start_echo_upstream(None).await?;

    async fn sample_delays(upstream_port: u16, seed: u64) -> Result<Vec<(f64, f64)>> {
        let sim = GeoLinkSimulator::start(
            "127.0.0.1",
            0,
            "127.0.0.1",
            upstream_port,
            LinkProfile {
                one_way_ms: 50.0,
                jitter_ms: 15.0,
                bandwidth_mbps: 10.0,
                seed,
                ..LinkProfile::default()
            },
        )
        .await?;

        let mut samples = Vec::new();
        for _ in 0..6 {
            let syn_j = sim.inner.jitter().await;
            let chunk_j = sim.inner.jitter().await;
            let syn = syn_delay_secs(sim.inner.profile.one_way_ms, syn_j);
            let chunk = chunk_delay_secs(sim.inner.profile.one_way_ms, chunk_j);
            assert!((0.085..=0.115).contains(&syn), "syn out of bounds: {syn}");
            assert!(
                (0.035..=0.065).contains(&chunk),
                "chunk out of bounds: {chunk}"
            );
            samples.push((syn, chunk));
        }
        sim.stop();
        Ok(samples)
    }

    let seq_a = sample_delays(upstream_port, 12345).await?;
    let seq_b = sample_delays(upstream_port, 12345).await?;
    let seq_other = sample_delays(upstream_port, 99999).await?;

    assert_eq!(seq_a, seq_b);
    assert_ne!(seq_a, seq_other);

    // Verify exact match against XorShift64(12345) and 1ms minimum clamping.
    let mut expected_rng = XorShift64::new(12345);
    for (syn, chunk) in &seq_a {
        let exp_syn = syn_delay_secs(50.0, expected_rng.uniform(-15.0, 15.0));
        let exp_chunk = chunk_delay_secs(50.0, expected_rng.uniform(-15.0, 15.0));
        assert!((syn - exp_syn).abs() < 1e-12);
        assert!((chunk - exp_chunk).abs() < 1e-12);
    }

    assert_eq!(syn_delay_secs(0.1, -10.0), 0.001);
    assert_eq!(chunk_delay_secs(0.1, -10.0), 0.001);
    assert_eq!(XorShift64::new(0).next_u64(), XorShift64::new(0).next_u64());

    upstream_task.abort();
    Ok(())
}

#[tokio::test]
async fn propagation_delay_enforces_syn_and_one_way_latency() -> Result<()> {
    let (upstream_port, upstream_task) = start_echo_upstream(None).await?;
    let sim = GeoLinkSimulator::start(
        "127.0.0.1",
        0,
        "127.0.0.1",
        upstream_port,
        LinkProfile {
            one_way_ms: 35.0,
            jitter_ms: 0.0,
            bandwidth_mbps: 10.0,
            seed: 42,
            ..LinkProfile::default()
        },
    )
    .await?;

    // Initial connect + echo incurs 2*one_way (SYN) + one_way (up) + one_way (down) = 140ms.
    let t0 = Instant::now();
    let mut stream = TcpStream::connect(("127.0.0.1", sim.port())).await?;
    stream.write_all(b"ping").await?;
    let mut buf = [0u8; 4];
    timeout(Duration::from_secs(2), stream.read_exact(&mut buf)).await??;
    let first_rtt = t0.elapsed();
    assert_eq!(&buf, b"ping");
    assert!(
        first_rtt >= Duration::from_millis(125),
        "expected initial connect+echo >= 125ms, got {first_rtt:?}"
    );

    // Steady-state echo on the open connection incurs one_way (up) + one_way (down) = 70ms.
    let t1 = Instant::now();
    stream.write_all(b"pong").await?;
    timeout(Duration::from_secs(2), stream.read_exact(&mut buf)).await??;
    let steady_rtt = t1.elapsed();
    assert_eq!(&buf, b"pong");
    assert!(
        steady_rtt >= Duration::from_millis(60),
        "expected steady-state echo >= 60ms, got {steady_rtt:?}"
    );

    sim.stop();
    upstream_task.abort();
    Ok(())
}
