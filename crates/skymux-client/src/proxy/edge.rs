use crate::auth::ProxyAuth;
use crate::cache::{CacheMode, EdgeCache, Fetch, FetchLead, Lookup, StoredResponse};
use crate::proxy::{
    read_bounded_http_head, HTTP_407_PROXY_AUTH_REQUIRED, MAX_PROXY_HEADER_COUNT,
    MAX_PROXY_HEADER_LINE_BYTES, PROXY_HEADER_LINE_TIMEOUT,
};
use anyhow::{anyhow, Result};
use bytes::Bytes;
use skymux_core::{CarrierPool, StreamEvent};
use skymux_proto::EdgeRequest;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tracing::debug;

const EDGE_RESPONSE_TIMEOUT: Duration = Duration::from_secs(12);

/// Wait for the response on one carrier. `None` means that carrier will not deliver one.
async fn edge_response(mut rx: mpsc::Receiver<StreamEvent>) -> Option<StreamEvent> {
    match tokio::time::timeout(EDGE_RESPONSE_TIMEOUT, rx.recv()).await {
        Ok(Some(StreamEvent::Rst)) | Ok(None) | Err(_) => None,
        Ok(event) => event,
    }
}

/// Time after which a silent carrier is suspect: comfortably longer than a normal exchange, since
/// asking twice makes the satellite link carry the whole response twice.
async fn hedge_delay(pool: &CarrierPool) -> Duration {
    let rtt = Duration::from_secs_f64(pool.avg_rtt_ms().await.max(0.0) / 1000.0);
    (rtt.mul_f64(1.5) + Duration::from_millis(300))
        .clamp(Duration::from_millis(400), Duration::from_secs(3))
}

async fn fetch_edge_over_pool(
    pool: &Arc<CarrierPool>,
    edge_req: &EdgeRequest,
    idempotent: bool,
) -> Result<Option<Bytes>> {
    let payload = Bytes::from(serde_json::to_vec(edge_req)?);
    let (first_carrier, rx) = pool.send_edge_request(payload.clone(), None).await?;
    let first = edge_response(rx);
    tokio::pin!(first);
    let ev = if idempotent && pool.config().blackhole_watchdog {
        match tokio::time::timeout(hedge_delay(pool).await, &mut first).await {
            Ok(Some(ev)) => Some(ev),
            // Late, or the carrier failed: race a second carrier against whatever is left.
            outcome => {
                let first_pending = outcome.is_err();
                match pool.send_edge_request(payload, Some(first_carrier)).await {
                    Ok((_, rx)) => {
                        let second = edge_response(rx);
                        tokio::pin!(second);
                        let (ev, from_second) = tokio::select! {
                            ev = &mut first, if first_pending => match ev {
                                Some(ev) => (Some(ev), false),
                                None => (second.await, true),
                            },
                            ev = &mut second => match ev {
                                None if first_pending => (first.await, false),
                                ev => (ev, true),
                            },
                        };
                        if from_second && ev.is_some() {
                            pool.record_hedged_failover();
                        }
                        ev
                    }
                    Err(_) if first_pending => first.await,
                    Err(_) => None,
                }
            }
        }
    } else {
        first.await
    };

    match ev {
        Some(StreamEvent::EdgeRespZstd(compressed)) => {
            let wire_len = compressed.len() as u64;
            let raw = zstd::bulk::decompress(&compressed, 8 * 1024 * 1024)
                .map_err(|e| anyhow!("zstd decompress failed: {e}"))?;
            pool.record_edge_compression(raw.len() as u64, wire_len);
            Ok(Some(Bytes::from(raw)))
        }
        Some(StreamEvent::EdgeResp(raw)) => {
            pool.record_edge_compression(raw.len() as u64, raw.len() as u64);
            Ok(Some(raw))
        }
        _ => Ok(None),
    }
}

fn status_code(raw: &[u8]) -> u16 {
    // "HTTP/1.1 200": the code always starts at byte 9.
    raw.get(9..12)
        .and_then(|code| std::str::from_utf8(code).ok())
        .and_then(|code| code.parse().ok())
        .unwrap_or(0)
}

/// Fetch a cacheable request, asking only for changes when a `stored` copy exists, and update the
/// cache. Returns the response as buffers to write in order, or `None` if there is none.
async fn fetch_and_store(
    pool: &Arc<CarrierPool>,
    cache: &EdgeCache,
    mut req: EdgeRequest,
    stored: Option<StoredResponse>,
    lead: Option<FetchLead>,
) -> Option<(Bytes, Bytes)> {
    let headers = req.headers.clone();
    let conditional = stored
        .as_ref()
        .is_some_and(|s| s.make_conditional(&mut req.headers));
    let fetched = fetch_edge_over_pool(pool, &req, true).await;
    let mut raw = match fetched {
        Ok(Some(raw)) if status_code(&raw) < 500 => raw,
        failed => {
            // The origin or the link is down: an old copy beats an error page, if allowed.
            if let Some(stored) = stored.filter(StoredResponse::serve_on_error) {
                return Some(stored.wire_parts());
            }
            return match failed {
                Ok(raw) => raw.map(|raw| (Bytes::new(), raw)),
                Err(e) => {
                    debug!(error = %e, "edge request failed");
                    None
                }
            };
        }
    };
    if conditional && status_code(&raw) == 304 {
        if let Some(refreshed) = stored.and_then(|s| s.refreshed_by(&raw)) {
            raw = refreshed;
        }
    }
    match status_code(&raw) {
        // Answers the browser's own validators, so it means nothing to anyone else.
        304 => {}
        status => {
            let shareable = status == 200 && cache.insert(&req.url, &headers, &raw);
            if matches!(status, 404 | 410) {
                cache.invalidate(&req.url);
            }
            if let Some(lead) = lead {
                if shareable {
                    lead.share(&raw);
                } else {
                    lead.keep_private();
                }
            }
        }
    }
    Some((Bytes::new(), raw))
}

