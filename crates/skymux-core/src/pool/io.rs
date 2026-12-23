use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{anyhow, Result};
use skymux_proto::{read_frame, write_frame, Frame, FrameType};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, Mutex};

use crate::carrier::{Carrier, LoadState};
use crate::stream::StreamEvent;

use super::CarrierPool;

impl CarrierPool {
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
        let (rd, wr) = tokio::io::split(stream);
        let mut rd = tokio::io::BufReader::with_capacity(256 * 1024, rd);
        let mut wr = tokio::io::BufWriter::with_capacity(256 * 1024, wr);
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
                rtt_sampled: false,
                last_rx: Instant::now(),
                pending_ping_sent: None,
                congestion_control,
            }),
            bytes_tx: self.bytes_tx.clone(),
            bytes_rx: self.bytes_rx.clone(),
            cancel_tx: Mutex::new(Some(cancel_tx)),
        });

        self.register(carrier.clone()).await;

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
        let clock = self.started_at;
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
