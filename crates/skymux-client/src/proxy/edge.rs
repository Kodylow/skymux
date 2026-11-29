use crate::auth::ProxyAuth;
use crate::cache::{parse_cacheable_max_age, EdgeCache};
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

async fn fetch_edge_over_pool(
    pool: &Arc<CarrierPool>,
    edge_req: EdgeRequest,
    idempotent: bool,
) -> Result<Option<Bytes>> {
    let payload = Bytes::from(serde_json::to_vec(&edge_req)?);
    let (cid1, mut rx1) = pool.send_edge_request(payload.clone(), None).await?;
    let ev = if idempotent && pool.config().blackhole_watchdog {
        if let Ok((_, mut rx2)) = pool.send_edge_request(payload, Some(cid1)).await {
            tokio::select! {
                r1 = tokio::time::timeout(Duration::from_secs(12), rx1.recv()) => {
                    match r1 {
                        Ok(Some(e)) if !matches!(e, StreamEvent::Rst) => Some(e),
                        _ => tokio::time::timeout(Duration::from_secs(12), rx2.recv()).await.ok().flatten(),
                    }
                }
                r2 = tokio::time::timeout(Duration::from_secs(12), rx2.recv()) => {
                    match r2 {
                        Ok(Some(e)) if !matches!(e, StreamEvent::Rst) => {
                            pool.record_hedged_failover();
                            Some(e)
                        }
                        _ => tokio::time::timeout(Duration::from_secs(12), rx1.recv()).await.ok().flatten(),
                    }
                }
            }
        } else {
            tokio::time::timeout(Duration::from_secs(12), rx1.recv())
                .await
                .ok()
                .flatten()
        }
    } else {
        tokio::time::timeout(Duration::from_secs(12), rx1.recv())
            .await
            .ok()
            .flatten()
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
    let mut has_auth_or_nocache = false;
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
            if kt.eq_ignore_ascii_case("authorization")
                || kt.eq_ignore_ascii_case("cookie")
                || (kt.eq_ignore_ascii_case("cache-control")
                    && (vt.to_ascii_lowercase().contains("no-cache")
                        || vt.to_ascii_lowercase().contains("no-store")))
            {
                has_auth_or_nocache = true;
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

    let cacheable_req = method == "GET" && body.is_empty() && !has_auth_or_nocache;
    if cacheable_req {
        if let Some((cached_raw, is_stale)) = cache.get(&url).await {
            pool.record_edge_cache_hit();
            local.write_all(&cached_raw).await?;
            if is_stale {
                // Stale-while-revalidate: refresh asynchronously over 1-RTT without blocking caller
                let p_bg = pool.clone();
                let c_bg = cache.clone();
                let u_bg = url.clone();
                let req_bg = EdgeRequest {
                    method,
                    url,
                    headers,
                    body,
                };
                tokio::spawn(async move {
                    if let Ok(Some(fresh)) = fetch_edge_over_pool(&p_bg, req_bg, true).await {
                        if let Some(max_age) = parse_cacheable_max_age(&fresh) {
                            c_bg.insert(u_bg, fresh, max_age).await;
                        }
                    }
                });
            }
            return Ok(());
        }
    }

    let idempotent = matches!(method.as_str(), "GET" | "HEAD" | "OPTIONS");
    let edge_req = EdgeRequest {
        method,
        url: url.clone(),
        headers,
        body,
    };

    match fetch_edge_over_pool(&pool, edge_req, idempotent).await? {
        Some(raw) => {
            if cacheable_req {
                if let Some(max_age) = parse_cacheable_max_age(&raw) {
                    cache.insert(url, raw.clone(), max_age).await;
                }
            }
            local.write_all(&raw).await?;
        }
        None => {
            let _ = local
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 21\r\nConnection: close\r\n\r\nEdge request failed\r\n")
                .await;
        }
    }
    Ok(())
}
