//! Messages that prove who wrote them, however they arrived.

use ring::hmac;
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};

const KEY_LEN: usize = 32;
const SIGNATURE_LEN: usize = 64;

/// Names the author of signed messages. Not a secret.
pub type AuthorKey = [u8; KEY_LEN];

/// Signs messages of one purpose. A signature for another purpose never fits.
pub struct Signer {
    key: Ed25519KeyPair,
    purpose: &'static str,
}

impl Signer {
    /// The same secret always gives the same key, and the key doesn't give the secret away.
    pub fn new(secret: &[u8], purpose: &'static str) -> Self {
        let secret = hmac::Key::new(hmac::HMAC_SHA256, secret);
        let seed = hmac::sign(&secret, format!("skymux-signing-key:{purpose}").as_bytes());
        let key = Ed25519KeyPair::from_seed_unchecked(seed.as_ref())
            .expect("SHA-256 output is as long as a seed");
        Self { key, purpose }
    }

    /// `message` with its author and their signature in front.
    pub fn sign(&self, message: &[u8]) -> Vec<u8> {
        let signature = self.key.sign(&with_purpose(self.purpose, message));
        [self.key.public_key().as_ref(), signature.as_ref(), message].concat()
    }
}

fn with_purpose(purpose: &str, message: &[u8]) -> Vec<u8> {
    [purpose.as_bytes(), b"\0", message].concat()
}

/// Who signed a message and what it says, or `None` if the signature is wrong. The caller has to
/// know which author to believe.
pub fn open_signed<'a>(signed: &'a [u8], purpose: &str) -> Option<(AuthorKey, &'a [u8])> {
    let (author, rest) = signed.split_first_chunk::<KEY_LEN>()?;
    let (signature, message) = rest.split_first_chunk::<SIGNATURE_LEN>()?;
    UnparsedPublicKey::new(&ED25519, author)
        .verify(&with_purpose(purpose, message), signature)
        .ok()?;
    Some((*author, message))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_whole_message_for_its_purpose_opens() {
        let signed = Signer::new(b"secret", "a").sign(b"hello");
        let (author, message) = open_signed(&signed, "a").unwrap();
        assert_eq!(message, b"hello");
        assert!(open_signed(&signed, "b").is_none());
        for i in 0..signed.len() {
            let mut changed = signed.clone();
            changed[i] ^= 1;
            assert!(open_signed(&changed, "a").is_none(), "byte {i}");
        }
        assert!(open_signed(&signed[..90], "a").is_none());
        let other = Signer::new(b"other", "a").sign(b"hello");
        assert_ne!(open_signed(&other, "a").unwrap().0, author);
    }
}
