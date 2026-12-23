//! The hardware of an AWS Nitro Enclave, which signs statements through `/dev/nsm`.
//! Interface: <https://github.com/aws/aws-nitro-enclaves-nsm-api>

use crate::sealed::Attester;
use anyhow::{bail, Context, Result};
use ciborium::Value;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;

/// The device's own limit for an answer.
const MAX_ANSWER_BYTES: usize = 0x3000;

/// What the device reads and fills in, from `linux/nsm.h`.
#[repr(C)]
struct NsmMessage {
    request: libc::iovec,
    response: libc::iovec,
}

/// `_IOWR(0x0A, 0, struct nsm_raw)`.
const NSM_CALL: u32 = 3 << 30 | (size_of::<NsmMessage>() as u32) << 16 | 0x0a << 8;

/// The enclave that this program runs in.
pub struct NitroEnclave(File);

impl NitroEnclave {
    /// Fails outside an enclave.
    pub fn open() -> Result<Self> {
        let device = OpenOptions::new().read(true).write(true).open("/dev/nsm");
        device
            .map(Self)
            .context("this is not a Nitro Enclave: can't open /dev/nsm")
    }

    fn call(&self, request: &Value) -> Result<Value> {
        let mut bytes = Vec::new();
        ciborium::into_writer(request, &mut bytes)?;
        let mut answer = vec![0u8; MAX_ANSWER_BYTES];
        let mut message = NsmMessage {
            request: libc::iovec {
                iov_base: bytes.as_mut_ptr().cast(),
                iov_len: bytes.len(),
            },
            response: libc::iovec {
                iov_base: answer.as_mut_ptr().cast(),
                iov_len: answer.len(),
            },
        };
        // SAFETY: the message has the layout that the device expects, and both buffers outlive the
        // call. The device writes at most `iov_len` bytes into the second one.
        let result = unsafe { libc::ioctl(self.0.as_raw_fd(), NSM_CALL as _, &mut message) };
        if result != 0 {
            return Err(io::Error::last_os_error()).context("ask the enclave's hardware");
        }
        Ok(ciborium::from_reader(&answer[..])?)
    }
}

impl Attester for NitroEnclave {
    fn attest(&self, challenge: &[u8; 32], statement: &[u8; 32]) -> Result<Vec<u8>> {
        let field = |name: &str, value| (Value::from(name), value);
        let claims = Value::Map(vec![
            field("user_data", Value::Bytes(statement.to_vec())),
            field("nonce", Value::Bytes(challenge.to_vec())),
            field("public_key", Value::Null),
        ]);
        let answer = self.call(&Value::Map(vec![field("Attestation", claims)]))?;
        match take(answer, "Attestation").and_then(|answer| take(answer, "document")) {
            Some(Value::Bytes(document)) => Ok(document),
            _ => bail!("the enclave's hardware refused to sign"),
        }
    }
}

fn take(map: Value, name: &str) -> Option<Value> {
    let mut entries = map.into_map().ok()?.into_iter();
    let (_, value) = entries.find(|(key, _)| key.as_text() == Some(name))?;
    Some(value)
}
