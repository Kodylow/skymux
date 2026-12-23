//! Which enclaves a device believes.

use rustls_pki_types::UnixTime;
use skymux_eval::fake_enclave::FakeEnclave;
use skymux_net::AttestationError::{self, *};
use skymux_net::{EnclaveTrust, Measurement};
use skymux_relay::Attester;
use std::time::Duration;

const CHALLENGE: [u8; 32] = [1; 32];
const STATEMENT: [u8; 32] = [2; 32];
const PROGRAM: [[u8; 48]; 3] = [[3; 48], [4; 48], [5; 48]];

fn check(trust: &EnclaveTrust, document: &[u8]) -> Result<(), AttestationError> {
    trust.verify(document, &CHALLENGE, &STATEMENT, UnixTime::now())
}

#[test]
fn believes_the_expected_program_and_nothing_else() {
    let mut enclave = FakeEnclave::new(PROGRAM).unwrap();
    let trust = enclave.trust().unwrap();
    assert!(!trust.is_aws());
    let document = enclave.attest(&CHALLENGE, &STATEMENT).unwrap();
    assert_eq!(check(&trust, &document), Ok(()));

    let replayed = enclave.attest(&[9; 32], &STATEMENT).unwrap();
    assert_eq!(check(&trust, &replayed), Err(WrongChallenge));
    let other_key = enclave.attest(&CHALLENGE, &[9; 32]).unwrap();
    assert_eq!(check(&trust, &other_key), Err(WrongKey));

    let impostor = FakeEnclave::new(PROGRAM).unwrap();
    let forged = impostor.attest(&CHALLENGE, &STATEMENT).unwrap();
    assert_eq!(check(&trust, &forged), Err(UntrustedCertificate));

    for changed in 0..PROGRAM.len() {
        enclave.pcrs = PROGRAM;
        enclave.pcrs[changed][47] ^= 1;
        let document = enclave.attest(&CHALLENGE, &STATEMENT).unwrap();
        assert_eq!(check(&trust, &document), Err(UnknownImage), "{changed}");
    }
    enclave.pcrs = [[0; 48]; 3];
    let debug = enclave.attest(&CHALLENGE, &STATEMENT).unwrap();
    assert_eq!(check(&trust, &debug), Err(UnknownImage));
}

#[test]
fn debug_mode_cannot_be_trusted_by_mistake() {
    assert!(Measurement::new([0; 48]).is_err());
    let debug = FakeEnclave::new([[0; 48]; 3]).unwrap();
    assert!(debug.trust().is_err());
    assert!(serde_json::from_str::<EnclaveTrust>(r#"{"images":[]}"#).is_err());
}

/// Signed by real hardware in January 2025 (from the MIT-licensed `nitro_attest` crate), for somebody else's program and without a challenge. So
/// everything up to the challenge has to pass.
#[test]
fn reads_what_real_hardware_signs() {
    let document = include_bytes!("aws_attestation.cose");
    let some_program = FakeEnclave::new(PROGRAM).unwrap().trust_file();
    let mut file: serde_json::Value = serde_json::from_str(&some_program).unwrap();
    file.as_object_mut().unwrap().remove("root_pem");
    let trust: EnclaveTrust = serde_json::from_value(file).unwrap();
    assert!(trust.is_aws());
    let verify = |document: &[u8], at: u64| {
        let at = UnixTime::since_unix_epoch(Duration::from_secs(at));
        trust.verify(document, &CHALLENGE, &STATEMENT, at)
    };
    let signed_at = 1_736_179_625;
    assert_eq!(verify(document, signed_at), Err(WrongChallenge));
    assert_eq!(
        verify(document, signed_at + 86_400),
        Err(UntrustedCertificate)
    );

    let mut changed = document.to_vec();
    let name = b"i-0bee92034f3d60691";
    let place = changed.windows(name.len()).position(|w| w == name);
    changed[place.unwrap()] = b'j';
    assert_eq!(verify(&changed, signed_at), Err(BadSignature));
}

#[test]
fn damaged_documents_are_refused() {
    let enclave = FakeEnclave::new(PROGRAM).unwrap();
    let trust = enclave.trust().unwrap();
    let document = enclave.attest(&CHALLENGE, &STATEMENT).unwrap();
    for len in (0..document.len()).step_by(7) {
        assert_eq!(check(&trust, &document[..len]), Err(Malformed), "{len}");
    }
    // Every seventh byte reaches every part, and keeps this under a few seconds.
    for place in (0..document.len()).step_by(7) {
        let mut changed = document.clone();
        changed[place] ^= 0x10;
        // The unsigned header is the only part that may differ.
        if changed != document && check(&trust, &changed).is_ok() {
            panic!("a change at byte {place} went unnoticed");
        }
    }
}

/// An unreadable list, or a test's root certificate in it, would go out to every device.
#[test]
fn the_published_list_is_amazons_or_empty() {
    let list: serde_json::Value =
        serde_json::from_str(include_str!("../src/sealed_images.json")).unwrap();
    let images = list["images"].as_array().unwrap();
    let trust = EnclaveTrust::released();
    assert_eq!(trust.is_none(), images.is_empty());
    assert!(trust.is_none_or(|trust| trust.is_aws()));
    for image in images {
        // `scripts/check-sealed-images.sh` builds the image from there again.
        let commit = image["commit"].as_str().unwrap();
        assert!(commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()));
    }
}
