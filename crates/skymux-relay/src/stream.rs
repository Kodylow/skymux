use crate::config::RelayConfig;
use crate::dns::DnsCache;
use crate::edge::select_allowed_addr;
use bytes::{Bytes, BytesMut};
use skymux_net::normalize_peer_ip;
use skymux_net::tune_tcp_stream;
use skymux_proto::flow::{RecvWindow, SendCredit};
use skymux_proto::{Frame, FrameType, DEFAULT_STREAM_WINDOW, MAX_CHUNK_LEN};
use std::collections::HashMap;
use std::io;
use std::net::IpAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::tcp::ReadHalf;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, Mutex};
use tracing::warn;

/// A stream counts as interactive until it has delivered this much.
const INTERACTIVE_BYTES: usize = 32 * 1024;
/// A small stream that has been silent this long is parked, not loading. It spans a few GEO
/// round trips, so a TLS handshake waiting on the aircraft still counts as loading.
const INTERACTIVE_IDLE: Duration = Duration::from_secs(2);
const MIN_READ_LEN: usize = 16 * 1024;

pub(crate) enum UpstreamMsg {
    Data(Bytes),
    Fin,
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

/// Counts loading streams per client address. Bulk pacing protects one seat's shared downlink,
/// so one client's browsing must not slow another client's downloads.
#[derive(Default)]
pub(crate) struct InteractiveRegistry {
    clients: StdMutex<HashMap<IpAddr, Weak<AtomicUsize>>>,
}

impl InteractiveRegistry {
    pub(crate) fn for_client(&self, ip: IpAddr) -> Arc<AtomicUsize> {
        let mut clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        let key = normalize_peer_ip(ip);
        if let Some(counter) = clients.get(&key).and_then(Weak::upgrade) {
            return counter;
        }
        // Live entries are bounded by the relay's connection cap.
        clients.retain(|_, counter| counter.strong_count() > 0);
        let counter = Arc::new(AtomicUsize::new(0));
        clients.insert(key, Arc::downgrade(&counter));
        counter
    }
}

struct InteractiveGuard {
    counter: Arc<AtomicUsize>,
    active: bool,
}

impl InteractiveGuard {
    fn new(counter: Arc<AtomicUsize>) -> Self {
        let mut guard = Self {
            counter,
            active: false,
        };
        guard.arm();
        guard
    }

    fn arm(&mut self) {
        if !self.active {
            self.active = true;
            self.counter.fetch_add(1, Ordering::Relaxed);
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

/// Read the next chunk from the origin; empty means EOF. No buffer is held while waiting, so an
/// idle stream costs no read memory.
async fn read_chunk(
    target: &ReadHalf<'_>,
    read_len: &mut usize,
    guard: &mut InteractiveGuard,
) -> io::Result<Bytes> {
    loop {
        if guard.active {
            match tokio::time::timeout(INTERACTIVE_IDLE, target.readable()).await {
                Ok(ready) => ready?,
                Err(_) => {
                    guard.release();
                    continue;
                }
            }
        } else {
            target.readable().await?;
        }
        let mut buf = BytesMut::with_capacity(*read_len);
        match target.try_read_buf(&mut buf) {
            Ok(n) if n >= *read_len => {
                *read_len = (*read_len * 2).min(MAX_CHUNK_LEN);
                return Ok(buf.freeze());
            }
            // A queued frame must not pin a mostly empty buffer.
            Ok(n) if n < *read_len / 2 => {
                *read_len = (*read_len / 2).max(MIN_READ_LEN);
                return Ok(Bytes::copy_from_slice(&buf));
            }
            Ok(_) => return Ok(buf.freeze()),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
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

    let mut target =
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

    let (t_rd, mut t_wr) = target.split();

    let grant_tx = hi_tx.clone();
    // Pump carrier -> target. Finishing (FIN or a dead origin) only closes this direction.
    let upload = async move {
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
    };

    // Pump target -> carrier with interactive-first priority on the first 16 KiB (ServerHello + HTTP headers)
    // and cross-carrier bulk yielding while interactive streams are active so bulk transfers do not
    // bloat the aircraft's shared per-seat downlink shaper.
    let download = async {
        let mut read_len = MIN_READ_LEN;
        let mut sent_bytes: usize = 0;
        let mut used_lo = false;
        loop {
            if config.priority_scheduling && sent_bytes >= INTERACTIVE_BYTES {
                inter_guard.release();
                if active_interactive.load(Ordering::Relaxed) > 0 {
                    tokio::time::sleep(Duration::from_millis(35)).await;
                }
            }
            // Reading only with credit in hand leaves the excess with the origin, not in our memory.
            flow.send_credit.ready().await;
            match read_chunk(&t_rd, &mut read_len, &mut inter_guard).await {
                Ok(chunk) if chunk.is_empty() => {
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
                Ok(chunk) => {
                    if sent_bytes < INTERACTIVE_BYTES {
                        inter_guard.arm();
                    }
                    let n = chunk.len();
                    let frame = Frame::new(FrameType::Data, sid, chunk);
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
    };

    // Both directions share this task; the stream ends when the origin's side does.
    tokio::select! {
        () = download => {}
        () = async { upload.await; std::future::pending().await } => {}
    }
    streams.lock().await.remove(&sid);
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn interactive_load_is_shared_per_client_and_forgotten_after_disconnect() {
        let registry = InteractiveRegistry::default();
        let a: IpAddr = "203.0.113.1".parse().unwrap();
        let b: IpAddr = "203.0.113.2".parse().unwrap();

        let first = registry.for_client(a);
        let _loading = InteractiveGuard::new(registry.for_client(a));
        assert_eq!(first.load(Ordering::Relaxed), 1);
        assert_eq!(registry.for_client(b).load(Ordering::Relaxed), 0);

        drop((first, _loading));
        let _b = registry.for_client(b);
        assert_eq!(registry.clients.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn silent_stream_stops_counting_as_interactive_but_still_delivers() {
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut target = TcpStream::connect(origin.local_addr().unwrap())
            .await
            .unwrap();
        let (mut sock, _) = origin.accept().await.unwrap();

        let load = Arc::new(AtomicUsize::new(0));
        let mut guard = InteractiveGuard::new(load.clone());
        assert_eq!(load.load(Ordering::Relaxed), 1);

        let (rd, _wr) = target.split();
        let mut read_len = MIN_READ_LEN;
        let (chunk, ()) = tokio::join!(read_chunk(&rd, &mut read_len, &mut guard), async {
            tokio::time::sleep(INTERACTIVE_IDLE + Duration::from_millis(300)).await;
            assert_eq!(load.load(Ordering::Relaxed), 0);
            sock.write_all(b"late").await.unwrap();
        });
        assert_eq!(&chunk.unwrap()[..], b"late");

        drop(sock);
        let eof = read_chunk(&rd, &mut read_len, &mut guard).await.unwrap();
        assert!(eof.is_empty());
    }
}
