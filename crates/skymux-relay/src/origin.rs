//! Origin-side HTTP/1.1 exchange for the opt-in edge gateway: connection reuse, address racing,
//! and response framing.

use crate::places::Place;
use anyhow::{anyhow, bail, Result};
use rustls::ClientConfig;
use rustls_pki_types::ServerName;
use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::net::TcpStream;
use tokio::task::JoinSet;
use tokio_rustls::TlsConnector;

const STAGE_TIMEOUT: Duration = Duration::from_secs(8);
pub(crate) const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Head start each address gets before the next one is tried alongside it (RFC 8305).
const NEXT_ADDR_DELAY: Duration = Duration::from_millis(250);
const MAX_ADDRS_TRIED: usize = 6;
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_IDLE_PER_ORIGIN: usize = 16;
const MAX_IDLE_TOTAL: usize = 256;
const MAX_RESPONSE_HEAD_BYTES: usize = 64 * 1024;

pub(crate) trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}
type OriginStream = BufReader<Box<dyn Io>>;

/// How to reach an origin.
#[derive(Clone, Copy)]
pub(crate) enum Way<'a> {
    /// At one of these addresses, which the caller has checked against the egress policy.
    Direct(&'a [SocketAddr]),
    /// By this name and port, through the server around this enclave, which has the policy.
    #[cfg(target_os = "linux")]
    Bridge(&'a str, u16),
}

/// Connections are only shared between requests that agree on all of these.
#[derive(Clone, PartialEq, Eq, Hash)]
struct OriginKey {
    https: bool,
    host: String,
    port: u16,
    host_header: String,
}

struct IdleConn {
    stream: OriginStream,
    /// Unknown behind a bridge.
    addr: Option<SocketAddr>,
    since: Instant,
}

/// One edge request, serialized and ready to send.
pub(crate) struct OriginRequest {
    pub(crate) https: bool,
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) host_header: String,
    pub(crate) bytes: Vec<u8>,
    /// The response has no body whatever its headers say (`HEAD`).
    pub(crate) is_head: bool,
    /// Safe to send twice, so it may use an idle connection that the origin is about to close.
    pub(crate) replayable: bool,
    /// Carries `Authorization`. Some schemes (NTLM, Negotiate) authenticate the whole connection,
    /// so such a connection is never shared with another request.
    pub(crate) authenticated: bool,
    /// Time for the whole response.
    pub(crate) read_timeout: Duration,
    /// Told when the answer begins, and must allow reading the rest.
    pub(crate) place: Option<Arc<Place>>,
}

impl OriginRequest {
    pub(crate) fn accepting_gzip(mut self) -> Self {
        let first_line = self.bytes.iter().position(|b| *b == b'\n');
        let at = first_line.map_or(0, |end| end + 1);
        self.bytes.splice(at..at, *b"Accept-Encoding: gzip\r\n");
        self
    }
}

pub(crate) struct EdgeUpstream {
    tls: Arc<ClientConfig>,
    idle: Mutex<HashMap<OriginKey, Vec<IdleConn>>>,
}

struct ExchangeError {
    error: anyhow::Error,
    /// The connection closed before any response byte arrived: what a reused connection does when
    /// the origin had already given up on it.
    closed_unanswered: bool,
}

impl From<anyhow::Error> for ExchangeError {
    fn from(error: anyhow::Error) -> Self {
        Self {
            error,
            closed_unanswered: false,
        }
    }
}

impl EdgeUpstream {
    pub(crate) fn new(tls: Arc<ClientConfig>) -> Self {
        Self {
            tls,
            idle: Mutex::new(HashMap::new()),
        }
    }

