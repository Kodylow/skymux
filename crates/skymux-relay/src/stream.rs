use crate::config::RelayConfig;
use crate::dns::DnsCache;
use crate::edge::select_allowed_addr;
use bytes::Bytes;
use skymux_proto::flow::{RecvWindow, SendCredit};
use skymux_proto::{tune_tcp_stream, Frame, FrameType, DEFAULT_STREAM_WINDOW, MAX_CHUNK_LEN};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, Mutex};
use tracing::warn;

pub(crate) enum UpstreamMsg {
    Data(Bytes),
    Fin,
}

pub(crate) struct AbortOnDrop(pub(crate) tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(crate) struct StreamHandle {
    pub(crate) tx: mpsc::Sender<UpstreamMsg>,
    pub(crate) abort: tokio::task::AbortHandle,
    pub(crate) flow: StreamFlow,
}

/// Credit for both directions of one stream.
#[derive(Clone)]
pub(crate) struct StreamFlow {
    pub(crate) send_credit: Arc<SendCredit>,
    pub(crate) recv_window: Arc<RecvWindow>,
}

impl StreamFlow {
    pub(crate) fn new() -> Self {
        Self {
            send_credit: Arc::new(SendCredit::new(DEFAULT_STREAM_WINDOW)),
            recv_window: Arc::new(RecvWindow::new(DEFAULT_STREAM_WINDOW)),
        }
    }
}

struct InteractiveGuard {
    counter: Arc<AtomicUsize>,
    active: bool,
}

impl InteractiveGuard {
    fn new(counter: Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        Self {
            counter,
            active: true,
        }
    }

    fn release(&mut self) {
        if self.active {
            self.active = false;
            self.counter.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

impl Drop for InteractiveGuard {
    fn drop(&mut self) {
        self.release();
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_target_stream(
    sid: u32,
    host: String,
    port: u16,
    mut up_rx: mpsc::Receiver<UpstreamMsg>,
    config: Arc<RelayConfig>,
    dns_cache: Arc<DnsCache>,
    hi_tx: mpsc::Sender<Frame>,
    lo_tx: mpsc::Sender<Frame>,
    streams: Arc<Mutex<HashMap<u32, StreamHandle>>>,
    active_interactive: Arc<AtomicUsize>,
    flow: StreamFlow,
) {
    let mut inter_guard = InteractiveGuard::new(active_interactive.clone());
    let addrs =
        match tokio::time::timeout(Duration::from_secs(6), dns_cache.resolve(&host, port)).await {
            Ok(Ok(a)) => a,
            _ => {
                streams.lock().await.remove(&sid);
                let _ = hi_tx
                    .send(Frame::new(FrameType::Rst, sid, Bytes::new()))
                    .await;
                return;
            }
        };

    // Enforce egress policy on every resolved address before dialing
    let target_addr = match select_allowed_addr(&addrs, &config.egress_policy) {
        Ok(addr) => addr,
        Err(_) => {
            if !config.zero_knowledge {
                warn!(%host, port, "destination blocked by egress policy");
            }
            streams.lock().await.remove(&sid);
            let _ = hi_tx
                .send(Frame::new(FrameType::Rst, sid, Bytes::new()))
                .await;
            return;
        }
    };

    let target =
        match tokio::time::timeout(Duration::from_secs(8), TcpStream::connect(target_addr)).await {
            Ok(Ok(s)) => s,
            _ => {
                streams.lock().await.remove(&sid);
                let _ = hi_tx
                    .send(Frame::new(FrameType::Rst, sid, Bytes::new()))
                    .await;
                return;
            }
        };

    let _ = tune_tcp_stream(&target, None);
    if hi_tx
        .send(Frame::new(FrameType::OpenOk, sid, Bytes::new()))
        .await
        .is_err()
    {
        streams.lock().await.remove(&sid);
        return;
    }

    let (mut t_rd, mut t_wr) = target.into_split();

    // RAII guard ensures the nested c2t pump is aborted even if run_target_stream itself is aborted.
    let grant_tx = hi_tx.clone();
    let _c2t_guard = AbortOnDrop(tokio::spawn(async move {
        while let Some(msg) = up_rx.recv().await {
            match msg {
                UpstreamMsg::Data(b) => {
                    if t_wr.write_all(&b).await.is_err() {
                        break;
                    }
                    let window = &flow.recv_window;
                    window.consume(b.len());
                    if let Some(credit) = window.grant_due(DEFAULT_STREAM_WINDOW) {
                        window.record_grant(credit);
                        let grant = Frame::window_update(sid, credit);
                        if grant_tx.send(grant).await.is_err() {
                            break;
                        }
                    }
                }
                UpstreamMsg::Fin => {
                    let _ = t_wr.shutdown().await;
                    break;
                }
            }
        }
    }));

    // Pump target -> carrier with interactive-first priority on the first 16 KiB (ServerHello + HTTP headers)
    // and cross-carrier bulk yielding while interactive streams are active so bulk transfers do not
    // bloat the aircraft's shared per-seat downlink shaper.
    let mut buf = vec![0u8; MAX_CHUNK_LEN];
    let mut sent_bytes: usize = 0;
    let mut used_lo = false;
    loop {
        if config.priority_scheduling && sent_bytes >= 32768 {
            inter_guard.release();
            if active_interactive.load(Ordering::Relaxed) > 0 {
                tokio::time::sleep(Duration::from_millis(35)).await;
            }
        }
        // Reading only with credit in hand leaves the excess with the origin, not in our memory.
        flow.send_credit.ready().await;
        match t_rd.read(&mut buf).await {
            Ok(0) => {
                let fin_tx = if config.priority_scheduling && !used_lo {
                    &hi_tx
                } else {
                    &lo_tx
                };
                let _ = fin_tx
                    .send(Frame::new(FrameType::Fin, sid, Bytes::new()))
                    .await;
                break;
            }
            Ok(n) => {
                let frame = Frame::new(FrameType::Data, sid, Bytes::copy_from_slice(&buf[..n]));
                let use_hi = config.priority_scheduling && !used_lo && sent_bytes < 16384;
                if !use_hi {
                    used_lo = true;
                }
                let tx = if use_hi { &hi_tx } else { &lo_tx };
                sent_bytes += n;
                flow.send_credit.consume(n);
                if tx.send(frame).await.is_err() {
                    break;
                }
            }
            Err(_) => {
                let _ = hi_tx
                    .send(Frame::new(FrameType::Rst, sid, Bytes::new()))
                    .await;
                break;
            }
        }
    }

    drop(_c2t_guard);
    streams.lock().await.remove(&sid);
}
