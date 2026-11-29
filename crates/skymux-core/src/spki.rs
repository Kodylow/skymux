use anyhow::{anyhow, Result};
use base64::Engine;
use ring::digest::{digest, SHA256};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, ClientConfig, DigitallySignedStruct, OtherError, RootCertStore};
use std::fmt;
use std::sync::Arc;

#[derive(Debug)]
struct SpkiPinError(String);

impl fmt::Display for SpkiPinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for SpkiPinError {}

/// Parse a SHA-256 SubjectPublicKeyInfo (SPKI) pin in standard format:
/// `sha256/<base64>`, `sha256:<base64>`, or bare `<base64>` (32 decoded bytes).
pub fn parse_spki_pin_sha256(raw: &str) -> Result<[u8; 32]> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("SPKI pin must not be empty"));
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(anyhow!(
            "SPKI pin contains invalid whitespace or control characters"
        ));
    }

    let b64 = if let Some(rest) = trimmed
        .strip_prefix("sha256/")
        .or_else(|| trimmed.strip_prefix("SHA256/"))
        .or_else(|| trimmed.strip_prefix("sha256:"))
        .or_else(|| trimmed.strip_prefix("SHA256:"))
    {
        rest
    } else if trimmed.contains('/') && trimmed.to_ascii_lowercase().starts_with("sha") {
        return Err(anyhow!("unsupported SPKI pin algorithm; expected sha256/"));
    } else {
        trimmed
    };

    let decoded = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(b64))
        .map_err(|e| anyhow!("invalid base64 in SPKI pin: {e}"))?;

    let pin: [u8; 32] = decoded.try_into().map_err(|v: Vec<u8>| {
        anyhow!(
            "invalid SHA-256 SPKI pin length: expected 32 bytes, got {}",
            v.len()
        )
    })?;
    Ok(pin)
}

/// Format a 32-byte SHA-256 SPKI digest as `sha256/<base64>`.
pub fn format_spki_pin_sha256(digest_bytes: &[u8; 32]) -> String {
    format!(
        "sha256/{}",
        base64::engine::general_purpose::STANDARD.encode(digest_bytes)
    )
}

struct DerTlv<'a> {
    tag: u8,
    full: &'a [u8],
    value: &'a [u8],
    rest: &'a [u8],
}

/// Read one ASN.1 DER TLV element from `input`.
fn read_der_tlv(input: &[u8]) -> Result<DerTlv<'_>> {
    if input.len() < 2 {
        return Err(anyhow!("truncated ASN.1 DER element"));
    }
    let tag = input[0];
    let len_byte = input[1];
    let (header_len, value_len) = if len_byte < 0x80 {
        (2usize, len_byte as usize)
    } else if len_byte == 0x80 {
        return Err(anyhow!("indefinite DER length is not allowed"));
    } else {
        let num_octets = (len_byte & 0x7f) as usize;
        if num_octets == 0 || num_octets > 4 {
            return Err(anyhow!("unsupported DER length octet count: {num_octets}"));
        }
        if input.len() < 2 + num_octets {
            return Err(anyhow!("truncated DER length bytes"));
        }
        let mut len = 0usize;
        for &b in &input[2..2 + num_octets] {
            len = (len << 8) | (b as usize);
        }
        (2 + num_octets, len)
    };

    let total_len = header_len
        .checked_add(value_len)
        .ok_or_else(|| anyhow!("DER element length overflow"))?;
    if input.len() < total_len {
        return Err(anyhow!("truncated DER value"));
    }
    Ok(DerTlv {
        tag,
        full: &input[..total_len],
        value: &input[header_len..total_len],
        rest: &input[total_len..],
    })
}

/// Extract the raw DER-encoded `SubjectPublicKeyInfo` (SPKI) TLV from an X.509 DER certificate.
pub fn extract_spki_der(cert_der: &[u8]) -> Result<&[u8]> {
    let cert = read_der_tlv(cert_der)?;
    if cert.tag != 0x30 {
        return Err(anyhow!("X.509 certificate outer tag is not SEQUENCE"));
    }

    let tbs = read_der_tlv(cert.value)?;
    if tbs.tag != 0x30 {
        return Err(anyhow!("X.509 tbsCertificate is not SEQUENCE"));
    }
    let mut tbs_rest = tbs.value;

    // Optional explicit [0] version
    if tbs_rest.first() == Some(&0xa0) {
        tbs_rest = read_der_tlv(tbs_rest)?.rest;
    }

    // Skip: serialNumber, signature, issuer, validity, subject (5 fields)
    for _ in 0..5 {
        tbs_rest = read_der_tlv(tbs_rest)?.rest;
    }

    let spki = read_der_tlv(tbs_rest)?;
    if spki.tag != 0x30 {
        return Err(anyhow!("X.509 subjectPublicKeyInfo is not SEQUENCE"));
    }
    Ok(spki.full)
}

fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// Compute the SHA-256 digest of a certificate's DER-encoded SubjectPublicKeyInfo (SPKI).
pub fn compute_cert_spki_sha256(cert_der: &[u8]) -> Result<[u8; 32]> {
    let spki = extract_spki_der(cert_der)?;
    let d = digest(&SHA256, spki);
    let mut out = [0u8; 32];
    out.copy_from_slice(d.as_ref());
    Ok(out)
}

/// TLS server certificate verifier that enforces BOTH full WebPKI validation
/// (CA trust chain, expiry, hostname) AND an exact SHA-256 SPKI pin on the leaf certificate.
#[derive(Debug)]
pub struct SpkiPinningVerifier {
    inner: Arc<dyn ServerCertVerifier>,
    expected_pin: [u8; 32],
}

