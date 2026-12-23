//! What SkyMux shows its own browser window in the place of a website's certificate.

use anyhow::Result;
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use rcgen::{CertificateParams, KeyPair};
use ring::digest::{digest, SHA256};
use rustls::crypto::ring::{default_provider, sign::any_ecdsa_type};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::server::{ClientHello, ResolvesServerCert, ServerSessionMemoryCache};
use rustls::sign::{CertifiedKey, SigningKey};
use rustls::ServerConfig;
use std::sync::{Arc, Mutex, PoisonError};
use tokio_rustls::TlsAcceptor;

const MAX_SESSIONS: usize = 256;

pub(super) struct Identity {
    /// Of the key, in base64. The window's browser accepts nothing else, and no other browser
    /// accepts this.
    pub(super) key_hash: String,
    tls: Mutex<ServerConfig>,
    key: KeyPair,
    signing_key: Arc<dyn SigningKey>,
}

impl Identity {
    pub(super) fn new() -> Result<Self> {
        let key = KeyPair::generate()?;
        let hash = digest(&SHA256, &key.public_key_der());
        let der = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(key.serialize_der()));
        let mut tls = ServerConfig::builder_with_provider(Arc::new(default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(Nobody));
        tls.alpn_protocols = vec![b"h2".to_vec()];
        tls.session_storage = ServerSessionMemoryCache::new(MAX_SESSIONS);
        Ok(Self {
            key_hash: STANDARD.encode(hash),
            tls: Mutex::new(tls),
            key,
            signing_key: any_ecdsa_type(&der)?,
        })
    }

    /// Takes the place of `host`, and of no other.
    pub(super) fn acceptor(&self, host: &str) -> Result<TlsAcceptor> {
        let certificate = CertificateParams::new(vec![host.to_string()])?;
        let certificate = certificate.self_signed(&self.key)?;
        let chain = vec![certificate.der().clone()];
        let shown = CertifiedKey::new(chain, self.signing_key.clone());
        let tls = self.tls.lock().unwrap_or_else(PoisonError::into_inner);
        let mut tls = tls.clone();
        tls.cert_resolver = Arc::new(Shown {
            host: host.to_string(),
            key: Arc::new(shown),
        });
        Ok(TlsAcceptor::from(Arc::new(tls)))
    }
}

#[derive(Debug)]
struct Nobody;

impl ResolvesServerCert for Nobody {
    fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        None
    }
}

#[derive(Debug)]
struct Shown {
    host: String,
    key: Arc<CertifiedKey>,
}

impl ResolvesServerCert for Shown {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let name = hello.server_name()?;
        name.eq_ignore_ascii_case(&self.host)
            .then(|| self.key.clone())
    }
}
