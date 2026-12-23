//! Measures what the client carrier data path costs, isolated from the network and the relay.
//!
//! A stand-in relay runs on its own runtime and serves pre-encoded frames, so the CPU column covers
//! only the threads that run `CarrierPool` and the stream consumer.
//!
//! `cargo run --release -p skymux-core --example data_path -- [MiB per case] [runs] [case filter]`

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use bytes::{BufMut, Bytes, BytesMut};
use futures_util::{SinkExt, StreamExt};
use skymux_core::{CarrierPool, MuxStream, PoolConfig, StreamEvent};
use skymux_proto::session::is_counted;
use skymux_proto::{
    read_frame, write_frame, Frame, FrameType, DEFAULT_STREAM_WINDOW, HEADER_LEN, MAX_CHUNK_LEN,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::runtime::Runtime;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;

/// Frames between two acknowledgements.
const ACK_EVERY: u64 = 4;

const CLIENT_THREAD: &str = "dp-client";
const WIRE_CHUNK: usize = 64 * 1024;

#[derive(Clone, Copy, PartialEq)]
enum Transport {
    Tls,
    Ws,
    Wss,
}

#[derive(Clone, Copy)]
enum Direction {
    Down,
    Up,
}

struct Case {
    name: &'static str,
    transport: Transport,
    direction: Direction,
    payload: usize,
    streams: usize,
}

const CASES: &[Case] = &[
    Case::new("tls-down-64k", Transport::Tls, Direction::Down, 65536, 1),
    Case::new("tls-down-16k", Transport::Tls, Direction::Down, 16384, 1),
    Case::new("tls-down-1200", Transport::Tls, Direction::Down, 1200, 1),
    Case::new(
        "tls-down-16k-x32",
        Transport::Tls,
        Direction::Down,
        16384,
        32,
    ),
    Case::new("tls-up-64k", Transport::Tls, Direction::Up, 65536, 1),
    Case::new("tls-up-1200", Transport::Tls, Direction::Up, 1200, 1),
    Case::new("ws-down-64k", Transport::Ws, Direction::Down, 65536, 1),
    Case::new("ws-down-16k", Transport::Ws, Direction::Down, 16384, 1),
    Case::new("ws-down-1200", Transport::Ws, Direction::Down, 1200, 1),
    Case::new("ws-down-16k-x32", Transport::Ws, Direction::Down, 16384, 32),
    Case::new("ws-up-64k", Transport::Ws, Direction::Up, 65536, 1),
    Case::new("ws-up-1200", Transport::Ws, Direction::Up, 1200, 1),
    Case::new("wss-down-64k", Transport::Wss, Direction::Down, 65536, 1),
    Case::new("wss-down-1200", Transport::Wss, Direction::Down, 1200, 1),
    Case::new("wss-up-64k", Transport::Wss, Direction::Up, 65536, 1),
    Case::new("wss-up-1200", Transport::Wss, Direction::Up, 1200, 1),
];

impl Case {
    const fn new(
        name: &'static str,
        transport: Transport,
        direction: Direction,
        payload: usize,
        streams: usize,
    ) -> Self {
        Self {
            name,
            transport,
            direction,
            payload,
            streams,
        }
    }
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mib: usize = args.next().map_or(Ok(512), |a| a.parse())?;
    let runs: usize = args.next().map_or(Ok(5), |a| a.parse())?;
    let filter = args.next().unwrap_or_default();

    let relay_rt = runtime("dp-relay")?;
    let client_rt = runtime(CLIENT_THREAD)?;
    let pki = std::env::temp_dir().join(format!("skymux-data-path-{}", std::process::id()));
    skymux_net::generate_mtls_pki(&pki, &["localhost".to_string()])?;

    println!("{mib} MiB per case, median of {runs} runs");
    println!(
        "{:<18} {:>10} {:>16} {:>14}",
        "case", "MiB/s", "client CPU ms", "CPU ns/frame"
    );
    for case in CASES.iter().filter(|c| c.name.contains(&filter)) {
        let per_stream = (mib << 20) / case.streams / case.payload;
        let addr = relay_rt.block_on(start_relay(case, per_stream, &pki))?;
        let pool = client_rt.block_on(start_pool(case, &addr, &pki))?;
        let mut samples = Vec::with_capacity(runs);
        for _ in 0..runs {
            let cpu_before = client_cpu()?;
            let started = Instant::now();
            client_rt.block_on(run_case(case, per_stream, &pool))?;
            let wall = started.elapsed();
            samples.push((wall, client_cpu()?.saturating_sub(cpu_before)));
        }
        let frames = (per_stream * case.streams) as f64;
        let wall = median(samples.iter().map(|s| s.0));
        let cpu = median(samples.iter().map(|s| s.1));
        println!(
            "{:<18} {:>10.0} {:>16.0} {:>14.0}",
            case.name,
            frames * case.payload as f64 / f64::from(1 << 20) / wall.as_secs_f64(),
            cpu.as_secs_f64() * 1e3,
            cpu.as_nanos() as f64 / frames
        );
    }
    std::fs::remove_dir_all(&pki)?;
    Ok(())
}

fn runtime(thread_name: &str) -> Result<Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name(thread_name)
        .enable_all()
        .build()?)
}