impl SpkiPinningVerifier {
    pub fn new(inner: Arc<dyn ServerCertVerifier>, expected_pin: [u8; 32]) -> Self {
        Self {
            inner,
            expected_pin,
        }
    }

    pub fn verify_pin_only(&self, end_entity: &CertificateDer<'_>) -> Result<(), rustls::Error> {
        let actual = compute_cert_spki_sha256(end_entity.as_ref()).map_err(|e| {
            rustls::Error::InvalidCertificate(CertificateError::Other(OtherError(Arc::new(
                SpkiPinError(format!("failed to parse server certificate SPKI: {e}")),
            ))))
        })?;

        if !ct_eq_32(&actual, &self.expected_pin) {
            return Err(rustls::Error::InvalidCertificate(CertificateError::Other(
                OtherError(Arc::new(SpkiPinError(format!(
                    "server certificate SPKI pin mismatch (got {})",
                    format_spki_pin_sha256(&actual)
                )))),
            )));
        }
        Ok(())
    }
}

impl ServerCertVerifier for SpkiPinningVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let verified = self.inner.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        )?;
        self.verify_pin_only(end_entity)?;
        Ok(verified)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

/// Build a rustls `ClientConfig` for `wss://` carriers with optional SHA-256 SPKI pinning
/// layered on top of standard WebPKI root validation.
pub fn build_wss_pinned_tls_config(spki_pin_raw: &str) -> Result<Arc<ClientConfig>> {
    let expected_pin = parse_spki_pin_sha256(spki_pin_raw)?;
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    build_pinned_tls_config_with_roots(roots, expected_pin)
}

/// Build a rustls `ClientConfig` using a custom `RootCertStore` plus SPKI pin enforcement.
pub fn build_pinned_tls_config_with_roots(
    roots: RootCertStore,
    expected_pin: [u8; 32],
) -> Result<Arc<ClientConfig>> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let webpki_verifier =
        WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
            .build()
            .map_err(|e| anyhow!("failed to build WebPKI verifier: {e}"))?;
    let pinning_verifier = Arc::new(SpkiPinningVerifier::new(webpki_verifier, expected_pin));
    let cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| anyhow!("failed to configure TLS versions: {e}"))?
        .dangerous()
        .with_custom_certificate_verifier(pinning_verifier)
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{CertificateParams, KeyPair};

    #[test]
    fn parse_spki_pin_accepts_prefixed_and_bare_base64() {
        let raw_bytes = [0x42u8; 32];
        let b64 = base64::engine::general_purpose::STANDARD.encode(raw_bytes);
        let b64_no_pad = base64::engine::general_purpose::STANDARD_NO_PAD.encode(raw_bytes);

        assert_eq!(
            parse_spki_pin_sha256(&format!("sha256/{b64}")).unwrap(),
            raw_bytes
        );
        assert_eq!(
            parse_spki_pin_sha256(&format!("SHA256/{b64}")).unwrap(),
            raw_bytes
        );
        assert_eq!(
            parse_spki_pin_sha256(&format!("sha256:{b64_no_pad}")).unwrap(),
            raw_bytes
        );
        assert_eq!(parse_spki_pin_sha256(&b64).unwrap(), raw_bytes);
    }

    #[test]
    fn parse_spki_pin_rejects_malformed_inputs() {
        assert!(parse_spki_pin_sha256("").is_err());
        assert!(parse_spki_pin_sha256("   ").is_err());
        assert!(parse_spki_pin_sha256("sha256/not-valid-base64!!!").is_err());
        assert!(parse_spki_pin_sha256("sha256/AAAA").is_err()); // too short
        assert!(
            parse_spki_pin_sha256("sha1/AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").is_err()
        );
        assert!(parse_spki_pin_sha256("sha256/AAAA\nBBBB").is_err());
    }

    #[test]
    fn extract_spki_matches_rcgen_public_key_der_and_verifier_enforces_pin() {
        let kp = KeyPair::generate().unwrap();
        let params = CertificateParams::new(vec!["relay.example.com".to_string()]).unwrap();
        let cert = params.self_signed(&kp).unwrap();
        let cert_der = CertificateDer::from(cert.der().to_vec());

        // Independent ground truth: rcgen's public_key_der() is the SubjectPublicKeyInfo DER.
        let extracted = extract_spki_der(cert_der.as_ref()).unwrap();
        assert_eq!(extracted, kp.public_key_der());

        let expected_pin = compute_cert_spki_sha256(cert_der.as_ref()).unwrap();
        let mut wrong_pin = expected_pin;
        wrong_pin[0] ^= 0xff;

        let mut roots = RootCertStore::empty();
        roots.add(cert_der.clone()).unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let inner = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider)
            .build()
            .unwrap();

        let good_verifier = SpkiPinningVerifier::new(inner.clone(), expected_pin);
        let bad_verifier = SpkiPinningVerifier::new(inner, wrong_pin);

        let sni = ServerName::try_from("relay.example.com").unwrap();
        let now = UnixTime::now();

        assert!(good_verifier
            .verify_server_cert(&cert_der, &[], &sni, &[], now)
            .is_ok());

        let err = bad_verifier
            .verify_server_cert(&cert_der, &[], &sni, &[], now)
            .unwrap_err();
        assert!(
            matches!(err, rustls::Error::InvalidCertificate(_)),
            "expected InvalidCertificate on SPKI mismatch, got {err:?}"
        );
    }
}
