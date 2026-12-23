//! Origin server and load generator for the benchmark.
//!
//! They speak a 9-byte request (`op`, big-endian `u64` length) instead of HTTP so that almost no
//! time goes into the harness itself. The same protocol runs over plain TCP and over TLS.

use anyhow::{bail, ensure, Result};
use rustls::pki_types::ServerName;
use rustls::ClientConfig;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{TlsAcceptor, TlsConnector};

const OP_DOWNLOAD: u8 = b'D';
const OP_UPLOAD: u8 = b'U';
const BUF_LEN: usize = 256 * 1024;

/// Accept connections forever, wrapping them in TLS when `tls` is set.
pub async fn serve_origin(listener: TcpListener, tls: Option<TlsAcceptor>) {
    let payload: Arc<[u8]> =
        crate::origin_fixtures::make_payload("skymux-bench", BUF_LEN, false).into();
    while let Ok((tcp, _)) = listener.accept().await {
        let _ = tcp.set_nodelay(true);
        let payload = payload.clone();
        let tls = tls.clone();
        tokio::spawn(async move {
            // A client that goes away mid-request is part of the blackhole scenarios.
            let _ = match tls {
                Some(acceptor) => match acceptor.accept(tcp).await {
                    Ok(s) => serve_conn(s, &payload).await,
                    Err(_) => Ok(()),
                },
                None => serve_conn(tcp, &payload).await,
            };
        });
    }
}

async fn serve_conn<S: AsyncRead + AsyncWrite + Unpin>(mut s: S, payload: &[u8]) -> Result<()> {
    let mut req = [0u8; 9];
    while s.read_exact(&mut req).await.is_ok() {
        let mut left = u64::from_be_bytes(req[1..].try_into()?);
        match req[0] {
            OP_DOWNLOAD => {
                while left > 0 {
                    let n = left.min(payload.len() as u64) as usize;
                    s.write_all(&payload[..n]).await?;
                    left -= n as u64;
                }
                s.flush().await?;
            }
            OP_UPLOAD => {
                let mut buf = vec![0u8; BUF_LEN];
                while left > 0 {
                    let want = left.min(buf.len() as u64) as usize;
                    let n = s.read(&mut buf[..want]).await?;
                    ensure!(n > 0, "upload ended early");
                    left -= n as u64;
                }
                s.write_all(b"K").await?;
                s.flush().await?;
            }
            op => bail!("unknown op {op}"),
        }
    }
    Ok(())
}

fn request(op: u8, len: u64) -> [u8; 9] {
    let mut req = [0u8; 9];
    req[0] = op;
    req[1..].copy_from_slice(&len.to_be_bytes());
    req
}

/// How the load generator reaches the origin.
#[derive(Clone)]
pub struct Route {
    /// SOCKS5 proxy to go through, or `None` to dial the origin directly.
    pub socks: Option<SocketAddr>,
    pub origin: SocketAddr,
    /// Set to run the request inside TLS, as a browser would.
    pub tls: Option<Arc<ClientConfig>>,
}

pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

impl Route {
    pub async fn connect(&self) -> Result<Box<dyn Stream>> {
        let tcp = match self.socks {
            Some(proxy) => socks5_connect(proxy, self.origin).await?,
            None => TcpStream::connect(self.origin).await?,
        };
        tcp.set_nodelay(true)?;
        Ok(match &self.tls {
            Some(cfg) => {
                let name = ServerName::try_from("localhost")?;
                Box::new(TlsConnector::from(cfg.clone()).connect(name, tcp).await?)
            }
            None => Box::new(tcp),
        })
    }

    /// Open a new connection and fetch `len` bytes; returns the time to the first and last byte.
    pub async fn fetch(&self, len: u64) -> Result<Fetched> {
        let start = Instant::now();
        let mut s = self.connect().await?;
        fetch_on(&mut s, len, start).await
    }

    pub async fn upload(&self, len: u64) -> Result<()> {
        let mut s = self.connect().await?;
        s.write_all(&request(OP_UPLOAD, len)).await?;
        let buf = vec![0x5a; BUF_LEN];
        let mut left = len;
        while left > 0 {
            let n = left.min(buf.len() as u64) as usize;
            s.write_all(&buf[..n]).await?;
            left -= n as u64;
        }
        s.flush().await?;
        let mut ack = [0u8; 1];
        s.read_exact(&mut ack).await?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Fetched {
    pub first_byte: Duration,
    pub total: Duration,
}

pub async fn fetch_on<S: AsyncRead + AsyncWrite + Unpin + ?Sized>(
    s: &mut S,
    len: u64,
    start: Instant,
) -> Result<Fetched> {
    s.write_all(&request(OP_DOWNLOAD, len)).await?;
    s.flush().await?;
    let mut buf = vec![0u8; (len as usize).min(BUF_LEN)];
    let mut got = 0u64;
    let mut first_byte = None;
    while got < len {
        let n = s.read(&mut buf).await?;
        ensure!(n > 0, "connection closed after {got} of {len} bytes");
        first_byte.get_or_insert_with(|| start.elapsed());
        got += n as u64;
    }
    Ok(Fetched {
        first_byte: first_byte.unwrap_or_else(|| start.elapsed()),
        total: start.elapsed(),
    })
}

async fn socks5_connect(proxy: SocketAddr, target: SocketAddr) -> Result<TcpStream> {
    let SocketAddr::V4(target) = target else {
        bail!("the benchmark only dials IPv4 origins");
    };
    let mut s = TcpStream::connect(proxy).await?;
    s.set_nodelay(true)?;
    s.write_all(&[5, 1, 0]).await?;
    let mut method = [0u8; 2];
    s.read_exact(&mut method).await?;
    ensure!(method == [5, 0], "SOCKS5 proxy refused no-auth");
    let mut req = [5, 1, 0, 1, 0, 0, 0, 0, 0, 0];
    req[4..8].copy_from_slice(&target.ip().octets());
    req[8..].copy_from_slice(&target.port().to_be_bytes());
    s.write_all(&req).await?;
    let mut rep = [0u8; 10];
    s.read_exact(&mut rep).await?;
    ensure!(rep[1] == 0, "SOCKS5 connect failed with code {}", rep[1]);
    Ok(s)
}
