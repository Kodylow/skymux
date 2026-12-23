//! The local SOCKS5 and HTTP proxy listeners.

use super::DirectAccelerator;
use crate::proxy::{
    read_bounded_http_head, HeaderReadError, MAX_PROXY_HEADER_COUNT, MAX_PROXY_HEADER_LINE_BYTES,
    PROXY_HEADER_LINE_TIMEOUT,
};
use anyhow::{anyhow, Result};
use std::future::Future;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tracing::{debug, info};

const MAX_CONNS: usize = 512;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const MIN_COPY_BUF: usize = 8 * 1024;
const MAX_COPY_BUF: usize = 64 * 1024;

impl DirectAccelerator {
    /// Copy both ways until both sides finish, passing on each side's end of stream separately.
    pub(crate) async fn bridge(
        &self,
        client: (impl AsyncRead + Unpin, impl AsyncWrite + Unpin),
        upstream: TcpStream,
    ) -> std::io::Result<()> {
        let (up_rd, up_wr) = upstream.into_split();
        tokio::try_join!(
            pump(client.0, up_wr, &self.bytes_tx),
            pump(up_rd, client.1, &self.bytes_rx),
        )?;
        Ok(())
    }
}

/// Copy until end of stream, then shut down the writer. The buffer starts small, since most
/// connections sit idle, and grows only while reads fill it.
async fn pump(
    mut from: impl AsyncRead + Unpin,
    mut to: impl AsyncWrite + Unpin,
    copied: &AtomicU64,
) -> std::io::Result<()> {
    let mut buf = vec![0u8; MIN_COPY_BUF];
    loop {
        let n = from.read(&mut buf).await?;
        if n == 0 {
            return to.shutdown().await;
        }
        to.write_all(&buf[..n]).await?;
        copied.fetch_add(n as u64, Ordering::Relaxed);
        if n == buf.len() && n < MAX_COPY_BUF {
            buf.resize(n * 2, 0);
        }
    }
}

pub async fn run_direct_listeners(
    accel: Arc<DirectAccelerator>,
    socks_listen: String,
    http_listen: String,
) -> Result<()> {
    let socks_listener = TcpListener::bind(&socks_listen).await?;
    let http_listener = TcpListener::bind(&http_listen).await?;
    let conns = Arc::new(Semaphore::new(MAX_CONNS));

    info!(
        socks = %socks_listen,
        http = %http_listen,
        "SkyMux Direct Mode listeners active (local DNS cache + hedged TCP dialing)"
    );

    // Joined rather than spawned, so stopping this future also closes both listeners.
    tokio::join!(
        accept_loop(
            socks_listener,
            conns.clone(),
            accel.clone(),
            handle_direct_socks5
        ),
        accept_loop(http_listener, conns, accel, handle_direct_http_proxy),
    );
    Ok(())
}

async fn accept_loop<F, Fut>(
    listener: TcpListener,
    conns: Arc<Semaphore>,
    accel: Arc<DirectAccelerator>,
    handle: F,
) where
    F: Fn(TcpStream, Arc<DirectAccelerator>) -> Fut,
    Fut: Future<Output = Result<()>> + Send + 'static,
{
    loop {
        // At the limit, new connections wait in the listen queue instead of being dropped.
        let Ok(permit) = conns.clone().acquire_owned().await else {
            return;
        };
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(e) => {
                debug!(error = %e, "direct accept failed");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let session = handle(stream, accel.clone());
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(e) = session.await {
                debug!(error = %e, "direct session ended");
            }
        });
    }
}

async fn handle_direct_socks5(mut stream: TcpStream, accel: Arc<DirectAccelerator>) -> Result<()> {
    let _ = stream.set_nodelay(true);
    let (host, port) = tokio::time::timeout(HANDSHAKE_TIMEOUT, read_socks5_request(&mut stream))
        .await
        .map_err(|_| anyhow!("SOCKS5 handshake timed out"))??;
    let upstream = match accel.dial_hedged(&host, port).await {
        Ok(u) => u,
        Err(e) => {
            let _ = stream
                .write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            return Err(e);
        }
    };
    stream
        .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await?;
    Ok(accel.bridge(stream.into_split(), upstream).await?)
}

