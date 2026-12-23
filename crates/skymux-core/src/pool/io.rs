use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Result};
use skymux_proto::{tune_tcp_stream, write_frames, Frame, FrameReader, FrameType, MAX_CHUNK_LEN};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio::time::Instant;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderValue, Uri};
use tracing::info;
use zeroize::Zeroize;

use crate::carrier::{Carrier, LoadState};
use crate::config::{is_ws_url, validate_ws_transport_security};
use crate::stream::StreamEvent;
use crate::ws_io::WsIo;

use super::CarrierPool;

/// Read-ahead between the socket and the decoder above it. Without it, tungstenite makes one system
/// call per 4 KiB, and rustls about one per 16 KiB record.
const SOCKET_READ_BUFFER: usize = 256 * 1024;
const MAX_BATCH_FRAMES: usize = 64;

async fn dial_ws_relay(uri: &Uri) -> Result<TcpStream> {
    let host = uri.host().ok_or_else(|| anyhow!("relay URL has no host"))?;
    let default_port = if uri.scheme_str() == Some("wss") {
        443
    } else {
        80
    };
    let port = uri.port_u16().unwrap_or(default_port);
    Ok(TcpStream::connect(format!("{host}:{port}")).await?)
}

impl CarrierPool {
    pub(super) async fn run_single_carrier(
        &self,
        idx: usize,
        connector: Option<&TlsConnector>,
    ) -> Result<()> {
        #[cfg(feature = "quic")]
        if let Some(res) = self.run_quic_carrier(idx).await {
            return res;
        }
        let t0 = Instant::now();
        if is_ws_url(&self.config.relay_addr) {
            validate_ws_transport_security(&self.config)?;
            let mut req = self.config.relay_addr.as_str().into_client_request()?;
            if let Some(ref token) = self.config.auth_token {
                let mut bearer = format!("Bearer {token}");
                let hv = HeaderValue::from_str(&bearer);
                bearer.zeroize();
                req.headers_mut().insert("Authorization", hv?);
            }
            let tls = self
                .tls_config
                .clone()
                .map(tokio_tungstenite::Connector::Rustls);
            let ws = tokio::time::timeout(Duration::from_secs(12), async {
                let tcp = dial_ws_relay(req.uri()).await?;
                tune_tcp_stream(&tcp, self.config.mss);
                let tcp = BufReader::with_capacity(SOCKET_READ_BUFFER, tcp);
                let (ws, _) =
                    tokio_tungstenite::client_async_tls_with_config(req, tcp, None, tls).await?;
                anyhow::Ok(ws)
            })
            .await??;
            let initial_rtt = (t0.elapsed().as_secs_f64() * 1000.0 / 2.0).clamp(10.0, 2000.0);
            return self
                .run_carrier_io(idx, WsIo::new(ws), initial_rtt, "wss-tls13".to_string())
                .await;
        }

        let connector = connector.ok_or_else(|| anyhow!("missing mTLS client config"))?;
        let tcp = tokio::time::timeout(
            Duration::from_secs(10),
            TcpStream::connect(&self.config.relay_addr),
        )
        .await??;
        let tune = tune_tcp_stream(&tcp, self.config.mss);
        let tcp = BufReader::with_capacity(SOCKET_READ_BUFFER, tcp);
        let tls = tokio::time::timeout(
            Duration::from_secs(10),
            connector.connect(self.server_name.clone(), tcp),
        )
        .await??;
        // TCP SYN+ACK + TLS 1.3 handshake is ~2 RTTs
        let initial_rtt = (t0.elapsed().as_secs_f64() * 1000.0 / 2.0).clamp(10.0, 2000.0);
        self.run_carrier_io(idx, tls, initial_rtt, tune.congestion_control)
            .await
    }

    pub(super) async fn run_carrier_io<S>(
        &self,
        idx: usize,
        stream: S,
        initial_rtt: f64,
        congestion_control: String,
    ) -> Result<()>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (rd, mut wr) = tokio::io::split(stream);
        let mut rd = FrameReader::new(rd);
        wr.write_all(skymux_proto::PROTO_MAGIC).await?;
        wr.flush().await?;

        let (hi_tx, mut hi_rx) = mpsc::channel::<Frame>(256);
        let (lo_tx, mut lo_rx) = mpsc::channel::<Frame>(256);
        let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();

        let carrier = Arc::new(Carrier {
            id: idx,
            alive: AtomicBool::new(true),
            healthy: AtomicBool::new(true),
            next_sid: AtomicU32::new(1),
            inflight_opens: AtomicU32::new(0),
            hi_tx,
            lo_tx,
            priority_scheduling: self.config.priority_scheduling,
            streams: Mutex::new(HashMap::new()),
            load: Mutex::new(LoadState {
                bytes: 0.0,
                ts: Instant::now(),
                ewma_rtt_ms: initial_rtt,
                last_rx: Instant::now(),
                pending_ping_sent: None,
                congestion_control,
            }),
            unsettled_bytes: AtomicU64::new(0),
            bytes_tx: self.bytes_tx.clone(),
            bytes_rx: self.bytes_rx.clone(),
            activity: self.activity.clone(),
            cancel_tx: Mutex::new(Some(cancel_tx)),
        });

        self.carriers.write().await.insert(idx, carrier.clone());
        info!(carrier = idx, rtt_ms = initial_rtt as u64, "carrier ready");

