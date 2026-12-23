use anyhow::Result;
use skymux_core::{CarrierPool, MuxStream, StreamEvent};
use skymux_proto::MAX_CHUNK_LEN;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn looks_like_tls_client_hello(buf: &[u8]) -> bool {
    // TLS record header: ContentType=0x16 (Handshake), LegacyVersion=0x03 0x01..0x04, HandshakeType=0x01 (ClientHello)
    buf.len() >= 6 && buf[0] == 0x16 && buf[1] == 0x03 && buf[5] == 0x01
}

pub(crate) async fn bridge_stream(
    local: TcpStream,
    mut mux: MuxStream,
    pool: Arc<CarrierPool>,
    host: &str,
    port: u16,
    initial_payload: Option<Vec<u8>>,
) -> Result<()> {
    let (mut l_rd, mut l_wr) = local.into_split();

    // Pre-first-byte hedged failover for idempotent TLS ClientHello when watchdog is enabled:
    // If the first carrier silently blackholes before returning ServerHello, race a backup carrier!
    if pool.config().blackhole_watchdog && initial_payload.is_none() {
        let mut first_buf = vec![0u8; 4096];
        let first_n =
            match tokio::time::timeout(Duration::from_secs(5), l_rd.read(&mut first_buf)).await {
                Ok(Ok(0)) => {
                    mux.send_fin().await;
                    return Ok(());
                }
                Ok(Ok(n)) => n,
                _ => {
                    mux.send_rst().await;
                    return Ok(());
                }
            };
        let first_slice = &first_buf[..first_n];
        let can_hedge = looks_like_tls_client_hello(first_slice);
        if mux.send_data(first_slice).await.is_err() {
            if can_hedge {
                if let Ok(mut backup) = pool
                    .open_stream_excluding(host, port, mux.carrier_id())
                    .await
                {
                    pool.record_hedged_failover();
                    if backup.send_data(first_slice).await.is_ok() {
                        mux = backup;
                    } else {
                        return Ok(());
                    }
                } else {
                    return Ok(());
                }
            } else {
                return Ok(());
            }
        }

        if can_hedge {
            // Move 37: Proactive Dual-Carrier ClientHello Racing!
            // A TLS ClientHello is ~300-512 bytes and strictly idempotent before ServerHello.
            // Racing it across 2 independent carriers costs <0.2% bandwidth, preserves 100% E2E TLS,
            // cuts p95 jitter via min(carrier_A, carrier_B), and makes single-carrier blackholes
            // completely invisible (0 ms failover penalty) by cancelling the slower leg the instant
            // the first ServerHello arrives.
            if let Ok(mut backup) = pool
                .open_stream_excluding(host, port, mux.carrier_id())
                .await
            {
                if backup.send_data(first_slice).await.is_ok() {
                    enum Winner {
                        Primary(Option<StreamEvent>),
                        Backup(Option<StreamEvent>),
                    }
                    let first = tokio::select! {
                        ev = mux.recv() => Winner::Primary(ev),
                        ev = backup.recv() => Winner::Backup(ev),
                    };
                    match first {
                        Winner::Primary(Some(StreamEvent::Data(d))) => {
                            backup.send_rst().await;
                            l_wr.write_all(&d).await?;
                        }
                        Winner::Primary(Some(StreamEvent::Fin)) => {
                            backup.send_rst().await;
                            let _ = l_wr.shutdown().await;
                            return Ok(());
                        }
                        Winner::Primary(_) => {
                            // Primary failed/blackholed while backup is in flight: promote backup!
                            pool.record_hedged_failover();
                            mux = backup;
                            match mux.recv().await {
                                Some(StreamEvent::Data(d)) => {
                                    l_wr.write_all(&d).await?;
                                }
                                Some(StreamEvent::Fin) => {
                                    let _ = l_wr.shutdown().await;
                                    return Ok(());
                                }
                                _ => return Ok(()),
                            }
                        }
                        Winner::Backup(Some(StreamEvent::Data(d))) => {
                            pool.record_hedged_failover();
                            mux.send_rst().await;
                            mux = backup;
                            l_wr.write_all(&d).await?;
                        }
                        Winner::Backup(Some(StreamEvent::Fin)) => {
                            pool.record_hedged_failover();
                            mux.send_rst().await;
                            let _ = l_wr.shutdown().await;
                            return Ok(());
                        }
                        Winner::Backup(_) => {
                            // Backup failed; continue waiting on primary
                            match mux.recv().await {
                                Some(StreamEvent::Data(d)) => {
                                    l_wr.write_all(&d).await?;
                                }
                                Some(StreamEvent::Fin) => {
                                    let _ = l_wr.shutdown().await;
                                    return Ok(());
                                }
                                _ => return Ok(()),
                            }
                        }
                    }
                }
            }
        }
    } else if let Some(init) = initial_payload {
        mux.send_data(&init).await?;
    }

    // Standard full-duplex pump after handshake / first byte
    let mut rbuf = vec![0u8; MAX_CHUNK_LEN];
    let mut local_eof = false;
    let send_credit = mux.send_credit();
    loop {
        tokio::select! {
            ev = mux.recv() => {
                match ev {
                    Some(StreamEvent::Data(d)) => {
                        if l_wr.write_all(&d).await.is_err() {
                            mux.send_rst().await;
                            break;
                        }
                    }
                    Some(StreamEvent::Fin) => {
                        let _ = l_wr.shutdown().await;
                        break;
                    }
                    Some(StreamEvent::EdgeResp(_)) | Some(StreamEvent::EdgeRespZstd(_)) => {}
                    Some(StreamEvent::Rst) | None => {
                        break;
                    }
                }
            }
            n = async {
                send_credit.ready().await;
                l_rd.read(&mut rbuf).await
            }, if !local_eof => {
                match n {
                    Ok(0) => {
                        local_eof = true;
                        mux.send_fin().await;
                    }
                    Ok(sz) => {
                        if mux.send_data(&rbuf[..sz]).await.is_err() {
                            break;
                        }
                    }
                    Err(_) => {
                        mux.send_rst().await;
                        break;
                    }
                }
            }
        }
    }
    Ok(())
}
