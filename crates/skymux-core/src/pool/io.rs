use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::{anyhow, Result};
use skymux_proto::{write_frames, Frame, FrameReader, FrameType, SendQueue, MAX_CHUNK_LEN};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio::time::Instant;

use crate::carrier::{Carrier, LoadState};
use crate::stream::StreamEvent;

use super::CarrierPool;

const MAX_BATCH_FRAMES: usize = 64;

impl CarrierPool {
    pub(super) async fn run_carrier_io<S>(
        &self,
        idx: usize,
        stream: S,
        initial_rtt: f64,
        congestion_control: String,
        send_queue: SendQueue,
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
                rtt_var_ms: initial_rtt / 2.0,
                rtt_sampled: false,
                acked_bytes: 0,
                last_rx: Instant::now(),
                pending_ping_sent: None,
                congestion_control,
            }),
            unsettled_bytes: AtomicU64::new(0),
            bytes_tx: self.bytes_tx.clone(),
            bytes_rx: self.bytes_rx.clone(),
            activity: self.activity.clone(),
            written_bytes: AtomicU64::new(0),
            send_queue: std::sync::Mutex::new(Some(send_queue)),
            cancel_tx: Mutex::new(Some(cancel_tx)),
        });

        self.register(carrier.clone()).await;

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
                let written: usize = batch
                    .iter()
                    .map(|f| f.payload.len() + skymux_proto::HEADER_LEN)
                    .sum();
                c_wr.written_bytes
                    .fetch_add(written as u64, Ordering::Relaxed);
                batch.clear();
                drop(c_wr.settle_load().await);
            }
        });

        let c_rd = carrier.clone();
        let clock = self.started_at;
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
                            let now_ms = clock.elapsed().as_millis() as u64;
                            if now_ms >= ts_ms {
                                st.record_rtt_sample((now_ms - ts_ms) as f64);
                                drop(st);
                                self.relay_answered();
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
        self.retire(&carrier).await;
        result
    }
}
