//! Loads things from a package registry over this device's own encrypted connections, which the relay
//! can't read. Connections are used again, and small things are asked for several at a time.

use anyhow::{anyhow, bail, ensure, Context, Result};
use flate2::read::MultiGzDecoder;
use rustls::ClientConfig;
use skymux_net::{parse_server_name, Head};
use std::future::Future;
use std::io::Read;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, DuplexStream,
};
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;

/// Opens a connection to port 443 of a website, the way SkyMux carries all others.
pub(crate) type Dial = Arc<
    dyn Fn(&'static str) -> Pin<Box<dyn Future<Output = Result<DuplexStream>> + Send>>
        + Send
        + Sync,
>;

type Connection = BufReader<TlsStream<DuplexStream>>;

/// Connections to one registry at once.
const CONNECTIONS: usize = 48;
/// Requests to send on one connection without waiting for the answers. More would wait too long
/// behind a slow one.
const AT_ONCE: usize = 8;
/// Registries close quiet connections after a minute or so.
const IDLE: Duration = Duration::from_secs(20);
/// Nothing new for this long ends a request.
const SILENCE: Duration = Duration::from_secs(60);
const MAX_HEAD_BYTES: usize = 64 * 1024;
const TRIES: usize = 3;

/// An answer that was read as a whole.
pub(super) struct Answer {
    pub(super) status: u16,
    /// Unpacked, if it came packed.
    pub(super) body: Vec<u8>,
}

pub(super) struct Origin {
    pub(super) host: &'static str,
    dial: Dial,
    tls: Arc<ClientConfig>,
    idle: Mutex<Vec<(Instant, Connection)>>,
    places: Semaphore,
}

/// Reads up to the end of an HTTP head.
pub(super) async fn read_head(from: &mut (impl AsyncBufRead + Unpin)) -> Result<Head> {
    let mut raw = Vec::new();
    loop {
        let before = raw.len();
        let room = (MAX_HEAD_BYTES - before) as u64;
        let mut line = (&mut *from).take(room);
        let len = timeout(SILENCE, line.read_until(b'\n', &mut raw)).await??;
        ensure!(len > 0, "the connection ended early");
        if raw[before..] == *b"\r\n" {
            return Head::parse(&raw).context("not HTTP");
        }
    }
}

/// How the end of a body shows.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Length {
    Known(u64),
    Chunked,
    UntilClose,
}

impl Length {
    pub(super) fn of_answer(head: &Head) -> Result<Self> {
        if matches!(head.status(), Some(100..=199 | 204 | 304)) {
            return Ok(Self::Known(0));
        }
        Ok(match Self::of_request(head)? {
            Self::Known(0) if head.header("content-length").is_none() => Self::UntilClose,
            length => length,
        })
    }

    pub(super) fn of_request(head: &Head) -> Result<Self> {
        if head.is_chunked() {
            return Ok(Self::Chunked);
        }
        let len = head.header("content-length").map(str::parse).transpose()?;
        Ok(Self::Known(len.unwrap_or(0)))
    }
}

async fn copy_exactly(
    from: &mut (impl AsyncBufRead + Unpin),
    to: &mut (impl AsyncWrite + Unpin),
    mut len: u64,
) -> Result<()> {
    while len > 0 {
        let got = timeout(SILENCE, from.fill_buf()).await??;
        ensure!(!got.is_empty(), "the connection ended early");
        let n = got.len().min(usize::try_from(len).unwrap_or(usize::MAX));
        to.write_all(&got[..n]).await?;
        from.consume(n);
        len -= n as u64;
    }
    Ok(())
}

async fn read_line(from: &mut (impl AsyncBufRead + Unpin)) -> Result<String> {
    let mut line = Vec::new();
    timeout(
        SILENCE,
        (&mut *from).take(1024).read_until(b'\n', &mut line),
    )
    .await??;
    ensure!(line.ends_with(b"\n"), "a line is too long or missing");
    Ok(String::from_utf8(line)?.trim().to_string())
}

