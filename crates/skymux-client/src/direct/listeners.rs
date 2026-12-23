//! Direct Mode's local proxies, and copying between an app and a site.

use super::DirectAccelerator;
use crate::proxy::http::{dial, handle_http, Body, HttpClient, PlainRequest};
use crate::proxy::socks5::handle_socks5;
use crate::proxy::{accept_loop, read_proxy_head, Route};
use crate::saved::SavedPages;
use anyhow::Result;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tracing::info;

const MAX_CONNS: usize = 512;
const MIN_COPY_BUF: usize = 8 * 1024;
const MAX_COPY_BUF: usize = 64 * 1024;

impl Route for DirectAccelerator {
    type Conn = TcpStream;

    async fn dial(self: &Arc<Self>, host: &str, port: u16) -> Result<TcpStream> {
        self.dial_hedged(host, port).await
    }

    async fn tunnel(
        self: Arc<Self>,
        local: TcpStream,
        early: Vec<u8>,
        conn: TcpStream,
        _host: &str,
        _port: u16,
    ) -> Result<()> {
        let (local_rd, local_wr) = local.into_split();
        let (site_rd, site_wr) = conn.into_split();
        // Both sides finish on their own: an app may stop sending and still be receiving.
        tokio::try_join!(
            pump(early.chain(local_rd), site_wr, &self.bytes_tx),
            pump(site_rd, local_wr, &self.bytes_rx),
        )?;
        Ok(())
    }

    /// Apps may reuse one proxy connection for several hosts, so every request is checked.
    async fn plain_http(
        self: Arc<Self>,
        mut client: HttpClient,
        mut request: PlainRequest,
        mut conn: TcpStream,
    ) -> Result<()> {
        loop {
            let (site_rd, mut site_wr) = conn.into_split();
            let next = {
                let responses = pump(site_rd, &mut client.writer, &self.bytes_rx);
                tokio::pin!(responses);
                let next = tokio::select! {
                    res = &mut responses => return Ok(res?),
                    next = forward_requests(&mut client.reader, &mut site_wr, request, &self.bytes_tx) => next?,
                };
                let Some(other_host) = next else {
                    site_wr.shutdown().await?;
                    return Ok(responses.await?);
                };
                other_host
            };
            conn = dial(&self, &mut client, &next.host, next.port).await?;
            request = next;
        }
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
    saved_pages: Option<SavedPages>,
) -> Result<()> {
    let socks_listener = TcpListener::bind(&socks_listen).await?;
    let http_listener = TcpListener::bind(&http_listen).await?;
    let slots = Arc::new(Semaphore::new(MAX_CONNS));

    info!(
        socks = %socks_listen,
        http = %http_listen,
        "SkyMux Direct Mode listeners active (local DNS cache + hedged TCP dialing)"
    );

    // Joined rather than spawned, so stopping this future also closes both listeners.
    tokio::join!(
        accept_loop(
            socks_listener,
            slots.clone(),
            accel.clone(),
            None,
            handle_socks5
        ),
        accept_loop(
            http_listener,
            slots,
            accel,
            None,
            move |local, route, auth| handle_http(local, route, auth, saved_pages.clone())
        ),
    );
    Ok(())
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
        let head = request.head(false);
        upstream.write_all(head.as_bytes()).await?;
        sent.fetch_add(head.len() as u64, Ordering::Relaxed);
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
        let Some((line, headers)) = read_proxy_head(reader).await? else {
            return Ok(None);
        };
        let next = PlainRequest::parse(&line, &headers)?;
        if (&next.host, next.port) != (&request.host, request.port) {
            return Ok((!pipelined).then_some(next));
        }
        request = next;
    }
}
