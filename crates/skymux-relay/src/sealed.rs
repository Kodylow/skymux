//! Express in a sealed computer, such as an AWS Nitro Enclave, that not even its owner can look
//! into.
//!
//! The service makes its own TLS key when it starts and never writes it down. A client first has the
//! hardware prove which program is running and that the key belongs to it, and only then sends an
//! address. So the relay, and the computer that carries the traffic, learn which sites the service
//! connects to, as they do for private browsing, but not which pages or what is on them. The wire
//! format is in `skymux_proto::express`.

use crate::config::RelayConfig;
use crate::dns::{build_edge_tls_config, DnsCache};
use crate::edge::OriginFetcher;
use crate::express::{self, Answer};
use crate::origin::Io;
use crate::owner::Owner;
use anyhow::{ensure, Context, Result};
use bytes::Bytes;
use rcgen::{CertificateParams, KeyPair};
use ring::digest::{digest, SHA256};
use rustls::ServerConfig;
use skymux_net::tune_tcp_stream;
use skymux_proto::express::{SealedRequest, MAX_SEALED_REQUEST_BYTES, SEALED_HOST};
use std::future::Future;
use std::io;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_rustls::server::TlsStream;
use tokio_rustls::TlsAcceptor;
#[cfg(target_os = "linux")]
use tokio_vsock::{VsockListener, VsockStream};
use tracing::{debug, info};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a connection may wait for its next request. Clients keep one ready, so that a page
/// needs a single round trip.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Ends a connection whose reader has stopped reading.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Hardware that can prove which program is running.
pub trait Attester: Send + Sync + 'static {
    /// A signed document that names the program and repeats both values. The caller's `challenge`
    /// shows that the document is new, and `statement` is what this program says.
    fn attest(&self, challenge: &[u8; 32], statement: &[u8; 32]) -> Result<Vec<u8>>;
}

/// Where devices come from.
trait Accept {
    type Link: Io + 'static;
    fn accept(&self) -> impl Future<Output = io::Result<Self::Link>> + Send;
}

impl Accept for TcpListener {
    type Link = TcpStream;

    async fn accept(&self) -> io::Result<TcpStream> {
        let (tcp, _) = self.accept().await?;
        let _ = tune_tcp_stream(&tcp);
        Ok(tcp)
    }
}

#[cfg(target_os = "linux")]
impl Accept for VsockListener {
    type Link = VsockStream;

    async fn accept(&self) -> io::Result<VsockStream> {
        Ok(self.accept().await?.0)
    }
}

struct Service {
    tls: TlsAcceptor,
    /// The hash of the TLS certificate, which the hardware vouches for.
    certificate_hash: [u8; 32],
    attester: Arc<dyn Attester>,
    origin: OriginFetcher,
}

/// Run the service on `config.listen_addr`, or behind the bridge in an enclave. It ignores the settings about tunnels.
pub async fn run_sealed(config: RelayConfig, attester: Arc<dyn Attester>) -> Result<()> {
    let key = KeyPair::generate()?;
    let certificate = CertificateParams::new(vec![SEALED_HOST.to_string()])?.self_signed(&key)?;
    let hash = digest(&SHA256, certificate.der());
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(
            vec![certificate.der().clone()],
            rustls_pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        )?;
    // Every connection shows the certificate again, because that is what clients check.
    tls.send_tls13_tickets = 0;

    let config = Arc::new(RelayConfig {
        express_pages: true,
        https_only: true,
        ..config
    });
    let service = Arc::new(Service {
        tls: TlsAcceptor::from(Arc::new(tls)),
        certificate_hash: hash.as_ref().try_into()?,
        attester,
        origin: OriginFetcher {
            dns_cache: Arc::new(DnsCache::new(
                config.dns_cache_ttl_secs,
                config.effective_dns_cache_max_entries(),
            )),
            upstream: build_edge_tls_config(config.edge_ca_cert.as_ref())?,
            owner: None,
            config: config.clone(),
        },
    });
    #[cfg(target_os = "linux")]
    if config.in_enclave {
        let bridge = crate::vsock::listen(crate::vsock::PAGES_PORT)?;
        info!("sealed Express is listening for the bridge");
        return service.serve_all(bridge, &config).await;
    }
    let listener = TcpListener::bind(&config.listen_addr)
        .await
        .with_context(|| format!("cannot listen on {}", config.listen_addr))?;
    info!(listen = %listener.local_addr()?, "sealed Express is listening");
    service.serve_all(listener, &config).await
}

impl Service {
    async fn serve_all(self: Arc<Self>, listener: impl Accept, config: &RelayConfig) -> Result<()> {
        let slots = Arc::new(Semaphore::new(config.connection_limit()));
        // Ends the connections too when the service is stopped.
        let mut connections = JoinSet::new();
        for number in 0.. {
            while connections.try_join_next().is_some() {}
            let slot = slots.clone().acquire_owned().await?;
            let device = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(e) => {
                    debug!(error = %e, "accept failed");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            };
            let service = self.clone();
            connections.spawn(async move {
                let _slot = slot;
                if let Err(e) = service.serve(device, number).await {
                    debug!(error = %e, "connection ended");
                }
            });
        }
        Ok(())
    }

    async fn serve(&self, device: impl Io, number: u64) -> Result<()> {
        let handshake = self.tls.accept(device);
        let mut tls = tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake).await??;
        loop {
            let next = tokio::time::timeout(IDLE_TIMEOUT, read_request(&mut tls));
            match next.await?? {
                SealedRequest::Prove { challenge } => {
                    let (attester, statement) = (self.attester.clone(), self.certificate_hash);
                    let work = move || attester.attest(&challenge, &statement);
                    let document = tokio::task::spawn_blocking(work).await??;
                    tls.write_u32_le(document.len().try_into()?).await?;
                    tls.write_all(&document).await?;
                    tls.flush().await?;
                }
                SealedRequest::Load(request) => {
                    // The service cannot tell people apart, so each connection counts as one.
                    let owner = Owner::Session(number);
                    express::answer(&mut tls, request, self.origin.clone(), owner, None).await?;
                    // Only a page that ends this way is whole.
                    return Ok(tls.shutdown().await?);
                }
            }
        }
    }
}

async fn read_request(tls: &mut TlsStream<impl Io>) -> Result<SealedRequest> {
    let len = tls.read_u32_le().await? as usize;
    ensure!(len <= MAX_SEALED_REQUEST_BYTES, "request too long");
    let mut request = vec![0; len];
    tls.read_exact(&mut request).await?;
    Ok(serde_json::from_slice(&request)?)
}

impl<S: Io> Answer for &mut TlsStream<S> {
    /// Writing waits for room by itself.
    async fn ready(&mut self) {}

    async fn nearly_sent(&mut self, _left: usize) {}

    async fn write(&mut self, bytes: Bytes) -> Result<()> {
        let writing = async {
            self.write_all(&bytes).await?;
            self.flush().await
        };
        Ok(tokio::time::timeout(WRITE_TIMEOUT, writing).await??)
    }
}