    /// Send `req` and return the complete response, normalized to `Content-Length` framing.
    pub(crate) async fn fetch(
        self: &Arc<Self>,
        req: &OriginRequest,
        way: Way<'_>,
        max_bytes: usize,
    ) -> Result<Vec<u8>> {
        let key = OriginKey {
            https: req.https,
            host: req.host.to_ascii_lowercase(),
            port: req.port,
            host_header: req.host_header.to_ascii_lowercase(),
        };
        if req.replayable && !req.authenticated {
            while let Some(mut conn) = self.take_idle(&key, way) {
                match exchange(&mut conn.stream, req, max_bytes).await {
                    Ok((resp, reusable)) => {
                        if reusable {
                            self.put_idle(key, conn.stream, conn.addr);
                        }
                        return Ok(resp);
                    }
                    Err(e) if e.closed_unanswered => continue,
                    Err(e) => return Err(e.error),
                }
            }
        }

        let (plain, addr) = connect(way).await?;
        let io: Box<dyn Io> = if req.https {
            let name: ServerName<'static> = skymux_net::parse_server_name(&req.host)?;
            let handshake = TlsConnector::from(self.tls.clone()).connect(name, plain);
            match tokio::time::timeout(STAGE_TIMEOUT, handshake).await {
                Ok(Ok(tls)) => Box::new(tls),
                _ => bail!("origin TLS handshake failed"),
            }
        } else {
            plain
        };
        let mut stream = BufReader::with_capacity(32 * 1024, io);
        let (resp, reusable) = exchange(&mut stream, req, max_bytes)
            .await
            .map_err(|e| e.error)?;
        if reusable && !req.authenticated {
            self.put_idle(key, stream, addr);
        }
        Ok(resp)
    }

    fn idle(&self) -> std::sync::MutexGuard<'_, HashMap<OriginKey, Vec<IdleConn>>> {
        self.idle.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Most recently used live connection to an address the host still resolves to.
    fn take_idle(&self, key: &OriginKey, way: Way<'_>) -> Option<IdleConn> {
        let mut idle = self.idle();
        let conns = idle.get_mut(key)?;
        let mut found = None;
        while let Some(mut conn) = conns.pop() {
            if conn.since.elapsed() < IDLE_TIMEOUT
                && match way {
                    Way::Direct(addrs) => conn.addr.is_some_and(|addr| addrs.contains(&addr)),
                    #[cfg(target_os = "linux")]
                    Way::Bridge(..) => true,
                }
                && is_quiet(&mut conn.stream)
            {
                found = Some(conn);
                break;
            }
        }
        if conns.is_empty() {
            idle.remove(key);
        }
        found
    }

    fn put_idle(self: &Arc<Self>, key: OriginKey, stream: OriginStream, addr: Option<SocketAddr>) {
        {
            let mut idle = self.idle();
            if idle.values().map(Vec::len).sum::<usize>() >= MAX_IDLE_TOTAL {
                return;
            }
            let conns = idle.entry(key).or_default();
            if conns.len() >= MAX_IDLE_PER_ORIGIN {
                return;
            }
            conns.push(IdleConn {
                stream,
                addr,
                since: Instant::now(),
            });
        }
        let upstream = Arc::downgrade(self);
        tokio::spawn(async move {
            tokio::time::sleep(IDLE_TIMEOUT).await;
            if let Some(upstream) = upstream.upgrade() {
                upstream.idle().retain(|_, conns| {
                    conns.retain(|c| c.since.elapsed() < IDLE_TIMEOUT);
                    !conns.is_empty()
                });
            }
        });
    }
}

/// True when an idle connection is still open and the origin has sent nothing unprompted.
fn is_quiet(stream: &mut OriginStream) -> bool {
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    Pin::new(stream).poll_fill_buf(&mut cx).is_pending()
}

async fn connect(way: Way<'_>) -> Result<(Box<dyn Io>, Option<SocketAddr>)> {
    match way {
        Way::Direct(addrs) => {
            let (tcp, addr) = tokio::time::timeout(STAGE_TIMEOUT, connect_first(addrs))
                .await
                .map_err(|_| anyhow!("origin connect timed out"))??;
            let _ = tcp.set_nodelay(true);
            Ok((Box::new(tcp), Some(addr)))
        }
        #[cfg(target_os = "linux")]
        Way::Bridge(host, port) => {
            // Long enough for the bridge to look up the name and connect.
            let connecting = crate::vsock::connect_out(host, port);
            let bridge = tokio::time::timeout(STAGE_TIMEOUT * 2, connecting)
                .await
                .map_err(|_| anyhow!("origin connect timed out"))??;
            Ok((Box::new(bridge), None))
        }
    }
}