/// Copies a body, without the marks between its chunks.
pub(super) async fn copy_body(
    from: &mut (impl AsyncBufRead + Unpin),
    to: &mut (impl AsyncWrite + Unpin),
    length: Length,
) -> Result<()> {
    match length {
        Length::Known(len) => copy_exactly(from, to, len).await,
        Length::UntilClose => {
            while let Ok(got) = timeout(SILENCE, from.fill_buf()).await? {
                if got.is_empty() {
                    return Ok(());
                }
                to.write_all(got).await?;
                let n = got.len();
                from.consume(n);
            }
            bail!("the connection broke")
        }
        Length::Chunked => loop {
            let line = read_line(from).await?;
            let len = u64::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16)?;
            if len == 0 {
                while !read_line(from).await?.is_empty() {}
                return Ok(());
            }
            copy_exactly(from, to, len).await?;
            ensure!(read_line(from).await?.is_empty(), "a chunk is too long");
        },
    }
}

/// Collects a body of limited size.
pub(super) struct Limited {
    pub(super) bytes: Vec<u8>,
    pub(super) max: usize,
}

impl AsyncWrite for Limited {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        data: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::task::Poll::Ready(if self.bytes.len() + data.len() > self.max {
            Err(std::io::Error::other("longer than expected"))
        } else {
            self.bytes.extend_from_slice(data);
            Ok(data.len())
        })
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

/// Unpacks a body that came with this `Content-Encoding`.
pub(super) fn unpack(encoding: Option<&str>, body: Vec<u8>, max: usize) -> Result<Vec<u8>> {
    match encoding {
        None => Ok(body),
        Some("gzip") => {
            let mut unpacked = Vec::new();
            let mut reader = MultiGzDecoder::new(&body[..]).take(max as u64 + 1);
            reader.read_to_end(&mut unpacked)?;
            ensure!(unpacked.len() <= max, "longer than expected");
            Ok(unpacked)
        }
        Some(other) => Err(anyhow!("packed as {other}")),
    }
}

/// An answer whose body is still to be read.
pub(super) struct Opened<'a> {
    pub(super) head: Head,
    pub(super) length: Length,
    origin: &'a Origin,
    connection: Connection,
    _place: SemaphorePermit<'a>,
}

impl Opened<'_> {
    pub(super) async fn copy_to(mut self, to: &mut (impl AsyncWrite + Unpin)) -> Result<()> {
        copy_body(&mut self.connection, to, self.length).await?;
        self.origin
            .put_back(&self.head, self.length, self.connection);
        Ok(())
    }

    /// The whole body, as it came.
    pub(super) async fn read(self, max: usize) -> Result<Vec<u8>> {
        let mut body = Limited {
            bytes: Vec::new(),
            max,
        };
        self.copy_to(&mut body).await?;
        Ok(body.bytes)
    }
}

impl Origin {
    pub(super) fn new(host: &'static str, dial: Dial, tls: Arc<ClientConfig>) -> Self {
        Self {
            host,
            dial,
            tls,
            idle: Mutex::default(),
            places: Semaphore::new(CONNECTIONS),
        }
    }

    fn take_idle(&self) -> Option<Connection> {
        let mut idle = self.idle.lock().unwrap_or_else(PoisonError::into_inner);
        idle.retain(|(since, _)| since.elapsed() < IDLE);
        idle.pop().map(|(_, connection)| connection)
    }

    fn put_back(&self, head: &Head, length: Length, connection: Connection) {
        let closes = head
            .header("connection")
            .is_some_and(|v| v.eq_ignore_ascii_case("close"));
        if !closes && length != Length::UntilClose {
            let mut idle = self.idle.lock().unwrap_or_else(PoisonError::into_inner);
            idle.push((Instant::now(), connection));
        }
    }

    async fn connect(&self) -> Result<Connection> {
        let connecting = async {
            let plain = (self.dial)(self.host).await?;
            let name = parse_server_name(self.host)?;
            let tls = TlsConnector::from(self.tls.clone())
                .connect(name, plain)
                .await?;
            anyhow::Ok(BufReader::with_capacity(32 * 1024, tls))
        };
        timeout(SILENCE, connecting).await?
    }

