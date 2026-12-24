//! Changes the speed of a CAKE queue by asking the kernel directly.
//!
//! Limits change several times a second on a busy line. Starting `tc` for each would keep a small
//! router busy, and hold up the pings that decide the next change.

use anyhow::{bail, Context, Result};
use socket2::{Domain, Protocol, Socket, Type};
use std::io::Read;
use std::time::Duration;

const ROOT: u32 = 0xffff_ffff;
/// `TCA_CAKE_BASE_RATE64` in Linux's `pkt_sched.h`.
const CAKE_RATE: u16 = 2;
const HEADER: usize = 16;

pub struct Kernel(Socket);

impl Kernel {
    pub fn open() -> Result<Self> {
        let family = Domain::from(libc::AF_NETLINK);
        let socket = Socket::new(family, Type::RAW, Some(Protocol::from(libc::NETLINK_ROUTE)))
            .context("can't talk to the kernel's network settings")?;
        socket.set_read_timeout(Some(Duration::from_secs(2)))?;
        Ok(Self(socket))
    }

    /// Sets the speed, in bytes per second, of the CAKE queue on the network card `index`.
    pub fn set_rate(&mut self, index: i32, handle: u32, rate: u64) -> Result<()> {
        self.0.send(&request(index, handle, rate))?;
        let mut reply = [0; 1024];
        let n = self.0.read(&mut reply)?;
        match error_code(&reply[..n]) {
            Some(0) => Ok(()),
            Some(code) => {
                let error = std::io::Error::from_raw_os_error(-code);
                Err(error).context("the kernel refused a new speed limit")
            }
            None => bail!("the kernel's answer to a new speed limit makes no sense"),
        }
    }
}

/// An `RTM_NEWQDISC` message that changes only the rate.
fn request(index: i32, handle: u32, rate: u64) -> Vec<u8> {
    let flags = (libc::NLM_F_REQUEST | libc::NLM_F_ACK) as u16;
    let mut m = Vec::with_capacity(64);
    // The message's header, with its length to be filled in.
    m.extend([0; 4]);
    m.extend(libc::RTM_NEWQDISC.to_ne_bytes());
    m.extend(flags.to_ne_bytes());
    m.extend([0; 8]);
    // Which queue: any address family, then card, handle, parent and info.
    m.extend([0; 4]);
    m.extend(index.to_ne_bytes());
    m.extend(handle.to_ne_bytes());
    m.extend(ROOT.to_ne_bytes());
    m.extend([0; 4]);
    attribute(&mut m, libc::TCA_KIND, b"cake\0");
    let mut options = Vec::new();
    attribute(&mut options, CAKE_RATE, &rate.to_ne_bytes());
    attribute(&mut m, libc::TCA_OPTIONS, &options);
    let length = m.len() as u32;
    m[..4].copy_from_slice(&length.to_ne_bytes());
    m
}

fn attribute(message: &mut Vec<u8>, kind: u16, value: &[u8]) {
    message.extend((value.len() as u16 + 4).to_ne_bytes());
    message.extend(kind.to_ne_bytes());
    message.extend(value);
    message.resize(message.len().next_multiple_of(4), 0);
}

/// 0 for success, or a negative error number.
fn error_code(reply: &[u8]) -> Option<i32> {
    let kind = u16::from_ne_bytes(reply.get(4..6)?.try_into().ok()?);
    let code = reply.get(HEADER..HEADER + 4)?;
    (i32::from(kind) == libc::NLMSG_ERROR).then_some(i32::from_ne_bytes(code.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_endian = "little")]
    fn asks_for_the_rate_the_way_tc_does() {
        // What `tc qdisc change ... handle 5359: cake bandwidth 8mbit` sends, seen with strace,
        // without its counter and an option that stays as it is.
        let expected = [
            64, 0, 0, 0, 36, 0, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, // header
            0, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0x59, 0x53, 255, 255, 255, 255, 0, 0, 0, 0, // queue
            9, 0, 1, 0, b'c', b'a', b'k', b'e', 0, 0, 0, 0, // kind
            16, 0, 2, 0, 12, 0, 2, 0, 0x40, 0x42, 0x0f, 0, 0, 0, 0, 0, // options
        ];
        assert_eq!(request(7, 0x5359_0000, 1_000_000), expected);
    }

    #[test]
    fn reads_the_kernels_answer() {
        let mut reply = vec![0; 36];
        reply[4..6].copy_from_slice(&2u16.to_ne_bytes());
        assert_eq!(error_code(&reply), Some(0));
        reply[16..20].copy_from_slice(&(-2i32).to_ne_bytes());
        assert_eq!(error_code(&reply), Some(-2));
        assert_eq!(error_code(&reply[..17]), None);
        reply[4..6].copy_from_slice(&36u16.to_ne_bytes());
        assert_eq!(error_code(&reply), None);
    }
}
