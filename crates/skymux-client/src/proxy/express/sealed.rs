//! Express through a sealed service that nobody can look into, not even whoever runs the relay.
//!
//! The service is behind the relay, which passes on a TLS connection that it cannot read. Before
//! the first address goes out, the service's hardware has to prove which program it runs and that
//! this connection ends inside it. See `skymux_net::EnclaveTrust` and `skymux_proto::express`.
//!
//! Proving takes several round trips, so it happens ahead of time and one proven connection always
//! waits. A page then takes a single round trip, as it does from an open relay.

use crate::proxy::bridge::bridge_stream;
use anyhow::{anyhow, Context as _, Result};
use bytes::BytesMut;
use ring::digest::{digest, SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::Resumption;
use rustls::crypto::{ring::default_provider, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use skymux_core::{CarrierPool, StreamEvent};
use skymux_net::{parse_server_name, AttestationError, EnclaveTrust, MAX_ATTESTATION_BYTES};
use skymux_proto::express::{ExpressRequest, SealedRequest, SEALED_HOST, SEALED_PORT};
use skymux_proto::MAX_CHUNK_LEN;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Waker};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, DuplexStream, ReadBuf};
use tokio::sync::Notify;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;
use tracing::warn;

/// Longest wait for a connection and its proof.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// The service closes a connection that has waited for 30 minutes.
const MAX_SPARE_AGE: Duration = Duration::from_secs(25 * 60);
/// Pauses after failing to get a connection ready, doubling from the first to the second.
const RETRY_PAUSES: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(120)];
/// Bytes that wait between TLS and the tunnel.
const PIPE_BYTES: usize = 4 * MAX_CHUNK_LEN;

/// The relay finds out how fast the link is right after connecting, but only while no stream is
/// open. A page needs one round trip more without that.
const FIRST_PAUSE: Duration = Duration::from_secs(2);

/// Limits how long a key that was somehow stolen from an enclave is of use.
const PROOF_LASTS: Duration = Duration::from_secs(24 * 60 * 60);
/// How often to look whether the waiting connection is still there. It sends nothing.
const SPARE_CHECK: Duration = Duration::from_secs(20);
const OFFLINE_CHECK: Duration = Duration::from_secs(1);

type Connection = TlsStream<DuplexStream>;

/// Why a page could not be asked for.
#[derive(Debug)]
pub(super) enum SealedError {
    Unreachable(anyhow::Error),
    /// Something answered, but not a service to believe. It has not been told anything.
    NotProven(AttestationError),
}

impl From<anyhow::Error> for SealedError {
    fn from(e: anyhow::Error) -> Self {
        Self::Unreachable(e)
    }
}

#[derive(Default)]
struct State {
    /// The hash of the certificate that the hardware vouched for, and when it did.
    proven: Option<([u8; 32], Instant)>,
    /// A connection to a proven service.
    spare: Option<Connection>,
}

pub(crate) struct SealedExpress {
    pool: Arc<CarrierPool>,
    trust: EnclaveTrust,
    tls: TlsConnector,
    server_name: ServerName<'static>,
    state: Mutex<State>,
    spare_taken: Notify,
}

