//! Checks what an AWS Nitro Enclave says about itself: that it is a real enclave, which program it
//! runs, and that the key we are talking to was made inside it.
//!
//! The enclave's hardware signs a document with a key that Amazon certifies. It names the program by
//! three hashes, and repeats two values: a random challenge, so an old document is no use, and what
//! the program wants to say, which here is the hash of its TLS certificate.
//! Format: <https://github.com/aws/aws-nitro-enclaves-nsm-api/blob/main/docs/attestation_process.md>

use crate::pin::extract_spki_der;
use crate::security::constant_time_eq;
use anyhow::{ensure, Context, Result};
use ciborium::Value;
use ring::signature::{UnparsedPublicKey, ECDSA_P384_SHA384_FIXED};
use rustls_pki_types::{pem::PemObject, CertificateDer, TrustAnchor, UnixTime};
use serde::Deserialize;
use std::fmt;
use webpki::ring::{ECDSA_P384_SHA256, ECDSA_P384_SHA384};
use webpki::{anchor_from_trusted_cert, EndEntityCert, KeyUsage};

/// Amazon's root for every enclave. Its SHA-256 fingerprint is published at
/// <https://docs.aws.amazon.com/enclaves/latest/user/verify-root.html>.
const AWS_ROOT_PEM: &[u8] = include_bytes!("aws_nitro_root.crt");

/// The images that this version of SkyMux believes. How one gets here: deploy/enclave/README.md.
const RELEASED_IMAGES: &str = include_str!("sealed_images.json");

/// Documents are about 5 KB. The hardware's own limit is 16 KB.
pub const MAX_ATTESTATION_BYTES: usize = 16 * 1024;

/// The only signature that enclaves make: CBOR for "algorithm: ES384".
const PROTECTED_HEADER: &[u8] = &[0xa1, 0x01, 0x38, 0x22];
/// An uncompressed P-384 point, which ends the public key in a certificate.
const P384_POINT_LEN: usize = 97;

/// The SHA-384 hash of a part of an enclave's image.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct Measurement([u8; 48]);

impl Measurement {
    pub fn new(hash: [u8; 48]) -> Result<Self> {
        // An enclave in debug mode reports zeros, and its owner can read its memory.
        ensure!(hash != [0; 48], "a measurement of zeros is a debug enclave");
        Ok(Self(hash))
    }
}

impl TryFrom<String> for Measurement {
    type Error = anyhow::Error;

    fn try_from(hex: String) -> Result<Self> {
        ensure!(
            hex.len() == 96 && hex.bytes().all(|b| b.is_ascii_hexdigit()),
            "a measurement is 96 hexadecimal digits"
        );
        let mut hash = [0; 48];
        for (place, byte) in hash.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[place * 2..place * 2 + 2], 16)?;
        }
        Self::new(hash)
    }
}

impl fmt::Debug for Measurement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

/// One program, by the hashes that `nitro-cli build-enclave` prints for its image.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct EnclaveImage {
    /// The whole image.
    #[serde(rename = "PCR0")]
    pub pcr0: Measurement,
    /// The kernel and what starts it.
    #[serde(rename = "PCR1")]
    pub pcr1: Measurement,
    /// The application.
    #[serde(rename = "PCR2")]
    pub pcr2: Measurement,
}

/// Which enclaves to believe. In JSON: `{"images": [{"PCR0": "…", "PCR1": "…", "PCR2": "…"}]}`, and
/// a `root_pem` when it is not Amazon's.
#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "TrustFile")]
pub struct EnclaveTrust {
    root: TrustAnchor<'static>,
    images: Vec<EnclaveImage>,
    is_aws: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TrustFile {
    images: Vec<EnclaveImage>,
    root_pem: Option<String>,
}

impl TryFrom<TrustFile> for EnclaveTrust {
    type Error = anyhow::Error;

    fn try_from(file: TrustFile) -> Result<Self> {
        match file.root_pem {
            Some(pem) => Self::with_root(pem.as_bytes(), file.images),
            None => Self::aws(file.images),
        }
    }
}

/// Why an enclave was not believed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttestationError {
    /// Not an attestation document.
    Malformed,
    /// The certificates do not lead to the root, or are not valid at this device's time.
    UntrustedCertificate,
    BadSignature,
    /// It answers another challenge, so it may be an old document.
    WrongChallenge,
    /// It speaks for another key than the one the connection uses.
    WrongKey,
    /// A real enclave that runs some other program, or one in debug mode.
    UnknownImage,
}

impl fmt::Display for AttestationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Malformed => "its proof is unreadable",
            Self::UntrustedCertificate => {
                "its proof is not from Amazon, or this device's clock is wrong"
            }
            Self::BadSignature => "its proof has a wrong signature",
            Self::WrongChallenge => "its proof is an old one",
            Self::WrongKey => "its proof is for another server",
            Self::UnknownImage => "it runs a program that this device does not know",
        })
    }
}

impl std::error::Error for AttestationError {}

impl EnclaveTrust {
    /// The sealed services that SkyMux itself publishes, or `None` while there are none. The list
    /// comes with the program and never from a relay, which could otherwise name a program of its
    /// own.
    pub fn released() -> Option<Self> {
        // An empty list is an error too. A test makes sure that any other can be read.
        serde_json::from_str(RELEASED_IMAGES).ok()
    }

    /// Believe real AWS enclaves that run one of `images`.
    pub fn aws(images: Vec<EnclaveImage>) -> Result<Self> {
        let trust = Self::with_root(AWS_ROOT_PEM, images)?;
        Ok(Self {
            is_aws: true,
            ..trust
        })
    }