/// Connect to the first address that answers, starting them a short delay apart so that one dead
/// address (typically IPv6 on an IPv4-only network) does not stall the request.
pub(crate) async fn connect_first(addrs: &[SocketAddr]) -> Result<(TcpStream, SocketAddr)> {
    connect_first_by(addrs, TcpStream::connect).await
}

/// The same with `connect` for each address.
pub(crate) async fn connect_first_by<F>(
    addrs: &[SocketAddr],
    connect: impl Fn(SocketAddr) -> F,
) -> Result<(TcpStream, SocketAddr)>
where
    F: Future<Output = std::io::Result<TcpStream>> + Send + 'static,
{
    let mut remaining = addrs.iter().copied().take(MAX_ADDRS_TRIED);
    let mut attempts = JoinSet::new();
    loop {
        if let Some(addr) = remaining.next() {
            let connecting = connect(addr);
            attempts.spawn(async move { connecting.await.map(|s| (s, addr)) });
        }
        tokio::select! {
            done = attempts.join_next() => match done {
                Some(Ok(Ok(connected))) => return Ok(connected),
                Some(_) => {}
                None => bail!("origin connect failed"),
            },
            () = tokio::time::sleep(NEXT_ADDR_DELAY), if remaining.len() > 0 => {}
        }
    }
}

/// Send the request and read one response. The flag says whether the connection can be reused.
async fn exchange(
    stream: &mut OriginStream,
    req: &OriginRequest,
    max_bytes: usize,
) -> Result<(Vec<u8>, bool), ExchangeError> {
    let write = async {
        stream.write_all(&req.bytes).await?;
        stream.flush().await
    };
    match tokio::time::timeout(STAGE_TIMEOUT, write).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            return Err(ExchangeError {
                error: anyhow!("origin write failed: {e}"),
                closed_unanswered: true,
            })
        }
        Err(_) => return Err(anyhow!("origin write timed out").into()),
    }
    let read = async {
        if !matches!(stream.fill_buf().await, Ok(first) if !first.is_empty()) {
            return Err(ExchangeError {
                error: anyhow!("origin closed the connection without responding"),
                closed_unanswered: true,
            });
        }
        if let Some(place) = &req.place {
            place.answered().await;
        }
        Ok(read_response(stream, req.is_head, max_bytes).await?)
    };
    let (resp, keep_alive) = tokio::time::timeout(req.read_timeout, read)
        .await
        .map_err(|_| anyhow!("origin read timed out"))??;
    Ok((resp, keep_alive && stream.buffer().is_empty()))
}

fn too_large(max_bytes: usize) -> anyhow::Error {
    anyhow!("origin response exceeded maximum allowed size of {max_bytes} bytes")
}

async fn read_line<R: AsyncBufRead + Unpin>(rd: &mut R, budget: &mut usize) -> Result<Vec<u8>> {
    let mut line = Vec::new();
    let limit = *budget as u64;
    AsyncReadExt::take(&mut *rd, limit)
        .read_until(b'\n', &mut line)
        .await?;
    if line.pop() != Some(b'\n') {
        bail!("origin sent a truncated or oversized header or chunk line");
    }
    *budget -= line.len() + 1;
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    Ok(line)
}

enum BodyFraming {
    None,
    Length(usize),
    Chunked,
    UntilClose,
}

