//! Stands in for the hardware of an AWS Nitro Enclave, so that sealed Express can be tested and
//! timed on any computer. It protects nothing: only a device told to trust its root believes it.

use anyhow::{Context, Result};
use ciborium::Value;
use rcgen::{
    BasicConstraints, Certificate, CertificateParams, IsCa, KeyPair, PKCS_ECDSA_P384_SHA384,
};
use ring::rand::SystemRandom;
use ring::signature::{EcdsaKeyPair, ECDSA_P384_SHA384_FIXED_SIGNING};
use serde_json::json;
use skymux_net::EnclaveTrust;
use skymux_relay::Attester;
use std::time::SystemTime;

/// What enclaves put before their claims: CBOR for "algorithm: ES384".
const PROTECTED_HEADER: [u8; 4] = [0xa1, 0x01, 0x38, 0x22];

pub struct FakeEnclave {
    /// The hashes of the program it says it runs. All zeros is what debug mode reports.
    pub pcrs: [[u8; 48]; 3],
    root: Certificate,
    issuer: Certificate,
    leaf: Certificate,
    leaf_key: KeyPair,
}

fn certificate_params(name: &str, is_ca: bool) -> Result<CertificateParams> {
    let mut params = CertificateParams::new(vec![name.to_string()])?;
    if is_ca {
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    }
    Ok(params)
}

impl FakeEnclave {
    /// An enclave that runs the program with the hashes `pcrs`, under a root of its own.
    pub fn new(pcrs: [[u8; 48]; 3]) -> Result<Self> {
        let new_key = || KeyPair::generate_for(&PKCS_ECDSA_P384_SHA384);
        let (root_key, issuer_key, leaf_key) = (new_key()?, new_key()?, new_key()?);
        let root = certificate_params("fake-root", true)?.self_signed(&root_key)?;
        let issuer =
            certificate_params("fake-issuer", true)?.signed_by(&issuer_key, &root, &root_key)?;
        let leaf = certificate_params("fake-enclave", false)?.signed_by(
            &leaf_key,
            &issuer,
            &issuer_key,
        )?;
        Ok(Self {
            pcrs,
            root,
            issuer,
            leaf,
            leaf_key,
        })
    }

    /// The trust file for a device that should believe this enclave.
    pub fn trust_file(&self) -> String {
        let hex = |hash: &[u8; 48]| hash.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let [pcr0, pcr1, pcr2] = &self.pcrs;
        json!({
            "images": [{ "PCR0": hex(pcr0), "PCR1": hex(pcr1), "PCR2": hex(pcr2) }],
            "root_pem": self.root.pem(),
        })
        .to_string()
    }

    pub fn trust(&self) -> Result<EnclaveTrust> {
        Ok(serde_json::from_str(&self.trust_file())?)
    }
}

impl Attester for FakeEnclave {
    fn attest(&self, challenge: &[u8; 32], statement: &[u8; 32]) -> Result<Vec<u8>> {
        let bytes = |bytes: &[u8]| Value::Bytes(bytes.to_vec());
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?;
        let pcrs = (0u8..).zip(&self.pcrs);
        let claims = [
            ("module_id", Value::from("fake-enclave")),
            ("digest", Value::from("SHA384")),
            ("timestamp", Value::from(now.as_millis() as u64)),
            (
                "pcrs",
                Value::Map(pcrs.map(|(i, pcr)| (i.into(), bytes(pcr))).collect()),
            ),
            ("certificate", bytes(self.leaf.der())),
            (
                "cabundle",
                Value::Array(vec![bytes(self.root.der()), bytes(self.issuer.der())]),
            ),
            ("public_key", Value::Null),
            ("user_data", bytes(statement)),
            ("nonce", bytes(challenge)),
        ];
        let claims = claims.map(|(name, value)| (Value::from(name), value));
        let payload = encode(&Value::Map(claims.into()))?;
        let signed = encode(&Value::Array(vec![
            Value::from("Signature1"),
            bytes(&PROTECTED_HEADER),
            bytes(&[]),
            bytes(&payload),
        ]))?;
        let random = SystemRandom::new();
        let key = EcdsaKeyPair::from_pkcs8(
            &ECDSA_P384_SHA384_FIXED_SIGNING,
            &self.leaf_key.serialize_der(),
            &random,
        );
        let signature = key
            .ok()
            .context("read the enclave's key")?
            .sign(&random, &signed);
        let signature = signature.ok().context("sign the claims")?;
        encode(&Value::Array(vec![
            bytes(&PROTECTED_HEADER),
            Value::Map(Vec::new()),
            bytes(&payload),
            bytes(signature.as_ref()),
        ]))
    }
}

fn encode(value: &Value) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    ciborium::into_writer(value, &mut out)?;
    Ok(out)
}
