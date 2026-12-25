use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use skymux_net::SendQueue;
use skymux_proto::calls::CallPath;
use skymux_proto::{
    write_frames, Frame, FrameReader, FrameType, Join, Network, HEADER_LEN, MAX_CHUNK_LEN,
};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{oneshot, Mutex};
use tokio::time::Instant;
use tracing::warn;

use crate::carrier::{Carrier, LoadState};
use crate::stream::StreamEvent;

use super::state::CarrierPool;

/// Whether a website sees it, so that an answer takes longer than the relay's own.
fn reaches_site(frame: FrameType) -> bool {
    use FrameType::{Data, EdgeReq, ExpressReq, Fin, Open};
    matches!(frame, Open | Data | Fin | EdgeReq | ExpressReq)
}

impl CarrierPool {
    pub(super) async fn run_carrier_io<S>(
        self: &Arc<Self>,
        idx: usize,
        stream: S,
        initial_rtt: f64,
        congestion_control: String,
        send_queue: SendQueue,
        let_in: Arc<AtomicBool>,
    ) -> Result<()>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (rd, mut wr) = tokio::io::split(stream);
        let mut rd = FrameReader::new(rd);
        let network = self.network_of(idx);
        let mut extra = self.extra.subscribe();
        if network == Network::Extra && extra.borrow_and_update().is_none() {
            return Err(anyhow!("the second network was turned off"));
        }
        if network == Network::Main {
            self.width
                .trip(Duration::from_secs_f64(initial_rtt / 1000.0));
        }
        let join = Join {
            session: self.session(),
            lane: self.next_lane.fetch_add(1, Ordering::Relaxed),
            known: self.session_known.load(Ordering::Relaxed),
            network,
        };
        wr.write_all(skymux_proto::PROTO_MAGIC).await?;
        write_frames(&mut wr, &[Frame::join(join)]).await?;
        wr.flush().await?;
        let (lane, outbox) = (join.lane, self.streams.outbox.clone());
        outbox.open_lane(lane, network);
        let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();

        let carrier = Arc::new(Carrier {
            id: idx,
            alive: AtomicBool::new(true),
            healthy: AtomicBool::new(true),
            let_in,
            lane,
            network,
            outbox: outbox.clone(),
            edge_requests: Mutex::default(),
            load: Mutex::new(LoadState {
                ewma_rtt_ms: initial_rtt,
                rtt_var_ms: initial_rtt / 2.0,
                rtt_sampled: false,
                acked_bytes: 0,
                last_acked: Instant::now(),
                last_rx: Instant::now(),
                pending_ping_sent: None,
                last_ping: Instant::now(),
                congestion_control,
            }),
            written_bytes: AtomicU64::new(0),
            send_queue: std::sync::Mutex::new(Some(send_queue)),
            cancel_tx: Mutex::new(Some(cancel_tx)),
        });

        self.register(carrier.clone()).await;

        let c_wr = carrier.clone();
        let out = outbox.clone();
        let (pool, activity) = (self.clone(), self.activity.clone());
        let mut writer_task = tokio::spawn(async move {
            let mut batch = Vec::new();
            while out.next(lane, &mut batch).await {
                if batch.iter().any(|f| f.frame_type != FrameType::Ping) {
                    activity.record_traffic();
                }
                if write_frames(&mut wr, &batch).await.is_err() || wr.flush().await.is_err() {
                    break;
                }
                if network == Network::Main {
                    let from_site = batch.iter().any(|f| reaches_site(f.frame_type));
                    // Until it is known, take it for a satellite's.
                    let rtt = pool
                        .streams
                        .main_rtt()
                        .unwrap_or(std::time::Duration::from_millis(600));
                    pool.radio.expect_answer(rtt, from_site);
                }
                let written: usize = batch.iter().map(|f| f.payload.len() + HEADER_LEN).sum();
                pool.bytes_tx.fetch_add(written as u64, Ordering::Relaxed);
                pool.count_use(network, written);
                c_wr.written_bytes
                    .fetch_add(written as u64, Ordering::Relaxed);
                batch.clear();
            }
        });