fn median(values: impl Iterator<Item = Duration>) -> Duration {
    let mut values: Vec<_> = values.collect();
    values.sort();
    values[values.len() / 2]
}

/// CPU time used so far by the client runtime's threads, from Linux scheduler statistics.
fn client_cpu() -> Result<Duration> {
    let mut nanos = 0;
    for task in std::fs::read_dir("/proc/self/task").context("needs Linux /proc")? {
        let task = task?.path();
        if std::fs::read_to_string(task.join("comm"))?.trim() == CLIENT_THREAD {
            let stat = std::fs::read_to_string(task.join("schedstat"))?;
            let on_cpu = stat.split_whitespace().next().context("empty schedstat")?;
            nanos += on_cpu.parse::<u64>()?;
        }
    }
    Ok(Duration::from_nanos(nanos))
}

async fn start_pool(case: &Case, addr: &str, pki: &std::path::Path) -> Result<Arc<CarrierPool>> {
    let mut config = PoolConfig::default();
    config.relay_addr = match case.transport {
        Transport::Tls => addr.to_string(),
        Transport::Ws => format!("ws://{addr}/mux"),
        Transport::Wss => format!("wss://{}/mux", addr.replace("127.0.0.1", "localhost")),
    };
    config.server_name = "localhost".to_string();
    config.num_carriers = 1;
    let pool = match case.transport {
        Transport::Tls | Transport::Wss => CarrierPool::start(
            config,
            skymux_net::build_client_tls_config(
                &pki.join("ca.crt"),
                &pki.join("client.crt"),
                &pki.join("client.key"),
            )?,
        )?,
        Transport::Ws => CarrierPool::start_ws(config)?,
    };
    while pool.metrics().await.healthy_carriers == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    Ok(pool)
}

async fn run_case(case: &Case, frames: usize, pool: &Arc<CarrierPool>) -> Result<()> {
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..case.streams {
        let pool = pool.clone();
        let (direction, payload) = (case.direction, case.payload);
        tasks.spawn(async move {
            match direction {
                Direction::Down => {
                    let stream = pool.open_stream("down", 1).await?;
                    drain(stream, frames * payload).await
                }
                Direction::Up => {
                    let mut stream = pool.open_stream("up", 1).await?;
                    let data = vec![7u8; payload];
                    for _ in 0..frames {
                        stream.send_data(&data).await?;
                    }
                    stream.send_fin();
                    drain(stream, 0).await
                }
            }
        });
    }
    while let Some(done) = tasks.join_next().await {
        done??;
    }
    Ok(())
}

async fn drain(mut stream: MuxStream, expected: usize) -> Result<()> {
    let mut received = 0;
    loop {
        match stream.recv().await {
            Some(StreamEvent::Data(data)) => received += data.len(),
            Some(StreamEvent::Fin) if received == expected => return Ok(()),
            other => bail!("stream ended with {other:?} after {received} of {expected} bytes"),
        }
    }
}

async fn start_relay(case: &Case, frames: usize, pki: &std::path::Path) -> Result<String> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?.to_string();
    let transport = case.transport;
    let payload = case.payload;
    let acceptor = tokio_rustls::TlsAcceptor::from(skymux_net::build_server_tls_config(
        &pki.join("ca.crt"),
        &pki.join("relay.crt"),
        &pki.join("relay.key"),
    )?);
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            tcp.set_nodelay(true)?;
            match transport {
                Transport::Tls => {
                    let tls = acceptor.accept(tcp).await?;
                    tokio::spawn(serve(tls, payload, frames));
                }
                Transport::Ws => serve_ws(tcp, payload, frames).await?,
                Transport::Wss => serve_ws(acceptor.accept(tcp).await?, payload, frames).await?,
            }
        }
        anyhow::Ok(())
    });
    Ok(addr)
}

