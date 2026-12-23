use anyhow::{anyhow, Context, Result};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    KeyPair, KeyUsagePurpose, SanType,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::server::{ServerSessionMemoryCache, WebPkiClientVerifier};
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use rustls_pki_types::pem::PemObject;
use std::fs;
use std::io::{BufReader, Write};
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::sync::Arc;

/// TLS sessions the relay remembers for resumption, at roughly 1 KB each.
const RELAY_TLS_SESSIONS: usize = 8192;

/// Generate a self-contained mTLS PKI (CA + Relay cert + Client cert) using ECDSA P-256.
pub fn generate_mtls_pki(out_dir: &Path, sans: &[String]) -> Result<()> {
    fs::create_dir_all(out_dir)?;

    // 1. CA
    let mut ca_params = CertificateParams::default();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let mut ca_dn = DistinguishedName::new();
    ca_dn.push(DnType::CommonName, "SkyMux Private CA");
    ca_params.distinguished_name = ca_dn;
    let ca_key = KeyPair::generate()?;
    let ca_cert = ca_params.self_signed(&ca_key)?;

    // 2. Relay Server cert
    let mut srv_params = CertificateParams::new(Vec::<String>::new())?;
    let mut srv_dn = DistinguishedName::new();
    srv_dn.push(DnType::CommonName, "SkyMux Relay");
    srv_params.distinguished_name = srv_dn;
    srv_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    for san in sans {
        if let Ok(ip) = san.parse::<IpAddr>() {
            srv_params.subject_alt_names.push(SanType::IpAddress(ip));
        } else {
            srv_params
                .subject_alt_names
                .push(SanType::DnsName(san.clone().try_into()?));
        }
    }
    if srv_params.subject_alt_names.is_empty() {
        srv_params
            .subject_alt_names
            .push(SanType::DnsName("localhost".to_string().try_into()?));
        srv_params
            .subject_alt_names
            .push(SanType::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST)));
    }
    let srv_key = KeyPair::generate()?;
    let srv_cert = srv_params.signed_by(&srv_key, &ca_cert, &ca_key)?;

    // 3. Client cert
    let mut cli_params = CertificateParams::new(Vec::<String>::new())?;
    let mut cli_dn = DistinguishedName::new();
    cli_dn.push(DnType::CommonName, "SkyMux Client");
    cli_params.distinguished_name = cli_dn;
    cli_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
    let cli_key = KeyPair::generate()?;
    let cli_cert = cli_params.signed_by(&cli_key, &ca_cert, &ca_key)?;

    write_file_mode(out_dir.join("ca.crt"), ca_cert.pem().as_bytes(), 0o644)?;
    write_file_mode(
        out_dir.join("ca.key"),
        ca_key.serialize_pem().as_bytes(),
        0o600,
    )?;
    write_file_mode(out_dir.join("relay.crt"), srv_cert.pem().as_bytes(), 0o644)?;
    write_file_mode(
        out_dir.join("relay.key"),
        srv_key.serialize_pem().as_bytes(),
        0o600,
    )?;
    write_file_mode(out_dir.join("client.crt"), cli_cert.pem().as_bytes(), 0o644)?;
    write_file_mode(
        out_dir.join("client.key"),
        cli_key.serialize_pem().as_bytes(),
        0o600,
    )?;
    Ok(())
}

fn write_file_mode(path: impl AsRef<Path>, data: &[u8], mode: u32) -> Result<()> {
    let path = path.as_ref();
    // Create the file with its final mode, rather than narrowing it afterwards, so a private
    // key is never briefly readable by other users. Removing any old file first keeps
    // `create_new` from inheriting its mode or following a symlink left in its place.
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("replace {}", path.display())),
    }
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(mode);
    }
    #[cfg(not(unix))]
    let _ = mode;
    let mut file = opts
        .open(path)
        .with_context(|| format!("create {}", path.display()))?;
    file.write_all(data)?;
    Ok(())
}

fn load_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let f = fs::File::open(path).with_context(|| format!("open cert {}", path.display()))?;
    let mut reader = BufReader::new(f);
    let certs: Vec<_> = CertificateDer::pem_reader_iter(&mut reader)
        .collect::<std::result::Result<_, _>>()
        .with_context(|| format!("parse cert {}", path.display()))?;
    if certs.is_empty() {
        return Err(anyhow!("no certificates found in {}", path.display()));
    }
    Ok(certs)
}

fn load_key(path: &Path) -> Result<PrivateKeyDer<'static>> {
    let f = fs::File::open(path).with_context(|| format!("open key {}", path.display()))?;
    let mut reader = BufReader::new(f);
    match PrivateKeyDer::from_pem_reader(&mut reader) {
        Err(rustls_pki_types::pem::Error::NoItemsFound) => {
            Err(anyhow!("no private key found in {}", path.display()))
        }
        result => result.with_context(|| format!("parse key {}", path.display())),
    }
}

pub fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

