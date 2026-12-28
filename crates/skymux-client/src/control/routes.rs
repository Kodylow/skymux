use crate::control::security::{
    is_control_csrf_safe, is_sensitive_control_path, validate_control_host,
};
use crate::control::state::{ControlServerState, StatusResponse};
use crate::pac::proxy_pac;
use anyhow::{anyhow, Result};
use skymux_net::Head;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const STATUS_PAGE: &str = include_str!("../status.html");
const MAX_CONTROL_HEADER_BYTES: usize = 8192;

async fn read_control_http_request<S>(
    stream: &mut S,
    header_timeout: Duration,
) -> Result<Option<(String, String, Vec<(String, String)>)>>
where
    S: AsyncRead + Unpin,
{
    let deadline = Instant::now() + header_timeout;
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let mut head = None;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(anyhow!("control request header read timed out"));
        }
        let n = tokio::time::timeout(remaining, stream.read(&mut chunk)).await??;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        head = Head::parse(&buf);
        if head.is_some() || buf.len() >= MAX_CONTROL_HEADER_BYTES {
            break;
        }
    }
    if buf.is_empty() {
        return Ok(None);
    }
    // Acting on part of the headers could miss the one that a check would refuse.
    let head = head.ok_or_else(|| anyhow!("control request headers are incomplete or too long"))?;
    let (method, target) = head
        .request()
        .ok_or_else(|| anyhow!("malformed control request"))?;
    let headers = head
        .headers()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    Ok(Some((method.to_string(), target.to_string(), headers)))
}

pub(crate) async fn write_control_response<S>(
    stream: &mut S,
    status: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &str,
) -> Result<()>
where
    S: AsyncWrite + Unpin,
{
    let csp = if content_type.starts_with("text/html") {
        "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"
    } else {
        "default-src 'none'; frame-ancestors 'none'"
    };
    let mut resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: {csp}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        resp.push_str(k);
        resp.push_str(": ");
        resp.push_str(v);
        resp.push_str("\r\n");
    }
    resp.push_str("\r\n");
    resp.push_str(body);
    tokio::time::timeout(Duration::from_secs(5), async {
        stream.write_all(resp.as_bytes()).await?;
        stream.flush().await?;
        let _ = stream.shutdown().await;
        Ok::<(), std::io::Error>(())
    })
    .await??;
    Ok(())
}

pub(crate) async fn handle_control_http<S>(
    mut stream: S,
    peer_ip: IpAddr,
    state: Arc<ControlServerState>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let Some((method, raw_target, headers)) =
        read_control_http_request(&mut stream, state.header_timeout).await?
    else {
        return Ok(());
    };
    if let Err(retry_after) = state.rate_limiter.check_and_record(peer_ip) {
        let retry_str = retry_after.to_string();
        return write_control_response(
            &mut stream,
            "429 Too Many Requests",
            "application/json",
            &[("Retry-After", &retry_str)],
            "{\"error\":\"rate limit exceeded\"}\n",
        )
        .await;
    }
    let path = raw_target.split('?').next().unwrap_or_default();
    let Some(validated_host) = validate_control_host(&headers) else {
        return write_control_response(
            &mut stream,
            "403 Forbidden",
            "application/json",
            &[],
            "{\"error\":\"untrusted host header\"}\n",
        )
        .await;
    };
    let requires_csrf_check = is_sensitive_control_path(path)
        || (!method.eq_ignore_ascii_case("GET") && !method.eq_ignore_ascii_case("HEAD"));
    if requires_csrf_check && !is_control_csrf_safe(&headers, &validated_host) {
        return write_control_response(
            &mut stream,
            "403 Forbidden",
            "application/json",
            &[],
            "{\"error\":\"cross-site request blocked\"}\n",
        )
        .await;
    }
    match path {
        "/" | "/index.html" => {
            if !method.eq_ignore_ascii_case("GET") && !method.eq_ignore_ascii_case("HEAD") {
                return write_control_response(
                    &mut stream,
                    "405 Method Not Allowed",
                    "application/json",
                    &[("Allow", "GET, HEAD")],
                    "{\"error\":\"method not allowed\"}\n",
                )
                .await;
            }
            write_control_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                &[],
                STATUS_PAGE,
            )
            .await
        }
        "/health" => {
            write_control_response(
                &mut stream,
                "200 OK",
                "application/json",
                &[],
                "{\"ok\":true}\n",
            )
            .await
        }
        "/status" => {
            if raw_target.ends_with("?from=extension") {
                state.mode.extension_is_there();
            }
            let status = state.mode.status().await;
            let resp = StatusResponse {
                // Looking may ask the internet, so only for a page that shows it.
                trouble: raw_target
                    .ends_with("?trouble")
                    .then(|| state.lookout.glance(&status)),
                status,
                http_port: state.proxies.http.port(),
            };
            let body = serde_json::to_string_pretty(&resp)?;
            write_control_response(&mut stream, "200 OK", "application/json", &[], &body).await
        }
        // Answers once it is known, which takes up to nine seconds.
        "/trouble" => {
            let trouble = state.lookout.explain().await;
            let body = serde_json::json!({ "trouble": trouble }).to_string();
            write_control_response(&mut stream, "200 OK", "application/json", &[], &body).await
        }
        "/metrics" => {
            let body = serde_json::to_string_pretty(&state.mode.status().await)?;
            write_control_response(&mut stream, "200 OK", "application/json", &[], &body).await
        }
        "/diagnostics/bundle" => {
            let report = state.mode.diagnostics().await;
            let body = serde_json::to_string_pretty(&report)?;
            write_control_response(&mut stream, "200 OK", "application/json", &[], &body).await
        }
        "/proxy.pac" => {
            let pac = proxy_pac(
                &validated_host.host,
                state.mode.browsers_port(&state.proxies),
            );
            write_control_response(
                &mut stream,
                "200 OK",
                "application/x-ns-proxy-autoconfig",
                &[],
                &pac,
            )
            .await
        }
        _ => {
            write_control_response(
                &mut stream,
                "404 Not Found",
                "application/json",
                &[],
                "{\"error\":\"not found\"}\n",
            )
            .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::{TcpListener, TcpStream};

    #[tokio::test]
    async fn control_response_sets_security_headers_and_the_page_needs_no_internet() {
        assert!(!STATUS_PAGE.contains("innerHTML"));
        assert!(!STATUS_PAGE.contains("src=") && !STATUS_PAGE.contains("@import"));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            write_control_response(&mut s, "200 OK", "text/html; charset=utf-8", &[], "ok")
                .await
                .unwrap();
        });
        let mut client = TcpStream::connect(addr).await.unwrap();
        let mut buf = Vec::new();
        client.read_to_end(&mut buf).await.unwrap();
        server.await.unwrap();
        let resp = String::from_utf8(buf).unwrap();
        assert!(resp.contains("X-Content-Type-Options: nosniff\r\n"));
        assert!(resp.contains("X-Frame-Options: DENY\r\n"));
        assert!(resp.contains("Referrer-Policy: no-referrer\r\n"));
        assert!(resp.contains("Content-Security-Policy: default-src 'none';"));
        assert!(resp.contains("frame-ancestors 'none'"));
    }
}