/// Read one HTTP/1.1 response and re-frame it for the client: hop-by-hop headers are dropped, and
/// `Content-Length` states the exact size of the body, so the client can detect truncation.
async fn read_response<R: AsyncBufRead + Unpin>(
    rd: &mut R,
    is_head: bool,
    max_bytes: usize,
) -> Result<(Vec<u8>, bool)> {
    let mut head_budget = MAX_RESPONSE_HEAD_BYTES;
    let (status_line, status) = loop {
        let line = read_line(rd, &mut head_budget).await?;
        let status = std::str::from_utf8(&line)
            .ok()
            .filter(|l| l.starts_with("HTTP/1."))
            .and_then(|l| l.split(' ').nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .ok_or_else(|| anyhow!("origin sent a malformed status line"))?;
        if status == 101 {
            bail!("origin tried to switch protocols");
        }
        if status >= 200 {
            break (line, status);
        }
        // Interim response (100 Continue, 103 Early Hints): skip its headers and read on.
        while !read_line(rd, &mut head_budget).await?.is_empty() {}
    };

    let mut keep_alive = status_line.starts_with(b"HTTP/1.1");
    let mut length: Option<usize> = None;
    let mut chunked = false;
    let mut out = status_line;
    out.extend_from_slice(b"\r\n");
    loop {
        let line = read_line(rd, &mut head_budget).await?;
        if line.is_empty() {
            break;
        }
        let colon = line
            .iter()
            .position(|b| *b == b':')
            .ok_or_else(|| anyhow!("origin sent a malformed header"))?;
        let name = String::from_utf8_lossy(&line[..colon]).to_ascii_lowercase();
        let value = String::from_utf8_lossy(&line[colon + 1..]);
        let value = value.trim();
        match name.as_str() {
            "content-length" => {
                let parsed = value
                    .parse::<usize>()
                    .map_err(|_| anyhow!("origin sent an invalid Content-Length"))?;
                if length.is_some_and(|l| l != parsed) {
                    bail!("origin sent conflicting Content-Length headers");
                }
                length = Some(parsed);
            }
            "transfer-encoding" => {
                if chunked || !value.eq_ignore_ascii_case("chunked") {
                    bail!("origin used an unsupported Transfer-Encoding");
                }
                chunked = true;
            }
            "connection" => {
                if value
                    .split(',')
                    .any(|t| t.trim().eq_ignore_ascii_case("close"))
                {
                    keep_alive = false;
                }
            }
            "keep-alive" | "proxy-connection" | "trailer" | "upgrade" => {}
            _ => {
                out.extend_from_slice(&line);
                out.extend_from_slice(b"\r\n");
            }
        }
    }

    let framing = if is_head || status == 204 || status == 304 {
        BodyFraming::None
    } else if chunked {
        // Both framings at once is a request-smuggling signature: never reuse the connection.
        keep_alive &= length.is_none();
        BodyFraming::Chunked
    } else if let Some(n) = length {
        BodyFraming::Length(n)
    } else {
        keep_alive = false;
        BodyFraming::UntilClose
    };

    let body_limit = max_bytes.saturating_sub(out.len());
    let mut body = Vec::new();
    match framing {
        BodyFraming::None => {}
        BodyFraming::Length(n) => {
            if n > body_limit {
                return Err(too_large(max_bytes));
            }
            read_exactly(rd, n, &mut body).await?;
        }
        BodyFraming::Chunked => loop {
            let line = read_line(rd, &mut 4096).await?;
            let size = std::str::from_utf8(&line)
                .ok()
                .and_then(|l| l.split(';').next())
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit()))
                .and_then(|s| usize::from_str_radix(s, 16).ok())
                .ok_or_else(|| anyhow!("origin sent an invalid chunk size"))?;
            if size == 0 {
                let mut trailer_budget = MAX_RESPONSE_HEAD_BYTES;
                while !read_line(rd, &mut trailer_budget).await?.is_empty() {}
                break;
            }
            if size > body_limit - body.len() {
                return Err(too_large(max_bytes));
            }
            read_exactly(rd, size, &mut body).await?;
            if !read_line(rd, &mut 2).await?.is_empty() {
                bail!("origin sent a malformed chunk");
            }
        },
        BodyFraming::UntilClose => {
            // A TLS origin that closes without `close_notify` surfaces here as an error, which is
            // right: with no length to check against, that is indistinguishable from truncation.
            read_bounded(rd, body_limit, max_bytes, &mut body).await?;
        }
    }

    if matches!(framing, BodyFraming::None) {
        // Describes the body that was not sent, so pass it through as is.
        if let Some(n) = length.filter(|_| status != 204) {
            out.extend_from_slice(format!("Content-Length: {n}\r\n").as_bytes());
        }
    } else {
        out.extend_from_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
    }
    // The client's gateway closes its local connection after every response.
    out.extend_from_slice(b"Connection: close\r\n\r\n");
    if out.len() + body.len() > max_bytes {
        return Err(too_large(max_bytes));
    }
    out.extend_from_slice(&body);
    Ok((out, keep_alive))
}