/// Answer a request that may use the cache.
async fn respond_through_cache(
    pool: &Arc<CarrierPool>,
    cache: &Arc<EdgeCache>,
    req: EdgeRequest,
    mode: CacheMode,
) -> Option<(Bytes, Bytes)> {
    let stored = match (cache.get(&req.url, &req.headers), mode) {
        (Lookup::Fresh(stored), CacheMode::Use) => {
            pool.record_edge_cache_hit();
            return Some(stored.wire_parts());
        }
        (Lookup::Stale(stored), CacheMode::Use) => {
            pool.record_edge_cache_hit();
            let parts = stored.wire_parts();
            // If a refresh is already under way, one is enough.
            if let Fetch::Lead(lead) = cache.begin_fetch(&req.url, &req.headers) {
                let (pool, cache) = (pool.clone(), cache.clone());
                tokio::spawn(async move {
                    fetch_and_store(&pool, &cache, req, Some(stored), Some(lead)).await;
                });
            }
            return Some(parts);
        }
        (Lookup::Fresh(s) | Lookup::Stale(s) | Lookup::Expired(s), _) => Some(s),
        (Lookup::Miss, _) => None,
    };
    let lead = match cache.begin_fetch(&req.url, &req.headers) {
        Fetch::Lead(lead) => Some(lead),
        Fetch::Follow(follower) => match follower.wait().await {
            Some(raw) => return Some((Bytes::new(), raw)),
            None => None,
        },
    };
    fetch_and_store(pool, cache, req, stored, lead).await
}

pub(crate) async fn handle_accel_edge(
    local: TcpStream,
    pool: Arc<CarrierPool>,
    cache: Arc<EdgeCache>,
    proxy_auth: Option<Arc<ProxyAuth>>,
) -> Result<()> {
    let mut br = BufReader::new(local);
    let Some((req_line, raw_headers)) = (match read_bounded_http_head(
        &mut br,
        MAX_PROXY_HEADER_LINE_BYTES,
        MAX_PROXY_HEADER_COUNT,
        PROXY_HEADER_LINE_TIMEOUT,
    )
    .await
    {
        Ok(head) => head,
        Err(e) => {
            let mut local = br.into_inner();
            if let Some(resp) = e.http_error_response() {
                let _ = local.write_all(resp).await;
            }
            return Err(e.into());
        }
    }) else {
        return Ok(());
    };
    if let Some(ref auth) = proxy_auth {
        if !auth.verify_http_proxy_authorization(&raw_headers) {
            let mut local = br.into_inner();
            let _ = local.write_all(HTTP_407_PROXY_AUTH_REQUIRED).await;
            return Err(anyhow!("1-RTT edge proxy authentication failed"));
        }
    }
    let parts: Vec<&str> = req_line.split_whitespace().collect();
    if parts.len() < 3 {
        return Err(anyhow!("malformed 1-RTT edge request line"));
    }
    let (method, target) = (parts[0].to_string(), parts[1].to_string());

    let mut headers = Vec::with_capacity(raw_headers.len());
    let mut content_len: usize = 0;
    for hl in raw_headers {
        if let Some((k, v)) = hl.split_once(':') {
            let kt = k.trim().to_string();
            let vt = v.trim().to_string();
            if kt.to_ascii_lowercase().starts_with("proxy-") {
                continue;
            }
            if kt.eq_ignore_ascii_case("content-length") {
                content_len = vt.parse::<usize>().unwrap_or(0).min(1024 * 1024);
            }
            headers.push((kt, vt));
        }
    }

    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        tokio::time::timeout(PROXY_HEADER_LINE_TIMEOUT, br.read_exact(&mut body))
            .await
            .map_err(|_| anyhow!("timed out reading 1-RTT edge request body"))??;
    }
    let mut local = br.into_inner();

    // Accept either `GET https://host/path` or `GET /fetch?url=https://...`
    let url = if target.starts_with("http://") || target.starts_with("https://") {
        target
    } else if let Some(u) = target
        .strip_prefix("/?url=")
        .or_else(|| target.strip_prefix("/fetch?url="))
    {
        u.to_string()
    } else {
        let _ = local
            .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 38\r\nConnection: close\r\n\r\nExpected full URL or /fetch?url=<url>\n")
            .await;
        return Ok(());
    };

    let mode = CacheMode::for_request(&method, &headers, !body.is_empty());
    let idempotent = matches!(method.as_str(), "GET" | "HEAD" | "OPTIONS");
    let edge_req = EdgeRequest {
        method,
        url,
        headers,
        body,
    };
    let response = if mode == CacheMode::Bypass {
        let raw = fetch_edge_over_pool(&pool, &edge_req, idempotent).await?;
        if !idempotent && raw.as_deref().is_some_and(|r| status_code(r) < 400) {
            cache.invalidate(&edge_req.url);
        }
        raw.map(|raw| (Bytes::new(), raw))
    } else {
        respond_through_cache(&pool, &cache, edge_req, mode).await
    };

    match response {
        Some((start, rest)) => {
            local.write_all(&start).await?;
            local.write_all(&rest).await?;
        }
        None => {
            let _ = local
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 21\r\nConnection: close\r\n\r\nEdge request failed\r\n")
                .await;
        }
    }
    Ok(())
}
