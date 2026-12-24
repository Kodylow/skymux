//! What the system says about the Wi-Fi connection.

use serde::{Deserialize, Serialize};

/// Apps fill in what their system tells them. Linux tells this program directly, see [`Self::read`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RadioInfo {
    /// Received signal. -50 is strong, -80 barely works.
    pub signal_dbm: Option<i32>,
    pub frequency_mhz: Option<u32>,
    /// What the radios agreed on at the moment. Real transfers reach about half of it.
    pub link_mbps: Option<u32>,
}

impl RadioInfo {
    /// Too weak for full speed: the radios slow down and send most things twice.
    pub fn is_weak(&self) -> Option<bool> {
        self.signal_dbm.map(|dbm| dbm < -70)
    }

    /// 2.4 GHz.
    pub fn is_slow_band(&self) -> Option<bool> {
        self.frequency_mhz.map(|mhz| mhz < 2500)
    }

    /// Only Linux has this without an app's help. Everything is `None` elsewhere, or without Wi-Fi.
    pub fn read() -> Self {
        #[cfg(target_os = "linux")]
        if let Some((interface, signal_dbm)) = std::fs::read_to_string("/proc/net/wireless")
            .ok()
            .and_then(|table| first_interface(&table))
        {
            return Self {
                signal_dbm: Some(signal_dbm),
                frequency_mhz: linux::frequency_mhz(&interface),
                link_mbps: linux::link_mbps(&interface),
            };
        }
        Self::default()
    }
}

/// Two lines of headings, then `wlan0: 0000   58.  -52.  -256` and more for each interface: its
/// status, quality, signal and noise.
#[cfg(target_os = "linux")]
fn first_interface(table: &str) -> Option<(String, i32)> {
    let line = table.lines().nth(2)?;
    let (name, values) = line.split_once(':')?;
    let signal: f64 = values.split_whitespace().nth(2)?.parse().ok()?;
    Some((name.trim().to_string(), signal as i32))
}

#[cfg(target_os = "linux")]
mod linux {
    use std::net::UdpSocket;
    use std::os::fd::AsRawFd;

    const SIOCGIWFREQ: libc::c_ulong = 0x8B05;
    const SIOCGIWRATE: libc::c_ulong = 0x8B21;

    /// `struct iwreq` in `linux/wireless.h`. Both answers begin with a number.
    #[repr(C, align(8))]
    struct Request {
        name: [u8; 16],
        value: i32,
        exponent: i16,
        rest: [u8; 10],
    }
    const _: () = assert!(size_of::<Request>() == 32);

    fn ask(interface: &str, what: libc::c_ulong) -> Option<Request> {
        let mut request = Request {
            name: [0; 16],
            value: 0,
            exponent: 0,
            rest: [0; 10],
        };
        // The last byte stays zero.
        if interface.len() >= request.name.len() {
            return None;
        }
        request.name[..interface.len()].copy_from_slice(interface.as_bytes());
        let socket = UdpSocket::bind("127.0.0.1:0").ok()?;
        // SAFETY: both questions take a `struct iwreq` and write nothing outside it.
        let rc = unsafe { libc::ioctl(socket.as_raw_fd(), what as _, &mut request) };
        (rc == 0).then_some(request)
    }

    pub(super) fn frequency_mhz(interface: &str) -> Option<u32> {
        let answer = ask(interface, SIOCGIWFREQ)?;
        let hertz = f64::from(answer.value) * 10f64.powi(answer.exponent.into());
        // Some drivers give a channel number instead.
        (hertz > 1e9).then_some((hertz / 1e6).round() as u32)
    }

    pub(super) fn link_mbps(interface: &str) -> Option<u32> {
        let bits = ask(interface, SIOCGIWRATE)?.value;
        u32::try_from(bits / 1_000_000)
            .ok()
            .filter(|mbps| *mbps > 0)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn reads_the_signal_of_the_first_interface() {
        let table = "Inter-| sta-|   Quality        |   Discarded packets\n \
                     face | tus | link level noise |  nwid  crypt\n \
                     wlp3s0: 0000   58.  -52.  -256        0      0\n";
        assert_eq!(first_interface(table), Some(("wlp3s0".to_string(), -52)));
        let without: String = table.lines().take(2).map(|l| format!("{l}\n")).collect();
        assert_eq!(first_interface(&without), None);
    }
}