async fn read_socks5_request(stream: &mut TcpStream) -> Result<(String, u16)> {
    let mut head = [0u8; 2];
    stream.read_exact(&mut head).await?;
    if head[0] != 0x05 {
        return Err(anyhow!("not SOCKS5"));
    }
    let mut methods = vec![0u8; head[1] as usize];
    stream.read_exact(&mut methods).await?;
    stream.write_all(&[0x05, 0x00]).await?;

    let mut req = [0u8; 4];
    stream.read_exact(&mut req).await?;
    if req[0] != 0x05 || req[1] != 0x01 {
        let _ = stream
            .write_all(&[0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await;
        return Err(anyhow!("unsupported SOCKS5 cmd"));
    }
    let host = match req[3] {
        0x01 => {
            let mut b = [0u8; 4];
            stream.read_exact(&mut b).await?;
            Ipv4Addr::from(b).to_string()
        }
        0x03 => {
            let mut len = [0u8; 1];
            stream.read_exact(&mut len).await?;
            let mut domain = vec![0u8; len[0] as usize];
            stream.read_exact(&mut domain).await?;
            String::from_utf8(domain)?
        }
        0x04 => {
            let mut b = [0u8; 16];
            stream.read_exact(&mut b).await?;
            Ipv6Addr::from(b).to_string()
        }
        _ => return Err(anyhow!("unsupported SOCKS5 atyp")),
    };
    let mut port = [0u8; 2];
    stream.read_exact(&mut port).await?;
    Ok((host, u16::from_be_bytes(port)))
}

type Head = (String, Vec<String>);

pub(super) async fn read_head(
    reader: &mut (impl AsyncBufRead + Unpin),
) -> Result<Option<Head>, HeaderReadError> {
    read_bounded_http_head(
        reader,
        MAX_PROXY_HEADER_LINE_BYTES,
        MAX_PROXY_HEADER_COUNT,
        PROXY_HEADER_LINE_TIMEOUT,
    )
    .await
}

const BAD_GATEWAY: &[u8] =
    b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const BAD_REQUEST: &[u8] =
    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

pub(super) async fn handle_direct_http_proxy(
    stream: TcpStream,
    accel: Arc<DirectAccelerator>,
) -> Result<()> {
    let _ = stream.set_nodelay(true);
    let (rd, mut client_wr) = stream.into_split();
    let mut reader = BufReader::new(rd);
    let (req_line, headers) = match read_head(&mut reader).await {
        Ok(Some(head)) => head,
        Ok(None) => return Ok(()),
        Err(e) => {
            if let Some(resp) = e.http_error_response() {
                let _ = client_wr.write_all(resp).await;
            }
            return Err(e.into());
        }
    };

    let mut words = req_line.split_whitespace();
    if let (Some(method), Some(target), Some(_)) = (words.next(), words.next(), words.next()) {
        if method.eq_ignore_ascii_case("CONNECT") {
            let (host, port) = parse_host_port(target, 443)?;
            let upstream = match accel.dial_hedged(&host, port).await {
                Ok(u) => u,
                Err(e) => {
                    let _ = client_wr.write_all(BAD_GATEWAY).await;
                    return Err(e);
                }
            };
            client_wr
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await?;
            // `reader` may already hold the first bytes of the tunnel, so it stays the source.
            return Ok(accel.bridge((reader, client_wr), upstream).await?);
        }
    }

    let mut request = match PlainRequest::parse(&req_line, &headers) {
        Ok(r) => r,
        Err(e) => {
            let _ = client_wr.write_all(BAD_REQUEST).await;
            return Err(e);
        }
    };
    // Clients may reuse one proxy connection for several hosts, so check every request.
    loop {
        let upstream = match accel.dial_hedged(&request.host, request.port).await {
            Ok(u) => u,
            Err(e) => {
                let _ = client_wr.write_all(BAD_GATEWAY).await;
                return Err(e);
            }
        };
        let (up_rd, mut up_wr) = upstream.into_split();
        let responses = pump(up_rd, &mut client_wr, &accel.bytes_rx);
        tokio::pin!(responses);
        let next = tokio::select! {
            res = &mut responses => return Ok(res?),
            next = forward_requests(&mut reader, &mut up_wr, request, &accel.bytes_tx) => next?,
        };
        match next {
            Some(other_host) => request = other_host,
            None => {
                up_wr.shutdown().await?;
                return Ok(responses.await?);
            }
        }
    }
}

/// Send plain-HTTP requests to one server until the client finishes (`None`) or asks for a
/// different server. A client that waited for its response before sending that request has
/// nothing left to receive from the old connection, so the caller can drop it. If the request
/// was pipelined instead, this returns `None`: earlier responses still arrive, and the client
/// retries the rest.
async fn forward_requests(
    reader: &mut BufReader<impl AsyncRead + Unpin>,
    upstream: &mut (impl AsyncWrite + Unpin),
    mut request: PlainRequest,
    sent: &AtomicU64,
) -> Result<Option<PlainRequest>> {
    loop {
        upstream.write_all(request.head.as_bytes()).await?;
        sent.fetch_add(request.head.len() as u64, Ordering::Relaxed);
        match request.body {
            Body::Length(len) => {
                let copied = tokio::io::copy(&mut (&mut *reader).take(len), upstream).await?;
                sent.fetch_add(copied, Ordering::Relaxed);
                if copied < len {
                    return Ok(None);
                }
            }
            Body::UntilClose => {
                pump(reader, upstream, sent).await?;
                return Ok(None);
            }
        }
        let pipelined = !reader.buffer().is_empty();
        // Idle between requests for as long as either side likes.
        if reader.fill_buf().await?.is_empty() {
            return Ok(None);
        }
        let Some((line, headers)) = read_head(reader).await? else {
            return Ok(None);
        };
        let next = PlainRequest::parse(&line, &headers)?;
        if (&next.host, next.port) != (&request.host, request.port) {
            return Ok((!pipelined).then_some(next));
        }
        request = next;
    }
}

enum Body {
    Length(u64),
    /// Chunked or upgraded: not worth parsing, so the connection carries nothing after it.
    UntilClose,
}

/// A plain-HTTP proxy request (`GET http://host/path`), rewritten for the server itself.
struct PlainRequest {
    host: String,
    port: u16,
    head: String,
    body: Body,
}

impl PlainRequest {
    fn parse(req_line: &str, headers: &[String]) -> Result<Self> {
        let mut words = req_line.split_whitespace();
        let (Some(method), Some(target), Some(version)) =
            (words.next(), words.next(), words.next())
        else {
            return Err(anyhow!("malformed HTTP proxy request"));
        };
        let rest = target
            .get(..7)
            .filter(|scheme| scheme.eq_ignore_ascii_case("http://"))
            .map(|_| &target[7..])
            .ok_or_else(|| anyhow!("unsupported HTTP proxy target"))?;
        let (authority, path) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
        let (host, port) = parse_host_port(authority, 80)?;
        let slash = if path.starts_with('/') { "" } else { "/" };

        let mut body = Body::Length(0);
        let mut upgrade = false;
        let mut head = format!("{method} {slash}{path} {version}\r\n");
        let mut connection = String::new();
        for h in headers {
            let (name, value) = h.split_once(':').unwrap_or((h, ""));
            let name = name.trim().to_ascii_lowercase();
            match name.as_str() {
                "proxy-connection" | "proxy-authorization" => continue,
                "connection" => {
                    connection.push_str(h);
                    continue;
                }
                "transfer-encoding" => body = Body::UntilClose,
                "upgrade" => upgrade = true,
                "content-length" => {
                    if let Body::Length(_) = body {
                        body = Body::Length(value.trim().parse()?);
                    }
                }
                _ => {}
            }
            head.push_str(h);
        }
        if upgrade {
            body = Body::UntilClose;
        } else if matches!(body, Body::UntilClose) {
            connection = "Connection: close\r\n".to_string();
        }
        head.push_str(&connection);
        head.push_str("\r\n");
        Ok(Self {
            host: host.to_ascii_lowercase(),
            port,
            head,
            body,
        })
    }
}

fn parse_host_port(raw: &str, default_port: u16) -> Result<(String, u16)> {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        let end = rest
            .find(']')
            .ok_or_else(|| anyhow!("invalid IPv6 host: {raw}"))?;
        let host = rest[..end].to_string();
        let after = &rest[end + 1..];
        let port = if let Some(p) = after.strip_prefix(':') {
            p.parse::<u16>()?
        } else {
            default_port
        };
        return Ok((host, port));
    }
    if let Some((h, p)) = trimmed.rsplit_once(':') {
        if let Ok(port) = p.parse::<u16>() {
            return Ok((h.to_string(), port));
        }
    }
    Ok((trimmed.to_string(), default_port))
}
