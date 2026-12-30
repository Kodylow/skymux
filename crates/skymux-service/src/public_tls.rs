//! TLS to services on the public internet, such as Stripe and a hosted database.

use std::sync::{Arc, LazyLock};

static CLIENT_CONFIG: LazyLock<Arc<rustls::ClientConfig>> = LazyLock::new(|| {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    Arc::new(
        rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .expect("default TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth(),
    )
});

/// Shared TLS config so callers skip rebuilding the root store and reuse TLS session tickets.
pub(crate) fn client_config() -> Arc<rustls::ClientConfig> {
    Arc::clone(&CLIENT_CONFIG)
}