        let prio = self.config.priority_scheduling;
        let c_wr = carrier.clone();
        let writer_task = tokio::spawn(async move {
            let mut batch = Vec::with_capacity(MAX_BATCH_FRAMES);
            loop {
                let frame = if prio {
                    // Strict biased priority: hi_rx is bounded to control + first 8 KiB per stream,
                    // so draining hi_rx before lo_rx never starves bulk and mathematically guarantees
                    // a one-way hi_tx -> lo_tx transition preserves per-stream FIFO ordering.
                    tokio::select! {
                        biased;
                        Some(f) = hi_rx.recv() => f,
                        Some(f) = lo_rx.recv() => f,
                        else => break,
                    }
                } else {
                    tokio::select! {
                        Some(f) = lo_rx.recv() => f,
                        Some(f) = hi_rx.recv() => f,
                        else => break,
                    }
                };
                // Send whatever else is already queued along with it, up to a size that a frame
                // arriving on hi_rx meanwhile can afford to wait for.
                let mut batch_len = frame.payload.len();
                batch.push(frame);
                while batch_len < MAX_CHUNK_LEN && batch.len() < MAX_BATCH_FRAMES {
                    let next = if prio {
                        hi_rx.try_recv().or_else(|_| lo_rx.try_recv())
                    } else {
                        lo_rx.try_recv().or_else(|_| hi_rx.try_recv())
                    };
                    let Ok(next) = next else { break };
                    batch_len += next.payload.len();
                    batch.push(next);
                }
                if write_frames(&mut wr, &batch).await.is_err() || wr.flush().await.is_err() {
                    break;
                }
                batch.clear();
                drop(c_wr.settle_load().await);
            }
        });

        let c_rd = carrier.clone();
        let reader_fut = async move {
            let mut unsettled = 0;
            loop {
                let frame = rd.read_frame().await?;
                let n = frame.payload.len() + skymux_proto::HEADER_LEN;
                c_rd.count_received(n);
                unsettled += n;
                if unsettled >= MAX_CHUNK_LEN || !rd.has_buffered_frame() {
                    unsettled = 0;
                    let mut st = c_rd.settle_load().await;
                    st.last_rx = st.ts;
                }

                match frame.frame_type {
                    FrameType::Pong => {
                        let mut st = c_rd.load.lock().await;
                        st.pending_ping_sent = None;
                        if frame.payload.len() == 16 {
                            let ts_ms =
                                u64::from_be_bytes(frame.payload[8..16].try_into().unwrap());
                            let now_ms = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_millis() as u64;
                            if now_ms >= ts_ms {
                                let sample = (now_ms - ts_ms) as f64;
                                st.ewma_rtt_ms = 0.7 * st.ewma_rtt_ms + 0.3 * sample;
                            }
                        }
                    }
                    FrameType::OpenOk => {
                        let mut streams = c_rd.streams.lock().await;
                        if let Some(entry) = streams.get_mut(&frame.stream_id) {
                            if let Some(ok_tx) = entry.open_ok.take() {
                                let _ = ok_tx.send(true);
                            }
                        }
                    }
                    FrameType::Data => {
                        c_rd.activity.record_traffic();
                        let rx_tx = {
                            let mut streams = c_rd.streams.lock().await;
                            if let Some(entry) = streams.get_mut(&frame.stream_id) {
                                if !entry.got_first_byte {
                                    entry.got_first_byte = true;
                                    let _ = c_rd.inflight_opens.fetch_update(
                                        Ordering::Relaxed,
                                        Ordering::Relaxed,
                                        |v| Some(v.saturating_sub(1)),
                                    );
                                }
                                Some(entry.rx_tx.clone())
                            } else {
                                None
                            }
                        };
                        if let Some(tx) = rx_tx {
                            let _ = tx.send(StreamEvent::Data(frame.payload)).await;
                        }
                    }
                    FrameType::Fin => {
                        let rx_tx = {
                            let streams = c_rd.streams.lock().await;
                            streams.get(&frame.stream_id).map(|e| e.rx_tx.clone())
                        };
                        if let Some(tx) = rx_tx {
                            let _ = tx.send(StreamEvent::Fin).await;
                        }
                    }
                    FrameType::EdgeResp | FrameType::EdgeRespZstd => {
                        let entry = c_rd.streams.lock().await.remove(&frame.stream_id);
                        if let Some(e) = entry {
                            if !e.got_first_byte {
                                let _ = c_rd.inflight_opens.fetch_update(
                                    Ordering::Relaxed,
                                    Ordering::Relaxed,
                                    |v| Some(v.saturating_sub(1)),
                                );
                            }
                            let ev = if frame.frame_type == FrameType::EdgeRespZstd {
                                StreamEvent::EdgeRespZstd(frame.payload)
                            } else {
                                StreamEvent::EdgeResp(frame.payload)
                            };
                            let _ = e.rx_tx.send(ev).await;
                        }
                    }
                    FrameType::Rst => {
                        let entry = c_rd.streams.lock().await.remove(&frame.stream_id);
                        if let Some(mut e) = entry {
                            if !e.got_first_byte {
                                let _ = c_rd.inflight_opens.fetch_update(
                                    Ordering::Relaxed,
                                    Ordering::Relaxed,
                                    |v| Some(v.saturating_sub(1)),
                                );
                            }
                            if let Some(ok_tx) = e.open_ok.take() {
                                let _ = ok_tx.send(false);
                            }
                            let _ = e.rx_tx.try_send(StreamEvent::Rst);
                        }
                    }
                    _ => {}
                }
            }
            #[allow(unreachable_code)]
            Ok::<(), anyhow::Error>(())
        };

        let result = tokio::select! {
            r = reader_fut => r,
            _ = &mut cancel_rx => Err(anyhow!("carrier evicted by watchdog")),
        };

        writer_task.abort();
        carrier.mark_dead().await;
        result
    }
}