async fn read_exactly<R: AsyncRead + Unpin>(
    rd: &mut R,
    n: usize,
    body: &mut Vec<u8>,
) -> Result<()> {
    if AsyncReadExt::take(&mut *rd, n as u64)
        .read_to_end(body)
        .await?
        != n
    {
        bail!("origin closed the connection mid-response");
    }
    Ok(())
}

async fn read_bounded<R: AsyncRead + Unpin>(
    rd: &mut R,
    body_limit: usize,
    max_bytes: usize,
    body: &mut Vec<u8>,
) -> Result<()> {
    let read = AsyncReadExt::take(&mut *rd, body_limit as u64 + 1)
        .read_to_end(body)
        .await?;
    if read > body_limit {
        return Err(too_large(max_bytes));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    async fn parse(raw: &[u8], is_head: bool) -> Result<(String, bool)> {
        let mut rd = raw;
        let (resp, keep_alive) = read_response(&mut rd, is_head, 1024).await?;
        Ok((String::from_utf8(resp)?, keep_alive))
    }

    #[tokio::test]
    async fn responses_are_reframed_with_an_exact_length() {
        let expected =
            "HTTP/1.1 200 OK\r\nX-A: 1\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello";
        let cases: [(&[u8], bool); 4] = [
            (
                b"HTTP/1.1 200 OK\r\nX-A: 1\r\nContent-Length: 5\r\nKeep-Alive: timeout=5\r\n\r\nhello",
                true,
            ),
            (
                b"HTTP/1.1 200 OK\r\nX-A: 1\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nhe\r\n3;x=y\r\nllo\r\n0\r\nT: 1\r\n\r\n",
                true,
            ),
            (b"HTTP/1.1 200 OK\r\nX-A: 1\r\n\r\nhello", false),
            (
                b"HTTP/1.1 103 Early Hints\r\nLink: </a.css>\r\n\r\nHTTP/1.1 200 OK\r\nX-A: 1\r\nConnection: close\r\nContent-Length: 5\r\n\r\nhello",
                false,
            ),
        ];
        for (raw, reusable) in cases {
            let got = parse(raw, false).await.unwrap();
            assert_eq!(got, (expected.to_string(), reusable));
        }
    }

    #[tokio::test]
    async fn bodiless_responses_do_not_wait_for_a_body() {
        let head = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n";
        assert!(parse(head, true)
            .await
            .unwrap()
            .0
            .contains("Content-Length: 5\r\n"));
        let not_modified = b"HTTP/1.1 304 Not Modified\r\nETag: \"a\"\r\n\r\n";
        let (resp, keep_alive) = parse(not_modified, false).await.unwrap();
        assert!(keep_alive && !resp.contains("Content-Length"));
    }

    #[tokio::test]
    async fn malformed_truncated_or_oversized_responses_are_errors() {
        let cases: [&[u8]; 9] = [
            b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nhello",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhel",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n+5\r\nhello\r\n0\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n0\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\nab",
            b"HTTP/1.1 200 OK\r\nContent-Length: 99999\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\n",
            b"HTTP/1.1 200 OK\r\nContent-Le",
        ];
        for raw in cases {
            assert!(
                parse(raw, false).await.is_err(),
                "{}",
                String::from_utf8_lossy(raw)
            );
        }
    }

    /// Origin that answers `per_conn` requests on each connection, then closes it without notice.
    async fn start_origin(per_conn: usize) -> (SocketAddr, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let conns = Arc::new(AtomicUsize::new(0));
        let conns_bg = conns.clone();
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                conns_bg.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut io = BufReader::new(sock);
                    for _ in 0..per_conn {
                        let mut line = String::new();
                        while line != "\r\n" {
                            line.clear();
                            if io.read_line(&mut line).await.unwrap_or(0) == 0 {
                                return;
                            }
                        }
                        let _ = io
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                            .await;
                    }
                });
            }
        });
        (addr, conns)
    }

    fn get(addr: SocketAddr) -> OriginRequest {
        OriginRequest {
            https: false,
            host: addr.ip().to_string(),
            port: addr.port(),
            host_header: "a.example".to_string(),
            bytes: b"GET / HTTP/1.1\r\nHost: a.example\r\n\r\n".to_vec(),
            is_head: false,
            replayable: true,
            authenticated: false,
            read_timeout: READ_TIMEOUT,
            place: None,
        }
    }

    fn upstream() -> Arc<EdgeUpstream> {
        crate::dns::build_edge_tls_config(None).unwrap()
    }

    #[tokio::test]
    async fn sequential_requests_share_one_connection() {
        let (addr, conns) = start_origin(usize::MAX).await;
        let up = upstream();
        for _ in 0..5 {
            up.fetch(&get(addr), Way::Direct(&[addr]), 1024)
                .await
                .unwrap();
        }
        assert_eq!(conns.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_connection_the_origin_dropped_is_replaced_transparently() {
        let (addr, conns) = start_origin(1).await;
        let up = upstream();
        for _ in 0..3 {
            up.fetch(&get(addr), Way::Direct(&[addr]), 1024)
                .await
                .unwrap();
        }
        assert_eq!(conns.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn connections_are_not_shared_across_hosts_auth_or_unlisted_addresses() {
        let (addr, conns) = start_origin(usize::MAX).await;
        let up = upstream();
        up.fetch(&get(addr), Way::Direct(&[addr]), 1024)
            .await
            .unwrap();

        let mut other_host = get(addr);
        other_host.host_header = "b.example".to_string();
        up.fetch(&other_host, Way::Direct(&[addr]), 1024)
            .await
            .unwrap();
        assert_eq!(conns.load(Ordering::SeqCst), 2);

        for _ in 0..2 {
            let mut authed = get(addr);
            authed.authenticated = true;
            up.fetch(&authed, Way::Direct(&[addr]), 1024).await.unwrap();
        }
        assert_eq!(conns.load(Ordering::SeqCst), 4);

        // The host now resolves somewhere else, so its old connection must not be used.
        let (moved, moved_conns) = start_origin(usize::MAX).await;
        up.fetch(&get(addr), Way::Direct(&[moved]), 1024)
            .await
            .unwrap();
        assert_eq!(moved_conns.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_late_answer_is_not_read_without_a_place() {
        let site = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let places = Arc::new(tokio::sync::Semaphore::new(1));
        let place = Arc::new(Place::take(&places).unwrap());
        let mut req = get(site.local_addr().unwrap());
        req.place = Some(place.clone());
        let addr = site.local_addr().unwrap();
        let waiting = place.clone();
        let load = tokio::spawn(async move {
            let up = upstream();
            waiting
                .during(up.fetch(&req, Way::Direct(&[addr]), 1024))
                .await
        });
        let (mut sock, _) = site.accept().await.unwrap();
        assert!(sock.read(&mut [0; 1024]).await.unwrap() > 0);
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::time::resume();
        while !place.is_overdue() {
            tokio::task::yield_now().await;
        }
        let other = Place::take(&places).unwrap();
        let answer = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
        sock.write_all(answer).await.unwrap();
        while !place.is_answered() {
            tokio::task::yield_now().await;
        }
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert!(!load.is_finished());
        other.leave();
        assert!(load.await.unwrap().unwrap().ends_with(b"ok"));
    }

    #[tokio::test]
    async fn an_unreachable_first_address_falls_through_to_the_next() {
        let (addr, _) = start_origin(1).await;
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead = closed.local_addr().unwrap();
        drop(closed);
        upstream()
            .fetch(&get(addr), Way::Direct(&[dead, addr]), 1024)
            .await
            .unwrap();
    }
}