        let c_rd = carrier.clone();
        let clock = self.started_at;
        let reader_fut = async move {
            let mut unsettled = 0;
            loop {
                let frame = rd.read_frame().await?;
                let n = frame.payload.len() + HEADER_LEN;
                self.bytes_rx.fetch_add(n as u64, Ordering::Relaxed);
                self.count_use(network, n);
                unsettled += n;
                if network == Network::Main {
                    self.radio.used();
                    self.width.arrived(n);
                }
                if unsettled >= MAX_CHUNK_LEN || !rd.has_buffered_frame() {
                    unsettled = 0;
                    c_rd.load.lock().await.last_rx = Instant::now();
                }
                outbox.count_received(lane, &frame);

                match frame.frame_type {
                    FrameType::Ack => outbox.acknowledge(&frame),
                    FrameType::LaneClosed => outbox.lane_closed(frame.stream_id, frame.offset),
                    FrameType::LaneStalled => outbox.lane_stalled(frame.stream_id, frame.offset),
                    FrameType::WindowUpdate => {
                        if let Some(stream) = self.streams.get(frame.stream_id) {
                            stream.send.allow(frame.offset);
                        }
                    }
                    FrameType::CallPath => {
                        if let Ok(path) = CallPath::parse(&frame.payload) {
                            self.use_call_path(path).await;
                        }
                    }
                    FrameType::Lesson => {
                        self.lessons.send_replace(frame.payload);
                    }
                    FrameType::SessionLost => {
                        self.start_new_session(join.session, "the relay restarted")
                            .await;
                        return Err(anyhow!("the relay restarted"));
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
                        // An answer from before a long sleep says nothing about the new session.
                        if join.session == self.session() {
                            self.session_known.store(true, Ordering::Relaxed);
                        }
                        // Calls take the main network, so only an answer there says it works.
                        if network == Network::Main {
                            self.resume_calls().await;
                        }
                        let mut st = c_rd.load.lock().await;
                        st.pending_ping_sent = None;
                        if frame.payload.len() == 16 {
                            let ts_ms =
                                u64::from_be_bytes(frame.payload[8..16].try_into().unwrap());
                            let now_ms = clock.elapsed().as_millis() as u64;
                            if now_ms >= ts_ms {
                                let sample = now_ms - ts_ms;
                                self.streams.note_rtt(network, sample);
                                st.record_rtt_sample(sample as f64);
                                drop(st);
                                self.relay_answered();
                            }
                        }
                    }
                    FrameType::OpenOk => {
                        if let Some(stream) = self.streams.get(frame.stream_id) {
                            stream.set_opened(true);
                        }
                    }
                    FrameType::Data | FrameType::Fin => {
                        self.activity.record_traffic();
                        let id = frame.stream_id;
                        let Some(stream) = self.streams.get(id) else {
                            continue;
                        };
                        // The confirmation may still be on its way over another carrier.
                        stream.set_opened(true);
                        skymux_proto::trace::note(format_args!(
                            "D {id} {} {}",
                            frame.offset,
                            frame.payload.len()
                        ));
                        let taken = if frame.frame_type == FrameType::Data {
                            stream.recv.data(frame.offset, frame.payload)
                        } else {
                            stream.recv.fin(frame.offset)
                        };
                        if taken.is_err() {
                            // The relay ignored the limit. End this stream, not the carrier.
                            self.streams.reset(id);
                            outbox.send(Frame::rst(id));
                        }
                    }
                    FrameType::EdgeResp | FrameType::EdgeRespZstd => {
                        let waiting = c_rd.edge_requests.lock().await.remove(&frame.stream_id);
                        if let Some(waiting) = waiting {
                            let ev = if frame.frame_type == FrameType::EdgeRespZstd {
                                StreamEvent::EdgeRespZstd(frame.payload)
                            } else {
                                StreamEvent::EdgeResp(frame.payload)
                            };
                            let _ = waiting.send(ev).await;
                        }
                    }
                    FrameType::Rst => {
                        if frame.is_refusal() {
                            if let Some(stream) = self.streams.get(frame.stream_id) {
                                stream.set_opened(false);
                            }
                        }
                        self.streams.reset(frame.stream_id);
                        let waiting = c_rd.edge_requests.lock().await.remove(&frame.stream_id);
                        if let Some(waiting) = waiting {
                            let _ = waiting.try_send(StreamEvent::Rst);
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
            _ = &mut writer_task => Err(anyhow!("carrier connection broke")),
            _ = &mut cancel_rx => Err(anyhow!("carrier evicted by watchdog")),
            _ = extra.changed(), if network == Network::Extra => {
                Err(anyhow!("the second network was turned off"))
            }
        };

        writer_task.abort();
        self.retire(&carrier).await;
        result
    }
}