impl SealedExpress {
    pub(crate) fn new(pool: Arc<CarrierPool>, trust: EnclaveTrust) -> Result<Self> {
        let provider = Arc::new(default_provider());
        let mut tls = ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(CheckedLater(provider)))
            .with_no_client_auth();
        // Every connection has to show the certificate.
        tls.resumption = Resumption::disabled();
        Ok(Self {
            pool,
            trust,
            tls: TlsConnector::from(Arc::new(tls)),
            server_name: parse_server_name(SEALED_HOST)?,
            state: Mutex::default(),
            spare_taken: Notify::new(),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keeps a proven connection waiting for the next page. Never returns.
    pub(crate) async fn keep_ready(self: Arc<Self>) {
        let mut pause = RETRY_PAUSES[0];
        self.online().await;
        tokio::time::sleep(FIRST_PAUSE).await;
        loop {
            // Opening a stream makes the carriers dial at once, which must not happen again and
            // again while there is no Wi-Fi.
            self.online().await;
            match self.connect().await {
                Ok(connection) => {
                    pause = RETRY_PAUSES[0];
                    self.state().spare = Some(connection);
                    // Afterwards the next one replaces it, even if nobody took it.
                    let _ = tokio::time::timeout(MAX_SPARE_AGE, self.spare_gone()).await;
                }
                Err(e) => {
                    match e {
                        SealedError::NotProven(e) => warn!("refused a sealed server: {e}"),
                        SealedError::Unreachable(e) => warn!("no sealed server: {e:#}"),
                    }
                    tokio::time::sleep(pause).await;
                    pause = (pause * 2).min(RETRY_PAUSES[1]);
                }
            }
        }
    }

    /// Waits until the waiting connection was taken or has ended.
    async fn spare_gone(&self) {
        loop {
            let taken = self.spare_taken.notified();
            if tokio::time::timeout(SPARE_CHECK, taken).await.is_ok() {
                return;
            }
            if !self.state().spare.as_mut().is_some_and(is_open) {
                return;
            }
        }
    }

    /// Waits until the relay is connected.
    async fn online(&self) {
        while self.pool.metrics().await.healthy_carriers == 0 {
            tokio::time::sleep(OFFLINE_CHECK).await;
        }
    }

    /// Ask for a page. Nothing leaves this device before the service has proven itself.
    pub(super) async fn load(&self, request: ExpressRequest) -> Result<SealedPage, SealedError> {
        let mut spare = self.state().spare.take();
        self.spare_taken.notify_one();
        let mut connection = match spare.take_if(is_open) {
            Some(spare) => spare,
            None => self.connect().await?,
        };
        send(&mut connection, &SealedRequest::Load(request)).await?;
        Ok(SealedPage(connection))
    }

    /// A connection that ends inside a service to believe.
    async fn connect(&self) -> Result<Connection, SealedError> {
        let connecting = tokio::time::timeout(CONNECT_TIMEOUT, async {
            let tunnel = self.pool.open_stream(SEALED_HOST, SEALED_PORT).await?;
            let (near, far) = tokio::io::duplex(PIPE_BYTES);
            tokio::spawn(bridge_stream(far, tunnel, None));
            let tls = self.tls.connect(self.server_name.clone(), near).await;
            self.prove(tls.context("connect to the sealed server")?)
                .await
        });
        let timed_out = |_| anyhow!("the sealed server took too long to answer");
        connecting.await.map_err(timed_out)?
    }

    /// Check that `connection` ends inside a service to believe. The hardware vouches for the
    /// certificate once, and TLS then shows on every connection that the other end has its key.
    async fn prove(&self, mut connection: Connection) -> Result<Connection, SealedError> {
        let (_, tls) = connection.get_ref();
        let certificate = tls.peer_certificates().and_then(<[_]>::first);
        let certificate = certificate.context("the sealed server has no certificate")?;
        let mut hash = [0; 32];
        hash.copy_from_slice(digest(&SHA256, certificate).as_ref());
        let proven = self.state().proven;
        if proven.is_some_and(|(known, at)| known == hash && at.elapsed() < PROOF_LASTS) {
            return Ok(connection);
        }
        let mut challenge = [0; 32];
        let random = SystemRandom::new().fill(&mut challenge);
        random.map_err(|_| anyhow!("no random numbers available"))?;
        send(&mut connection, &SealedRequest::Prove { challenge }).await?;
        let document = read_document(&mut connection).await?;
        self.trust
            .verify(&document, &challenge, &hash, UnixTime::now())
            .map_err(SealedError::NotProven)?;
        self.state().proven = Some((hash, Instant::now()));
        Ok(connection)
    }
}

async fn send(connection: &mut Connection, request: &SealedRequest) -> Result<()> {
    let request = serde_json::to_vec(request)?;
    let len = u32::try_from(request.len())?.to_le_bytes();
    connection.write_all(&[&len[..], &request].concat()).await?;
    Ok(connection.flush().await?)
}

async fn read_document(connection: &mut Connection) -> Result<Vec<u8>, SealedError> {
    let lost = |e| SealedError::Unreachable(anyhow::Error::new(e));
    let len = connection.read_u32_le().await.map_err(lost)? as usize;
    if len > MAX_ATTESTATION_BYTES {
        return Err(SealedError::NotProven(AttestationError::Malformed));
    }
    let mut document = vec![0; len];
    connection.read_exact(&mut document).await.map_err(lost)?;
    Ok(document)
}

/// Whether a connection that has been waiting is still there. The service says nothing on its own,
/// so anything to read is the end.
fn is_open(connection: &mut Connection) -> bool {
    let mut context = Context::from_waker(Waker::noop());
    let read = Pin::new(connection).poll_read(&mut context, &mut ReadBuf::new(&mut [0]));
    read.is_pending()
}

/// A page on its way from the service.
pub(super) struct SealedPage(Connection);

impl SealedPage {
    /// The next part. `Fin` comes only when the service itself said that the page is whole: TLS
    /// reports a connection that was cut off as an error.
    pub(super) async fn recv(&mut self) -> Option<StreamEvent> {
        let mut chunk = BytesMut::with_capacity(MAX_CHUNK_LEN);
        match self.0.read_buf(&mut chunk).await.ok()? {
            0 => Some(StreamEvent::Fin),
            _ => Some(StreamEvent::Data(chunk.freeze())),
        }
    }
}

/// Accepts any certificate, because the service makes its own and [`SealedExpress::prove`] checks
/// it. TLS still makes sure that the other end has the certificate's key.
#[derive(Debug)]
struct CheckedLater(Arc<CryptoProvider>);

impl ServerCertVerifier for CheckedLater {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.2 is not in use".to_string()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}
