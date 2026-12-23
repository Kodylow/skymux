//! The hardware of an AWS Nitro Enclave, which signs statements through `/dev/nsm`.
//! Interface: <https://github.com/aws/aws-nitro-enclaves-nsm-api>

use crate::sealed::Attester;
use anyhow::{bail, Context, Result};
use ciborium::Value;
use rustix::time::{clock_settime, ClockId, Timespec};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::warn;

/// The device's own limit for an answer.
const MAX_ANSWER_BYTES: usize = 0x3000;

/// What the device reads and fills in, from `linux/nsm.h`.
#[repr(C)]
struct NsmMessage {
    request: libc::iovec,
    response: libc::iovec,
}

/// The clocks of enclaves drift, and nothing else in there corrects them.
const CLOCK_CHECK: Duration = Duration::from_secs(60 * 60);
const MAX_CLOCK_ERROR: Duration = Duration::from_secs(1);

/// `_IOWR(0x0A, 0, struct nsm_raw)`.
const NSM_CALL: u32 = 3 << 30 | (size_of::<NsmMessage>() as u32) << 16 | 0x0a << 8;

/// `RNDRESEEDCRNG`. Without it, numbers written to the kernel count only from its next reseeding,
/// which can be later than this program makes its key.
const RESEED: u32 = 0x5207;

/// The enclave that this program runs in.
pub struct NitroEnclave(File);

impl NitroEnclave {
    /// Take what this program must not leave to chance from the hardware: random numbers for its
    /// key, and the time, which decides whether a website's certificate counts. Fails outside an
    /// enclave.
    pub async fn start() -> Result<Arc<Self>> {
        let enclave = Arc::new(Self::open()?);
        enclave.add_randomness()?;
        enclave.set_clock()?;
        let checked = enclave.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(CLOCK_CHECK).await;
                if let Err(error) = checked.set_clock() {
                    warn!(%error, "could not check the clock");
                }
            }
        });
        Ok(enclave)
    }

    fn open() -> Result<Self> {
        let device = OpenOptions::new().read(true).write(true).open("/dev/nsm");
        device
            .map(Self)
            .context("this is not a Nitro Enclave: can't open /dev/nsm")
    }

    /// Mixes numbers from the hardware into the kernel's own. That can only make those better.
    fn add_randomness(&self) -> Result<()> {
        let answer = self.call(&Value::from("GetRandom"))?;
        let random = take(answer, "GetRandom").and_then(|answer| take(answer, "random"));
        match random {
            Some(Value::Bytes(random)) if random.len() >= 32 => {
                let mut kernel = OpenOptions::new().write(true).open("/dev/urandom")?;
                kernel.write_all(&random)?;
                // SAFETY: this call takes no argument.
                if unsafe { libc::ioctl(kernel.as_raw_fd(), RESEED as _, 0) } != 0 {
                    return Err(io::Error::last_os_error())
                        .context("make the kernel use the new random numbers");
                }
                Ok(())
            }
            _ => bail!("the enclave's hardware gave no random numbers"),
        }
    }

    /// The hardware puts the time into everything that it signs.
    fn set_clock(&self) -> Result<()> {
        let document = self.attest(&[0; 32], &[0; 32])?;
        let time = signed_time(&document).context("the enclave's hardware gave no time")?;
        let system = SystemTime::now().duration_since(UNIX_EPOCH)?;
        if system.abs_diff(time) > MAX_CLOCK_ERROR {
            let time = Timespec {
                tv_sec: time.as_secs().try_into()?,
                tv_nsec: time.subsec_nanos().into(),
            };
            clock_settime(ClockId::Realtime, time).context("set the clock")?;
        }
        Ok(())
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

/// When `document` was signed, since 1970.
fn signed_time(document: &[u8]) -> Option<Duration> {
    let parts: Value = ciborium::from_reader(document).ok()?;
    let payload = parts.into_array().ok()?.into_iter().nth(2)?;
    let claims = ciborium::from_reader(&payload.into_bytes().ok()?[..]).ok()?;
    let milliseconds = take(claims, "timestamp")?.into_integer().ok()?;
    Some(Duration::from_millis(milliseconds.try_into().ok()?))
}

fn take(map: Value, name: &str) -> Option<Value> {
    let mut entries = map.into_map().ok()?.into_iter();
    let (_, value) = entries.find(|(key, _)| key.as_text() == Some(name))?;
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_time_in_a_real_enclaves_proof_is_found() {
        let document = include_bytes!("../../skymux-net/tests/aws_attestation.cose");
        let time = signed_time(document).unwrap();
        assert_eq!(time, Duration::from_millis(1_736_179_625_472));
        assert_eq!(signed_time(b"not a proof"), None);
    }
}