    /// Sends one request, and returns once the head of the answer is here. `head` is everything but
    /// the `Host`. Asking twice must do no harm.
    pub(super) async fn open(&self, head: &str, body: &[u8]) -> Result<Opened<'_>> {
        let place = self.places.acquire().await?;
        let (first, rest) = head.split_once("\r\n").context("not a request")?;
        let request = format!("{first}\r\nHost: {}\r\n{rest}\r\n", self.host);
        let request = [request.as_bytes(), body].concat();
        let mut tries = 0;
        loop {
            tries += 1;
            // An idle connection may be closed by now. The last try is on a new one.
            let idle = (tries < TRIES).then(|| self.take_idle()).flatten();
            let asked = async {
                let mut connection = match idle {
                    Some(connection) => connection,
                    None => self.connect().await?,
                };
                connection.write_all(&request).await?;
                connection.flush().await?;
                let head = read_head(&mut connection).await?;
                anyhow::Ok((head, connection))
            };
            match asked.await {
                Ok((head, connection)) => {
                    return Ok(Opened {
                        length: Length::of_answer(&head)?,
                        head,
                        origin: self,
                        connection,
                        _place: place,
                    })
                }
                Err(e) if tries == TRIES => return Err(e),
                Err(_) => {}
            }
        }
    }

    /// Loads each of `paths`, in any order, and hands every answer to `take`. Fails if one of them
    /// can't be loaded.
    pub(super) async fn get_all(
        self: &Arc<Self>,
        paths: Vec<String>,
        accept: &'static str,
        max: usize,
        mut take: impl FnMut(&str, Answer) -> Result<()>,
    ) -> Result<()> {
        let mut loading = JoinSet::new();
        for some in paths.chunks(AT_ONCE) {
            let (origin, some) = (self.clone(), some.to_vec());
            loading.spawn(async move { origin.get_some(some, accept, max).await });
        }
        while let Some(answers) = loading.join_next().await {
            for (path, answer) in answers?? {
                take(&path, answer)?;
            }
        }
        Ok(())
    }

    /// Loads a few things over one connection.
    async fn get_some(
        self: Arc<Self>,
        mut paths: Vec<String>,
        accept: &str,
        max: usize,
    ) -> Result<Vec<(String, Answer)>> {
        let _place = self.places.acquire().await?;
        let mut answers = Vec::new();
        let mut tries = 0;
        while !paths.is_empty() {
            tries += 1;
            let before = answers.len();
            let idle = (tries < TRIES).then(|| self.take_idle()).flatten();
            let result = self.ask_for(&paths, accept, max, idle, &mut answers).await;
            let got = answers.len() - before;
            paths.drain(..got);
            // A server may end a connection after some answers. That is no failure.
            if got > 0 {
                tries = 0;
            } else if tries == TRIES {
                return Err(result.err().unwrap_or_else(|| anyhow!("no answer")));
            }
        }
        Ok(answers)
    }

    async fn ask_for(
        &self,
        paths: &[String],
        accept: &str,
        max: usize,
        idle: Option<Connection>,
        answers: &mut Vec<(String, Answer)>,
    ) -> Result<()> {
        let mut connection = match idle {
            Some(connection) => connection,
            None => self.connect().await?,
        };
        let host = self.host;
        let requests = paths.iter().map(|path| {
            format!(
                "GET {path} HTTP/1.1\r\nHost: {host}\r\nAccept: {accept}\r\n\
                 Accept-Encoding: gzip\r\nUser-Agent: skymux\r\n\r\n"
            )
        });
        connection
            .write_all(requests.collect::<String>().as_bytes())
            .await?;
        connection.flush().await?;
        for (i, path) in paths.iter().enumerate() {
            let head = read_head(&mut connection).await?;
            let length = Length::of_answer(&head)?;
            let mut body = Limited {
                bytes: Vec::new(),
                max,
            };
            copy_body(&mut connection, &mut body, length).await?;
            let answer = Answer {
                status: head.status().unwrap_or(0),
                body: unpack(head.header("content-encoding"), body.bytes, max)?,
            };
            answers.push((path.clone(), answer));
            if i + 1 == paths.len() {
                self.put_back(&head, length, connection);
                break;
            }
        }
        Ok(())
    }
}