    /// Believe another root than Amazon's, for tests and simulations without the hardware.
    pub fn with_root(root_pem: &[u8], images: Vec<EnclaveImage>) -> Result<Self> {
        ensure!(!images.is_empty(), "no enclave image to trust");
        let root = CertificateDer::from_pem_slice(root_pem).context("read the enclave root")?;
        let root = anchor_from_trusted_cert(&root).context("read the enclave root")?;
        Ok(Self {
            root: root.to_owned(),
            images,
            is_aws: false,
        })
    }

    /// Whether the root is Amazon's. Whoever holds another root can fake every proof.
    pub fn is_aws(&self) -> bool {
        self.is_aws
    }

    /// Check that `document` comes from an enclave to believe, answers `challenge`, and speaks for
    /// `statement`.
    pub fn verify(
        &self,
        document: &[u8],
        challenge: &[u8; 32],
        statement: &[u8; 32],
        now: UnixTime,
    ) -> Result<(), AttestationError> {
        let signed = SignedDocument::parse(document).ok_or(AttestationError::Malformed)?;
        signed.verify_certificate(&self.root, now)?;
        signed.verify_signature()?;
        // Nothing in the document counts before this point.
        if !constant_time_eq(signed.bytes("nonce"), challenge) {
            return Err(AttestationError::WrongChallenge);
        }
        if !constant_time_eq(signed.bytes("user_data"), statement) {
            return Err(AttestationError::WrongKey);
        }
        let is_known = self.images.iter().any(|image| {
            [&image.pcr0, &image.pcr1, &image.pcr2]
                .into_iter()
                .zip(0..)
                .all(|(expected, index)| signed.pcr(index) == Some(&expected.0))
        });
        is_known.then_some(()).ok_or(AttestationError::UnknownImage)
    }
}

/// A COSE_Sign1 structure around the enclave's claims.
struct SignedDocument {
    payload: Vec<u8>,
    signature: Vec<u8>,
    claims: Vec<(Value, Value)>,
}

fn find<'a>(map: &'a [(Value, Value)], name: &str) -> Option<&'a Value> {
    let mut entries = map.iter();
    entries
        .find(|(key, _)| key.as_text() == Some(name))
        .map(|(_, value)| value)
}

impl SignedDocument {
    fn parse(document: &[u8]) -> Option<Self> {
        if document.len() > MAX_ATTESTATION_BYTES {
            return None;
        }
        let parts: Value = ciborium::from_reader(document).ok()?;
        let [protected, _unprotected, payload, signature]: [Value; 4] =
            parts.into_array().ok()?.try_into().ok()?;
        if protected.as_bytes()? != PROTECTED_HEADER {
            return None;
        }
        let payload = payload.into_bytes().ok()?;
        let claims: Value = ciborium::from_reader(&payload[..]).ok()?;
        Some(Self {
            claims: claims.into_map().ok()?,
            signature: signature.into_bytes().ok()?,
            payload,
        })
    }

    /// A claim that holds bytes. Empty if it is missing.
    fn bytes(&self, name: &str) -> &[u8] {
        let value = find(&self.claims, name).and_then(Value::as_bytes);
        value.map_or(&[], Vec::as_slice)
    }

    fn pcr(&self, index: u8) -> Option<&[u8]> {
        let pcrs = find(&self.claims, "pcrs")?.as_map()?;
        let mut entries = pcrs.iter();
        let (_, value) = entries.find(|(key, _)| *key == Value::from(index))?;
        value.as_bytes().map(Vec::as_slice)
    }

    fn verify_certificate(
        &self,
        root: &TrustAnchor<'_>,
        now: UnixTime,
    ) -> Result<(), AttestationError> {
        let bundle = find(&self.claims, "cabundle").and_then(Value::as_array);
        let chain: Option<Vec<_>> = bundle
            .ok_or(AttestationError::Malformed)?
            .iter()
            .map(|cert| Some(CertificateDer::from(cert.as_bytes()?.as_slice())))
            .collect();
        let chain = chain.ok_or(AttestationError::Malformed)?;
        let leaf = CertificateDer::from(self.bytes("certificate"));
        let verified = EndEntityCert::try_from(&leaf).and_then(|leaf| {
            leaf.verify_for_usage(
                &[ECDSA_P384_SHA384, ECDSA_P384_SHA256],
                std::slice::from_ref(root),
                &chain,
                now,
                // Enclave certificates name no purpose, which this accepts.
                KeyUsage::server_auth(),
                None,
                None,
            )
            .map(|_| ())
        });
        verified.map_err(|_| AttestationError::UntrustedCertificate)
    }

    fn verify_signature(&self) -> Result<(), AttestationError> {
        let key = extract_spki_der(self.bytes("certificate"))
            .ok()
            .and_then(|spki| spki.last_chunk::<P384_POINT_LEN>())
            .ok_or(AttestationError::Malformed)?;
        let signed = signed_bytes(&self.payload).map_err(|_| AttestationError::Malformed)?;
        UnparsedPublicKey::new(&ECDSA_P384_SHA384_FIXED, key)
            .verify(&signed, &self.signature)
            .map_err(|_| AttestationError::BadSignature)
    }
}

/// What the signature covers.
fn signed_bytes(payload: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let structure = Value::Array(vec![
        Value::from("Signature1"),
        Value::Bytes(PROTECTED_HEADER.to_vec()),
        Value::Bytes(Vec::new()),
        Value::Bytes(payload.to_vec()),
    ]);
    ciborium::into_writer(&structure, &mut out)?;
    Ok(out)
}
