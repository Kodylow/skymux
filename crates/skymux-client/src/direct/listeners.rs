//! How Direct Mode serves the local proxies: copying between an app and a site.

use super::accelerator::{smoothed, DirectAccelerator};
use crate::app_stream::AppStream;
use crate::proxy::http::dial;
use crate::proxy::{another_follows, read_proxy_head, HttpClient, OneRequest, PlainRequest, Route};
use anyhow::Result;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

const MIN_COPY_BUF: usize = 8 * 1024;
const MAX_COPY_BUF: usize = 64 * 1024;

impl Route for DirectAccelerator {
    type Conn = TcpStream;

    async fn dial(self: &Arc<Self>, host: &str, port: u16) -> Result<TcpStream> {
        self.dial_hedged(host, port).await
    }

    async fn tunnel<S: AppStream>(
        self: Arc<Self>,
        local: S,
        early: Vec<u8>,
        conn: TcpStream,
        host: &str,
        port: u16,
    ) -> Result<()> {
        let (mut local_rd, mut local_wr) = local.into_halves();
        let (site_rd, site_wr) = conn.into_split();
        // Both sides finish on their own: an app may stop sending and still be receiving.
        let mut answered = false;
        // A site answers the start of encryption at once, but may think about a plain request.
        let first_answer = FirstAnswer::new(port == 443);
        let generation = self.network().generation;
        let ended = tokio::try_join!(
            pump(early.chain(&mut local_rd), site_wr, |n| {
                first_answer.sent();
                self.count_sent(n);
            }),
            async {
                pump(site_rd, &mut local_wr, |n| {
                    if let Some(took) = first_answer.arrived() {
                        self.learn_round_trip(host, took, generation);
                    }
                    self.count_received(n);
                })
                .await?;
                answered = true;
                Ok(())
            },
        );
        if ended.is_err() && !answered {
            S::reset(local_rd, local_wr);
        }
        ended?;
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
            if request.length().is_none() {
                let (host, port) = (request.host.clone(), request.port);
                let (head, app) = OneRequest::new(client, request);
                return self.tunnel(app, head, conn, &host, port).await;
            }
            let (site_rd, mut site_wr) = conn.into_split();
            let next = {
                let responses = pump(site_rd, &mut client.writer, |n| self.count_received(n));
                tokio::pin!(responses);
                let next = tokio::select! {
                    res = &mut responses => return Ok(res?),
                    next = forward_requests(&mut client.reader, &mut site_wr, request, |n| self.count_sent(n)) => next,
                };
                match next {
                    Ok(Some(next)) => Ok(next),
                    Ok(None) => {
                        site_wr.shutdown().await?;
                        return Ok(responses.await?);
                    }
                    Err(e) => Err(e),
                }
            };
            let next = match next {
                Ok(next) => next,
                Err(e) => {
                    client.reset();
                    return Err(e);
                }
            };
            conn = dial(&self, &mut client, &next.host, next.port).await?;
            request = next;
        }
    }
}

/// Times the first answer on a connection.
struct FirstAnswer(Mutex<Waiting>);

enum Waiting {
    /// For the app to send something.
    ToSend,
    Since(Instant),
    Over,
}

impl FirstAnswer {
    fn new(is_timed: bool) -> Self {
        Self(Mutex::new(if is_timed {
            Waiting::ToSend
        } else {
            Waiting::Over
        }))
    }

    fn sent(&self) {
        let mut waiting = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if !matches!(*waiting, Waiting::Over) {
            *waiting = Waiting::Since(Instant::now());
        }
    }

    /// How long the first answer took, once.
    fn arrived(&self) -> Option<Duration> {
        let mut waiting = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match std::mem::replace(&mut *waiting, Waiting::Over) {
            Waiting::Since(start) => Some(start.elapsed()),
            _ => None,
        }
    }
}

impl DirectAccelerator {
    /// Ignores what was measured on a network that the device has left.
    pub(super) fn learn_round_trip(&self, host: &str, took: Duration, generation: u64) {
        let mut net = self.network();
        if net.generation == generation {
            net.answer_ewma = Some(smoothed(net.answer_ewma, took));
            net.answers.add(host, took);
        }
        drop(net);
        self.judge_distance();
    }

    pub(crate) fn count_sent(&self, bytes: usize) {
        self.bytes_tx.fetch_add(bytes as u64, Ordering::Relaxed);
        self.sent();
    }

    fn count_received(&self, bytes: usize) {
        self.bytes_rx.fetch_add(bytes as u64, Ordering::Relaxed);
        self.radio.used();
    }
}

/// Copy until end of stream, then shut down the writer. The buffer starts small, since most
/// connections sit idle, and grows only while reads fill it.
async fn pump(
    mut from: impl AsyncRead + Unpin,
    mut to: impl AsyncWrite + Unpin,
    copied: impl Fn(usize),
) -> std::io::Result<()> {
    let mut buf = vec![0u8; MIN_COPY_BUF];
    loop {
        let n = from.read(&mut buf).await?;
        if n == 0 {
            return to.shutdown().await;
        }
        to.write_all(&buf[..n]).await?;
        copied(n);
        if n == buf.len() && n < MAX_COPY_BUF {
            buf.resize(n * 2, 0);
        }
    }
}

/// Send plain-HTTP requests to one server until the client finishes (`None`) or sends one that needs
/// a connection of its own, mostly because it is for a different server. A client that waited for its
/// response before sending that request has nothing left to receive from the old connection, so the
/// caller can drop it. If the request was pipelined instead, this fails, because the old server could
/// answer in the new one's name. The client then repeats both.
async fn forward_requests(
    reader: &mut BufReader<impl AsyncRead + Unpin>,
    upstream: &mut (impl AsyncWrite + Unpin),
    mut request: PlainRequest,
    sent: impl Fn(usize),
) -> Result<Option<PlainRequest>> {
    while let Some(len) = request.length() {
        let head = request.head(false);
        upstream.write_all(head.as_bytes()).await?;
        sent(head.len());
        let copied = tokio::io::copy(&mut (&mut *reader).take(len), upstream).await?;
        sent(copied as usize);
        if copied < len {
            return Ok(None);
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
        let same_server = (&next.host, next.port) == (&request.host, request.port);
        if !same_server || next.length().is_none() {
            if pipelined {
                return Err(another_follows().into());
            }
            return Ok(Some(next));
        }
        request = next;
    }
    Ok(Some(request))
}
