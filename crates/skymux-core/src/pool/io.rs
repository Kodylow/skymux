use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Result};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use skymux_proto::{read_frame, tune_tcp_stream, write_frame, Frame, FrameType, BULK_QUEUE_FRAMES};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;
use tracing::{info, warn};
use zeroize::Zeroize;

use crate::carrier::{Carrier, LoadState};
use crate::config::{is_ws_url, validate_ws_transport_security};
use crate::stream::StreamEvent;

use super::CarrierPool;

impl CarrierPool {
    pub(super) async fn run_single_carrier(
        &self,
        idx: usize,
        connector: Option<&TlsConnector>,
    ) -> Result<()> {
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
            let (ws, _) = if let Some(ref pinned_tls) = self.tls_config {
                let ws_connector = tokio_tungstenite::Connector::Rustls(pinned_tls.clone());
                tokio::time::timeout(
                    Duration::from_secs(12),
                    tokio_tungstenite::connect_async_tls_with_config(
                        req,
                        None,
                        false,
                        Some(ws_connector),
                    ),
                )
                .await??
            } else {
                tokio::time::timeout(
                    Duration::from_secs(12),
                    tokio_tungstenite::connect_async(req),
                )
                .await??
            };
            let initial_rtt = (t0.elapsed().as_secs_f64() * 1000.0 / 2.0).clamp(10.0, 2000.0);
            let (mut ws_tx, mut ws_rx) = ws.split();
            let (client_io, bridge_io) = tokio::io::duplex(512 * 1024);
            let (mut b_rd, mut b_wr) = tokio::io::split(bridge_io);
            let pump_out = tokio::spawn(async move {
                let mut buf = vec![0u8; 64 * 1024];
                while let Ok(n) = b_rd.read(&mut buf).await {
                    if n == 0 {
                        let _ = ws_tx.send(Message::Close(None)).await;
                        break;
                    }
                    if ws_tx
                        .send(Message::Binary(buf[..n].to_vec()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            });
            let pump_in = tokio::spawn(async move {
                while let Some(Ok(msg)) = ws_rx.next().await {
                    match msg {
                        Message::Binary(data) => {
                            if b_wr.write_all(&data).await.is_err() {
                                break;
                            }
                        }
                        Message::Close(_) => break,
                        _ => {}
                    }
                }
                let _ = b_wr.shutdown().await;
            });
            let res = self
                .run_carrier_io(idx, client_io, initial_rtt, "wss-tls13".to_string())
                .await;
            pump_out.abort();
            pump_in.abort();
            return res;
        }

        let connector = connector.ok_or_else(|| anyhow!("missing mTLS client config"))?;
        let tcp = tokio::time::timeout(
            Duration::from_secs(10),
            TcpStream::connect(&self.config.relay_addr),
        )
        .await??;
        let tune = tune_tcp_stream(&tcp, self.config.mss);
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

    async fn run_carrier_io<S>(
        &self,
        idx: usize,
        stream: S,
        initial_rtt: f64,
        congestion_control: String,
    ) -> Result<()>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (rd, wr) = tokio::io::split(stream);
        let mut rd = tokio::io::BufReader::with_capacity(256 * 1024, rd);
        let mut wr = tokio::io::BufWriter::with_capacity(256 * 1024, wr);
        wr.write_all(skymux_proto::PROTO_MAGIC).await?;
        wr.flush().await?;

        let (hi_tx, mut hi_rx) = mpsc::channel::<Frame>(256);
        let (lo_tx, mut lo_rx) = mpsc::channel::<Frame>(BULK_QUEUE_FRAMES);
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
            min_rtt_ms: AtomicU32::new(initial_rtt as u32),
            load: Mutex::new(LoadState {
                bytes: 0.0,
                ts: Instant::now(),
                ewma_rtt_ms: initial_rtt,
                last_rx: Instant::now(),
                pending_ping_sent: None,
                congestion_control,
            }),
            bytes_tx: self.bytes_tx.clone(),
            bytes_rx: self.bytes_rx.clone(),
            cancel_tx: Mutex::new(Some(cancel_tx)),
        });

        self.carriers.write().await.insert(idx, carrier.clone());
        info!(carrier = idx, rtt_ms = initial_rtt as u64, "carrier ready");

        let prio = self.config.priority_scheduling;
        let writer_task = tokio::spawn(async move {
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
                if write_frame(&mut wr, &frame).await.is_err() {
                    break;
                }
                // Drain any immediately queued frames into BufWriter before flushing
                let mut coalesced = 0;
                while coalesced < 32 {
                    let next = if prio {
                        hi_rx.try_recv().ok().or_else(|| lo_rx.try_recv().ok())
                    } else {
                        lo_rx.try_recv().ok().or_else(|| hi_rx.try_recv().ok())
                    };
                    match next {
                        Some(nf) => {
                            if write_frame(&mut wr, &nf).await.is_err() {
                                return;
                            }
                            coalesced += 1;
                        }
                        None => break,
                    }
                }
                if wr.flush().await.is_err() {
                    break;
                }
            }
        });

        let c_rd = carrier.clone();
        let reader_fut = async move {
            loop {
                let frame = read_frame(&mut rd).await?;
                let n = frame.payload.len() + skymux_proto::HEADER_LEN;
                c_rd.record_load(n).await;
                c_rd.bytes_rx.fetch_add(n as u64, Ordering::Relaxed);
                {
                    let mut st = c_rd.load.lock().await;
                    st.last_rx = Instant::now();
                }

                match frame.frame_type {
                    FrameType::WindowUpdate => {
                        if let Some(credit) = Frame::parse_window_update(&frame.payload) {
                            if let Some(entry) = c_rd.streams.lock().await.get(&frame.stream_id) {
                                entry.send_credit.grant(credit);
                            }
                        }
                    }
                    FrameType::WrongVersion => {
                        let version = &frame.payload[..frame.payload.len().min(8)];
                        let relay = version.escape_ascii().to_string();
                        let ours = String::from_utf8_lossy(skymux_proto::PROTO_MAGIC);
                        warn!(%relay, client = %ours, "relay and app versions do not match");
                        return Err(anyhow!(
                            "relay speaks protocol {relay} but this app speaks {ours}: \
                             update both to the same Skymux version"
                        ));
                    }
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
                                c_rd.min_rtt_ms.fetch_min(sample as u32, Ordering::Relaxed);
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
                        let mut streams = c_rd.streams.lock().await;
                        let Some(entry) = streams.get_mut(&frame.stream_id) else {
                            continue;
                        };
                        if !entry.got_first_byte {
                            entry.got_first_byte = true;
                            let _ = c_rd.inflight_opens.fetch_update(
                                Ordering::Relaxed,
                                Ordering::Relaxed,
                                |v| Some(v.saturating_sub(1)),
                            );
                        }
                        let within_window = entry.recv_window.receive(frame.payload.len());
                        let queued = entry.rx_tx.try_send(StreamEvent::Data(frame.payload));
                        if !within_window || matches!(queued, Err(TrySendError::Full(_))) {
                            // The relay ignored its credit. End this stream, not the carrier.
                            if let Some(entry) = streams.remove(&frame.stream_id) {
                                let _ = entry.rx_tx.try_send(StreamEvent::Rst);
                            }
                            let rst = Frame::new(FrameType::Rst, frame.stream_id, Bytes::new());
                            let _ = c_rd.hi_tx.try_send(rst);
                        }
                    }
                    FrameType::Fin => {
                        if let Some(entry) = c_rd.streams.lock().await.get(&frame.stream_id) {
                            let _ = entry.rx_tx.try_send(StreamEvent::Fin);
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
