use crate::auth::ProxyAuth;
use crate::proxy::bridge::bridge_stream;
use crate::proxy::{
    express, read_bounded_http_head, HTTP_407_PROXY_AUTH_REQUIRED, MAX_PROXY_HEADER_COUNT,
    MAX_PROXY_HEADER_LINE_BYTES, PROXY_HEADER_LINE_TIMEOUT,
};
use anyhow::{anyhow, Result};
use skymux_core::CarrierPool;
use std::sync::Arc;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

pub(crate) async fn handle_http(
    local: TcpStream,
    pool: Arc<CarrierPool>,
    proxy_auth: Option<Arc<ProxyAuth>>,
) -> Result<()> {
    let mut br = BufReader::new(local);
    let Some((req_line, headers)) = (match read_bounded_http_head(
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
    let parts: Vec<&str> = req_line.split_whitespace().collect();
    if parts.len() < 3 {
        return Err(anyhow!("malformed HTTP proxy request line"));
    }
    let (method, target, proto) = (parts[0], parts[1], parts[2]);

    // Bytes that arrived with the head: the start of the tunnel, or of the request body.
    let early = br.buffer().to_vec();
    let mut local = br.into_inner();
    if let Some(ref auth) = proxy_auth {
        if !auth.verify_http_proxy_authorization(&headers) {
            let _ = local.write_all(HTTP_407_PROXY_AUTH_REQUIRED).await;
            return Err(anyhow!("http proxy authentication failed"));
        }
    }
    if method == "GET" && express::is_for_us(target, &headers, local.local_addr()?) {
        return express::serve(local, &pool, target, &headers).await;
    }
    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = split_host_port(target, 443)?;
        let stream = match pool.open_stream(&host, port).await {
            Ok(s) => s,
            Err(e) => {
                let _ = local.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
                return Err(e);
            }
        };
        local
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await?;
        bridge_stream(
            local,
            stream,
            pool,
            &host,
            port,
            (!early.is_empty()).then_some(early),
        )
        .await
    } else {
        let (hostport, path) = if let Some(rest) = target.strip_prefix("http://") {
            match rest.find('/') {
                Some(idx) => (rest[..idx].to_string(), rest[idx..].to_string()),
                None => (rest.to_string(), "/".to_string()),
            }
        } else {
            let hp = headers
                .iter()
                .find(|h| h.to_ascii_lowercase().starts_with("host:"))
                .and_then(|h| h.split_once(':'))
                .map(|(_, v)| v.trim().to_string())
                .unwrap_or_default();
            (hp, target.to_string())
        };
        let (host, port) = split_host_port(&hostport, 80)?;
        let stream = match pool.open_stream(&host, port).await {
            Ok(s) => s,
            Err(e) => {
                let _ = local.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
                return Err(e);
            }
        };
        let mut keep_open = false;
        let mut rebuilt = format!("{method} {path} {proto}\r\n");
        for h in &headers {
            let name = h.trim_start().to_ascii_lowercase();
            let upgrade = name.starts_with("connection:") && name.contains("upgrade");
            if upgrade {
                keep_open = true;
            } else if name.starts_with("proxy-")
                || name.starts_with("connection:")
                || name.starts_with("keep-alive:")
            {
                continue;
            }
            rebuilt.push_str(h);
        }
        // Everything after this request goes to the same server, but the client may send its next
        // one for another host on this connection. Ending it here keeps requests apart.
        if !keep_open {
            rebuilt.push_str("Connection: close\r\n");
        }
        rebuilt.push_str("\r\n");
        let mut first = rebuilt.into_bytes();
        first.extend_from_slice(&early);
        bridge_stream(local, stream, pool, &host, port, Some(first)).await
    }
}

fn split_host_port(s: &str, default_port: u16) -> Result<(String, u16)> {
    if let Some(rest) = s.strip_prefix('[') {
        let end = rest.find(']').ok_or_else(|| anyhow!("invalid IPv6 host"))?;
        let host = rest[..end].to_string();
        let port = rest[end + 1..]
            .strip_prefix(':')
            .map(|p| p.parse::<u16>())
            .transpose()?
            .unwrap_or(default_port);
        return Ok((host, port));
    }
    if let Some((h, p)) = s.rsplit_once(':') {
        if let Ok(port) = p.parse::<u16>() {
            return Ok((h.to_string(), port));
        }
    }
    Ok((s.to_string(), default_port))
}
