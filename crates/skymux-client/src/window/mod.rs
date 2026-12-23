//! A browser window whose encryption ends in SkyMux on this device, not in the browser.
//!
//! An ordinary private page needs many round trips, one after the other: the browser learns what to
//! ask for only from what has arrived. SkyMux can't shorten that from outside, because it sees
//! encrypted bytes. In this window it speaks to the websites itself, so it can ask for a page's
//! files at the same moment as the page. Everything stays encrypted from this device to the site,
//! and the relay sees what it sees of ordinary browsing.
//!
//! The browser accepts SkyMux in the place of every website because it is started for this window
//! alone with the hash of one key. That key is made when SkyMux starts, is never written down, and
//! no other browser on the device trusts it.
//!
//! What SkyMux can't do as well as the browser, it leaves alone: WebSockets, and sites whose
//! certificate is wrong, that ask for one, or that check which browser they talk to. Those
//! connections pass through encrypted by the browser itself.

mod ahead;
mod early_hello;
mod identity;
mod origins;
mod serve;

use crate::app_stream::AppStream;
use crate::proxy::{bridge_stream, HttpClient, PlainRequest, Route};
use ahead::Ahead;
use anyhow::{Context as _, Result};
use identity::Identity;
use origins::Origins;
use rustls::pki_types::{pem::PemObject, CertificateDer};
use rustls::server::Acceptor;
use rustls::RootCertStore;
use skymux_core::{CarrierPool, MuxStream};
use std::collections::HashSet;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};

const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest client hello, which with post-quantum keys is about 2 KB.
const MAX_HELLO_BYTES: usize = 64 * 1024;
const HTTPS: u16 = 443;

/// Sends the traffic of one browser window, as [`Route`] of a proxy of its own.
pub(crate) struct Window {
    origins: Arc<Origins>,
    ahead: Arc<Ahead>,
    identity: Identity,
    /// Hosts that the browser connects to by itself.
    left_alone: Mutex<HashSet<String>>,
}

impl Window {
    /// `extra_ca` is a file with certificates to trust besides the usual ones.
    pub(crate) fn new(pool: Arc<CarrierPool>, extra_ca: Option<&Path>) -> Result<Self> {
        let mut roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        if let Some(path) = extra_ca {
            let certificates = CertificateDer::pem_file_iter(path)
                .with_context(|| format!("can't read {}", path.display()))?;
            for certificate in certificates {
                roots.add(certificate?)?;
            }
        }
        Ok(Self {
            origins: Origins::new(pool, roots)?,
            ahead: Arc::default(),
            identity: Identity::new()?,
            left_alone: Mutex::default(),
        })
    }

    /// The hash of the window's key, in the form that Chrome takes.
    pub(crate) fn key_hash(&self) -> &str {
        &self.identity.key_hash
    }

    fn left_alone(&self) -> MutexGuard<'_, HashSet<String>> {
        let hosts = self.left_alone.lock();
        hosts.unwrap_or_else(PoisonError::into_inner)
    }

    async fn pass_through<S: AppStream>(
        &self,
        local: S,
        first: Vec<u8>,
        host: &str,
        port: u16,
    ) -> Result<()> {
        let tunnel = self.origins.pool().open_stream(host, port).await?;
        bridge_stream(local, tunnel, Some(first)).await
    }
}

impl Route for Window {
    /// Only for what passes through.
    type Conn = Option<MuxStream>;

    async fn dial(self: &Arc<Self>, host: &str, port: u16) -> Result<Self::Conn> {
        if port != HTTPS {
            return self.origins.pool().open_stream(host, port).await.map(Some);
        }
        if !self.left_alone().contains(host) {
            // Its own first message takes the browser a few milliseconds.
            self.origins.prepare(host);
        }
        Ok(None)
    }

    async fn tunnel<S: AppStream>(
        self: Arc<Self>,
        local: S,
        mut early: Vec<u8>,
        conn: Self::Conn,
        host: &str,
        port: u16,
    ) -> Result<()> {
        if let Some(tunnel) = conn {
            return bridge_stream(local, tunnel, Some(early)).await;
        }
        let (reader, writer) = local.into_halves();
        let mut local = Whole::<S> {
            unread: Vec::new(),
            reader,
            writer,
        };
        let reading = read_hello(&mut local.reader, &mut early);
        let is_ours = tokio::time::timeout(HELLO_TIMEOUT, reading).await?;
        if !is_ours || self.left_alone().contains(host) {
            return self.pass_through(local, early, host, port).await;
        }
        let tls = self.identity.acceptor(host)?;
        local.unread = early;
        serve::serve(self, tls.accept(local).await?, host.to_string()).await
    }

    async fn plain_http(
        self: Arc<Self>,
        client: HttpClient,
        request: PlainRequest,
        conn: Self::Conn,
    ) -> Result<()> {
        let tunnel = conn.context("encrypted sites are not asked in plain text")?;
        self.origins
            .pool()
            .clone()
            .plain_http(client, request, tunnel)
            .await
    }
}

/// Reads the browser's first message into `read`. Returns whether it opens a connection that this
/// window can serve: one for HTTP/2, which leaves out WebSockets.
async fn read_hello(local: &mut (impl AsyncRead + Unpin), read: &mut Vec<u8>) -> bool {
    let mut acceptor = Acceptor::default();
    let mut given = 0;
    loop {
        while given < read.len() {
            match acceptor.read_tls(&mut &read[given..]) {
                Ok(n) if n > 0 => given += n,
                _ => return false,
            }
        }
        match acceptor.accept() {
            Ok(Some(accepted)) => {
                let hello = accepted.client_hello();
                let mut protocols = hello.alpn().into_iter().flatten();
                return hello.server_name().is_some() && protocols.any(|p| p == b"h2");
            }
            Ok(None) if read.len() < MAX_HELLO_BYTES => {}
            _ => return false,
        }
        if !matches!(local.read_buf(read).await, Ok(n) if n > 0) {
            return false;
        }
    }
}

/// An app's connection with both directions in one, and what was already read from it.
struct Whole<S: AppStream> {
    unread: Vec<u8>,
    reader: S::Reader,
    writer: S::Writer,
}

impl<S: AppStream> AppStream for Whole<S> {
    type Reader = S::Reader;
    type Writer = S::Writer;

    /// Without `unread`.
    fn into_halves(self) -> (S::Reader, S::Writer) {
        (self.reader, self.writer)
    }

    fn reset(reader: S::Reader, writer: S::Writer) {
        S::reset(reader, writer);
    }
}

impl<S: AppStream> Unpin for Whole<S> {}

impl<S: AppStream> AsyncRead for Whole<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.unread.is_empty() {
            return Pin::new(&mut self.reader).poll_read(cx, buf);
        }
        let len = self.unread.len().min(buf.remaining());
        buf.put_slice(&self.unread[..len]);
        self.unread.drain(..len);
        Poll::Ready(Ok(()))
    }
}

impl<S: AppStream> AsyncWrite for Whole<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.writer).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.writer).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.writer).poll_shutdown(cx)
    }
}