pub fn build_server_tls_config(
    ca_cert: &Path,
    cert: &Path,
    key: &Path,
) -> Result<Arc<ServerConfig>> {
    install_crypto_provider();
    let mut roots = RootCertStore::empty();
    for c in load_certs(ca_cert)? {
        roots.add(c)?;
    }
    let verifier = WebPkiClientVerifier::builder(Arc::new(roots))
        .build()
        .context("build mTLS client verifier")?;
    let mut cfg = ServerConfig::builder()
        .with_client_cert_verifier(verifier)
        .with_single_cert(load_certs(cert)?, load_key(key)?)?;
    cfg.alpn_protocols = vec![b"skymux/1".to_vec()];
    // rustls keeps 256 sessions by default. Each carrier uses two, so a dozen clients
    // would push each other out and reconnect with full certificate exchanges.
    // Early data stays off (the rustls default), so a replayed handshake carries nothing.
    cfg.session_storage = ServerSessionMemoryCache::new(RELAY_TLS_SESSIONS);
    Ok(Arc::new(cfg))
}

pub fn build_client_tls_config(
    ca_cert: &Path,
    cert: &Path,
    key: &Path,
) -> Result<Arc<ClientConfig>> {
    install_crypto_provider();
    let mut roots = RootCertStore::empty();
    for c in load_certs(ca_cert)? {
        roots.add(c)?;
    }
    let mut cfg = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_client_auth_cert(load_certs(cert)?, load_key(key)?)?;
    cfg.alpn_protocols = vec![b"skymux/1".to_vec()];
    cfg.enable_early_data = false;
    Ok(Arc::new(cfg))
}

/// Build a TLS 1.2/1.3 server configuration for HTTPS listeners (such as the native
/// control server) using a PEM certificate chain and private key, without requiring
/// client certificates.
pub fn build_https_server_tls_config(cert: &Path, key: &Path) -> Result<Arc<ServerConfig>> {
    install_crypto_provider();
    let mut cfg = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(load_certs(cert)?, load_key(key)?)?;
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

/// Build a TLS 1.2/1.3 client configuration trusting a custom PEM CA certificate for
/// HTTPS connections (such as connecting to a TLS-enabled control server).
pub fn build_https_client_tls_config(ca_cert: &Path) -> Result<Arc<ClientConfig>> {
    install_crypto_provider();
    let mut roots = RootCertStore::empty();
    for c in load_certs(ca_cert)? {
        roots.add(c)?;
    }
    let mut cfg = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    cfg.enable_early_data = false;
    Ok(Arc::new(cfg))
}

pub fn parse_server_name(name: &str) -> Result<ServerName<'static>> {
    ServerName::try_from(name.to_string()).map_err(|_| anyhow!("invalid TLS server name: {name}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn private_files_are_created_0600_and_never_written_through_a_symlink() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = std::env::temp_dir().join(format!("skymux-keymode-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let victim = dir.join("victim");
        fs::write(&victim, b"untouched").unwrap();
        let key = dir.join("ca.key");
        symlink(&victim, &key).unwrap();

        write_file_mode(&key, b"secret", 0o600).unwrap();

        assert_eq!(fs::read(&victim).unwrap(), b"untouched");
        let meta = fs::symlink_metadata(&key).unwrap();
        assert!(meta.is_file());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pem_loading_preserves_chains_key_formats_and_errors() -> Result<()> {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("skymux-pem-{}-{unique}", std::process::id()));
        let result = (|| -> Result<()> {
            generate_mtls_pki(&dir, &["localhost".to_string()])?;
            let ca = dir.join("ca.crt");
            let cert = dir.join("relay.crt");
            let key = dir.join("relay.key");
            build_server_tls_config(&ca, &cert, &key)?;
            build_client_tls_config(&ca, &dir.join("client.crt"), &dir.join("client.key"))?;
            build_https_server_tls_config(&cert, &key)?;
            build_https_client_tls_config(&ca)?;

            let bundle = dir.join("bundle.pem");
            fs::write(&bundle, [fs::read(&cert)?, fs::read(&ca)?].concat())?;
            assert_eq!(load_certs(&bundle)?.len(), 2);
            assert!(matches!(load_key(&key)?, PrivateKeyDer::Pkcs8(_)));

            // PEM decoding identifies all supported key labels; TLS configuration
            // separately validates the DER contents (as for the old parser).
            for (label, expected) in [
                ("RSA PRIVATE KEY", "pkcs1"),
                ("EC PRIVATE KEY", "sec1"),
                ("PRIVATE KEY", "pkcs8"),
            ] {
                fs::write(
                    &bundle,
                    format!("-----BEGIN {label}-----\nAQID\n-----END {label}-----\n"),
                )?;
                let parsed = load_key(&bundle)?;
                assert!(matches!(
                    (expected, parsed),
                    ("pkcs1", PrivateKeyDer::Pkcs1(_))
                        | ("sec1", PrivateKeyDer::Sec1(_))
                        | ("pkcs8", PrivateKeyDer::Pkcs8(_))
                ));
            }

            for invalid in [
                "",
                "not PEM data",
                "-----BEGIN CERTIFICATE-----\n!\n-----END CERTIFICATE-----\n",
                "-----BEGIN PRIVATE KEY-----\n!\n-----END PRIVATE KEY-----\n",
            ] {
                fs::write(&bundle, invalid)?;
                assert!(load_certs(&bundle).is_err());
                assert!(load_key(&bundle).is_err());
            }
            assert!(load_key(&ca).is_err());
            assert!(load_certs(&key).is_err());
            assert!(load_key(&dir.join("missing")).is_err());
            assert!(load_certs(&dir.join("missing")).is_err());
            Ok(())
        })();
        let cleanup = fs::remove_dir_all(&dir);
        result?;
        cleanup?;
        Ok(())
    }
}