async fn serve_ws<S>(stream: S, payload: usize, frames: usize) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let ws = tokio_tungstenite::accept_async(stream).await?;
    let (mut ws_tx, mut ws_rx) = ws.split();
    let (local, bridge) = tokio::io::duplex(1 << 20);
    let (mut rd, mut wr) = tokio::io::split(bridge);
    tokio::spawn(async move {
        let mut buf = vec![0; WIRE_CHUNK];
        while let Ok(n @ 1..) = rd.read(&mut buf).await {
            ws_tx.send(Message::Binary(buf[..n].to_vec())).await?;
        }
        anyhow::Ok(())
    });
    tokio::spawn(async move {
        while let Some(Ok(message)) = ws_rx.next().await {
            if let Message::Binary(data) = message {
                wr.write_all(&data).await?;
            }
        }
        anyhow::Ok(())
    });
    tokio::spawn(serve(local, payload, frames));
    Ok(())
}

/// Answers each `down` stream with `frames` data frames, and each finished `up` stream with a FIN.
async fn serve<S>(stream: S, payload: usize, frames: usize) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (rd, mut wr) = tokio::io::split(stream);
    let mut rd = tokio::io::BufReader::with_capacity(1 << 20, rd);
    let mut magic = [0; 4];
    rd.read_exact(&mut magic).await?;

    let (out_tx, mut out_rx) = mpsc::channel::<Bytes>(64);
    tokio::spawn(async move {
        while let Some(wire) = out_rx.recv().await {
            wr.write_all(&wire).await?;
            if out_rx.is_empty() {
                wr.flush().await?;
            }
        }
        anyhow::Ok(())
    });

    let lane = read_frame(&mut rd).await?.parse_join()?.lane;
    let mut counted = 0;
    let mut uploaded: HashMap<u32, (u64, u64)> = HashMap::new();
    let mut downloads: HashMap<u32, watch::Sender<u64>> = HashMap::new();
    loop {
        let frame = read_frame(&mut rd).await?;
        let sid = frame.stream_id;
        if is_counted(frame.frame_type) {
            counted += 1;
            if counted % ACK_EVERY == 0 {
                out_tx.send(Frame::ack(lane, counted).encode()).await?;
            }
        }
        match frame.frame_type {
            FrameType::Open => {
                let open_ok = Frame::new(FrameType::OpenOk, sid, Bytes::new());
                out_tx.send(open_ok.encode()).await?;
                let open = frame.parse_open()?;
                if open.host == "down" {
                    let (limit_tx, limit) = watch::channel(open.limit);
                    downloads.insert(sid, limit_tx);
                    tokio::spawn(send_frames(out_tx.clone(), limit, sid, payload, frames));
                }
            }
            FrameType::Data => {
                let (received, acked) = uploaded.entry(sid).or_default();
                *received += frame.payload.len() as u64;
                if *received - *acked >= u64::from(DEFAULT_STREAM_WINDOW) / 4 {
                    *acked = *received;
                    let limit = *received + u64::from(DEFAULT_STREAM_WINDOW);
                    out_tx
                        .send(Frame::window_update(sid, limit).encode())
                        .await?;
                }
            }
            FrameType::WindowUpdate => {
                if let Some(limit) = downloads.get(&sid) {
                    let _ = limit.send(frame.offset);
                }
            }
            FrameType::Rst => {
                downloads.remove(&sid);
            }
            FrameType::Fin => {
                let (received, _) = uploaded.remove(&sid).unwrap_or_default();
                let reply = if received == (payload * frames) as u64 {
                    Frame::fin(sid, 0)
                } else {
                    Frame::rst(sid)
                };
                out_tx.send(reply.encode()).await?;
            }
            FrameType::Ping => {
                let mut pong = Vec::new();
                write_frame(&mut pong, &Frame::pong(frame.payload)).await?;
                out_tx.send(pong.into()).await?;
            }
            _ => {}
        }
    }
}

async fn send_frames(
    out: mpsc::Sender<Bytes>,
    mut limit: watch::Receiver<u64>,
    sid: u32,
    payload: usize,
    frames: usize,
) -> Result<()> {
    let body = Bytes::from(vec![7u8; payload]);
    let per_batch = (MAX_CHUNK_LEN / payload).clamp(1, frames);
    let mut sent = 0;
    let total = payload * frames;
    while sent < total {
        let end = (sent + per_batch * payload).min(total);
        limit.wait_for(|limit| *limit >= end as u64).await?;
        let mut batch = BytesMut::with_capacity(per_batch * (payload + HEADER_LEN));
        while sent < end {
            batch.put_slice(&Frame::data(sid, sent as u64, body.clone()).encode());
            sent += payload;
        }
        out.send(batch.freeze()).await?;
    }
    out.send(Frame::fin(sid, total as u64).encode())
        .await
        .map_err(|_| anyhow!("client went away"))
}
