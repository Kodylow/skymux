//! What the system says about the Wi-Fi connection.

use serde::{Deserialize, Serialize};

/// Known router or access-point makers, identified locally from the first three bytes (OUI) of the
/// access point's hardware address. The full address is never kept or sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouterVendor {
    Eero,
    UniFi,
    TpLink,
    Netgear,
    Asus,
    GoogleNest,
    Linksys,
    Apple,
    Comcast,
    Cisco,
    Aruba,
    Ruckus,
    Starlink,
}

impl RouterVendor {
    /// Human-readable brand name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Eero => "eero",
            Self::UniFi => "UniFi",
            Self::TpLink => "TP-Link",
            Self::Netgear => "Netgear",
            Self::Asus => "ASUS",
            Self::GoogleNest => "Google Nest Wi-Fi",
            Self::Linksys => "Linksys",
            Self::Apple => "Apple",
            Self::Comcast => "Xfinity",
            Self::Cisco => "Cisco",
            Self::Aruba => "Aruba",
            Self::Ruckus => "Ruckus",
            Self::Starlink => "Starlink",
        }
    }

    /// Tailored router queue (SQM) advice when bufferbloat is found.
    pub fn sqm_advice(self) -> &'static str {
        match self {
            Self::Eero => "In the eero app, open Discover → eero Labs and turn on Optimize for Conferencing & Gaming.",
            Self::UniFi => "In UniFi Network, open Settings → Internet → WAN and turn on Smart Queues.",
            Self::TpLink => "In the TP-Link Tether app, open QoS and give video calls or this device priority.",
            Self::Netgear => "In the Netgear Nighthawk app or router page, turn on Dynamic QoS.",
            Self::Asus => "In the ASUS router app, open QoS and turn on Adaptive QoS.",
            Self::GoogleNest => "In the Google Home app, open Wi-Fi → Settings → Preferred activities and turn on Video conferencing.",
            Self::Linksys => "In the Linksys app, turn on Device Prioritization for this device.",
            Self::Starlink => "Starlink's built-in router has no queue control. Turn on Boost here, or put an SQM router in bypass mode.",
            Self::Comcast => "Xfinity gateways have no queue control. Turn on Boost here, or use a router with SQM in bridge mode.",
            Self::Cisco | Self::Aruba | Self::Ruckus => "This looks like a managed network. Turn on Boost so your traffic doesn't wait behind everyone else.",
            Self::Apple => "Turn on Boost here, or pause large uploads on other devices.",
        }
    }

    /// Looks up a common router vendor from an OUI prefix such as `AA:BB:CC` or `aabbcc`.
    pub fn from_oui(raw: &str) -> Option<Self> {
        let hex: String = raw
            .chars()
            .filter(|c| c.is_ascii_hexdigit())
            .take(6)
            .collect::<String>()
            .to_ascii_uppercase();
        if hex.len() != 6 {
            return None;
        }
        match hex.as_str() {
            // eero
            "74ACB9" | "802AA8" | "F09FC2" | "18E829" | "245A4C" | "68D79A" | "788A20"
            | "B4FBE4" | "DC9FDB" | "E063DA" | "FC3497" => Some(Self::UniFi),
            "189088" | "38420B" | "44D9E7" | "50F14A" | "6C21A2" | "78D294" | "98DE0B"
            | "B09575" | "CC65AD" | "D8EC5E" | "F4F5E8" => Some(Self::Eero),
            // Google / Nest Wi-Fi
            "3C5AB4" | "546009" | "94EB2C" | "A47733" | "D86C63" | "F4F5D8" => {
                Some(Self::GoogleNest)
            }
            // TP-Link
            "14EBB6" | "1C3BF3" | "30DE4B" | "50C7BF" | "54AF97" | "6032B1" | "6C5AB0"
            | "784476" | "98DAC4" | "B0BE76" | "C006C3" | "D807B6" | "E848B8" | "F4F26D" => {
                Some(Self::TpLink)
            }
            // Netgear
            "00146C" | "001E2A" | "20E52A" | "28C68E" | "3C3786" | "4494FC" | "6CB0CE"
            | "841B5E" | "9C3DCF" | "A040A0" | "B03956" | "C40415" | "E0469A" => {
                Some(Self::Netgear)
            }
            // ASUS
            "04421A" | "08606E" | "107B44" | "1C872C" | "2C4D54" | "38D547" | "50465D"
            | "6045CB" | "708BCD" | "88D7F6" | "A85E45" | "B06EBF" | "D45D64" | "F02F74" => {
                Some(Self::Asus)
            }
            // Linksys
            "0014BF" | "00259C" | "149182" | "24F5A2" | "58EF68" | "6038E0" | "98FC11"
            | "C05627" | "E89F80" => Some(Self::Linksys),
            // Starlink
            "74249F" | "265A4C" | "3498B5" => Some(Self::Starlink),
            // Comcast / Arris / Technicolor gateways
            "001DD6" | "105611" | "38700C" | "5C8FE0" | "6C2E85" | "84948C" | "A897DC"
            | "C8FB26" | "E45D51" => Some(Self::Comcast),
            // Cisco / Meraki
            "00180A" | "0C8DDB" | "3456FE" | "881544" | "AC17C8" | "E0553D" => Some(Self::Cisco),
            // Aruba / HPE
            "000B86" | "204C03" | "24DE9A" | "6CF37F" | "9C1C12" | "D8C7C8" => Some(Self::Aruba),
            // Ruckus
            "002482" | "24C9A1" | "58B633" | "74911A" | "C4108A" | "F0B052" => Some(Self::Ruckus),
            // Apple AirPort / hotspot
            "001EC2" | "28CFDA" | "60C547" | "A4B197" | "F0B479" => Some(Self::Apple),
            _ => None,
        }
    }
}

/// Apps fill in what their system tells them. Linux tells this program directly, see [`Self::read`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RadioInfo {
    /// Received signal. -50 is strong, -80 barely works.
    pub signal_dbm: Option<i32>,
    /// Noise floor in dBm (available on macOS CoreWLAN). Lower is quieter (-95 is clean).
    pub noise_dbm: Option<i32>,
    pub frequency_mhz: Option<u32>,
    /// What the radios agreed on at the moment. Real transfers reach about half of it.
    pub link_mbps: Option<u32>,
    /// Transmit PHY link speed in Mbps (device -> router).
    pub tx_mbps: Option<u32>,
    /// Receive PHY link speed in Mbps (router -> device).
    pub rx_mbps: Option<u32>,
    /// Wi-Fi channel number (e.g. 1, 6, 11, 36, 149).
    pub channel: Option<u32>,
    /// Channel width in MHz (20, 40, 80, 160, 320).
    pub channel_width_mhz: Option<u32>,
    /// Wi-Fi generation: 4 (n), 5 (ac), 6 (ax), 7 (be).
    pub wifi_standard: Option<u8>,
    /// First three bytes (OUI) of the access point's MAC address, e.g. "AA:BB:CC".
    pub bssid_oui: Option<String>,
    /// Number of neighboring access points sharing or overlapping the current channel.
    pub same_channel_aps: Option<u32>,
    /// A cleaner channel seen in the nearby scan, if one exists.
    pub recommended_channel: Option<u32>,
    /// Frequency (MHz) of a 5 GHz or 6 GHz twin offered by the same network while on 2.4 GHz.
    pub better_band_mhz: Option<u32>,
    /// Signal (dBm) of a stronger access point broadcasting the same network name nearby.
    pub stronger_same_ssid_dbm: Option<i32>,
    /// Whether Bluetooth audio/peripherals are active on this device.
    pub bluetooth_active: Option<bool>,
    /// Whether device power-saver / low-power mode is currently on.
    pub power_save: Option<bool>,
    /// Measured physical distance to the access point in meters (802.11mc RTT), if supported.
    pub rtt_distance_m: Option<f64>,
}

impl RadioInfo {
    /// True when no radio measurements are present.
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    /// Signal-to-noise ratio in dB when both signal and noise floor are known.
    pub fn snr_db(&self) -> Option<i32> {
        Some(self.signal_dbm? - self.noise_dbm?)
    }

    /// Too weak for full speed: the radios slow down and send most things twice.
    pub fn is_weak(&self) -> Option<bool> {
        if let Some(snr) = self.snr_db() {
            if snr < 20 {
                return Some(true);
            }
        }
        self.signal_dbm.map(|dbm| dbm < -70)
    }

    /// 2.4 GHz.
    pub fn is_slow_band(&self) -> Option<bool> {
        self.frequency_mhz.map(|mhz| mhz < 2500)
    }

    /// True when the device hears the router fine but can barely transmit back.
    pub fn is_asymmetric_tx(&self) -> bool {
        let Some(tx) = self.tx_mbps else {
            return false;
        };
        let rx = self.rx_mbps.or(self.link_mbps).unwrap_or(0);
        tx > 0 && tx <= 30 && rx >= 100 && rx >= tx.saturating_mul(4)
    }

    /// How many dB stronger another access point for the same network is, when sticky-AP applies.
    pub fn sticky_ap_gain_db(&self) -> Option<i32> {
        let gain = self.stronger_same_ssid_dbm? - self.signal_dbm?;
        (gain >= 10).then_some(gain)
    }

    /// True when on 2.4 GHz and the same network also broadcasts 5 GHz or 6 GHz nearby.
    pub fn has_better_band(&self) -> bool {
        self.is_slow_band() == Some(true) && self.better_band_mhz.is_some_and(|mhz| mhz >= 5000)
    }

    /// True when nearby scan shows heavy co-channel contention.
    pub fn is_crowded_channel(&self) -> bool {
        self.same_channel_aps.is_some_and(|n| n >= 4)
    }

    /// Band label for summaries.
    pub fn band_label(&self) -> Option<&'static str> {
        let mhz = self.frequency_mhz?;
        Some(if mhz < 2500 {
            "2.4 GHz"
        } else if mhz < 5925 {
            "5 GHz"
        } else {
            "6 GHz"
        })
    }

    /// Wi-Fi generation label.
    pub fn standard_label(&self) -> Option<&'static str> {
        match self.wifi_standard? {
            4 => Some("Wi-Fi 4"),
            5 => Some("Wi-Fi 5"),
            6 => Some("Wi-Fi 6"),
            7 => Some("Wi-Fi 7"),
            _ => None,
        }
    }

    /// Router brand inferred locally from the gateway/AP OUI.
    pub fn vendor(&self) -> Option<RouterVendor> {
        RouterVendor::from_oui(self.bssid_oui.as_deref()?)
    }

    /// Short plain-language summary of the Wi-Fi link, e.g. `5 GHz · Wi-Fi 6 · -62 dBm · eero`.
    pub fn summary(&self) -> Option<String> {
        let mut parts: Vec<String> = Vec::new();
        if let Some(band) = self.band_label() {
            parts.push(band.to_string());
        }
        if let Some(std) = self.standard_label() {
            parts.push(std.to_string());
        }
        if let Some(dbm) = self.signal_dbm {
            if let Some(snr) = self.snr_db() {
                parts.push(format!("{dbm} dBm (SNR {snr} dB)"));
            } else {
                parts.push(format!("{dbm} dBm"));
            }
        }
        if let Some(m) = self.rtt_distance_m.filter(|m| *m > 0.0 && *m < 200.0) {
            parts.push(format!("~{m:.1} m away"));
        }
        if let Some(vendor) = self.vendor() {
            parts.push(vendor.name().to_string());
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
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
                ..Self::default()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vendor_lookup_handles_colon_and_plain_hex() {
        assert_eq!(
            RouterVendor::from_oui("74:ac:b9"),
            Some(RouterVendor::UniFi)
        );
        assert_eq!(RouterVendor::from_oui("189088"), Some(RouterVendor::Eero));
        assert_eq!(
            RouterVendor::from_oui("50:C7:BF"),
            Some(RouterVendor::TpLink)
        );
        assert_eq!(
            RouterVendor::from_oui("74:24:9F"),
            Some(RouterVendor::Starlink)
        );
        assert_eq!(RouterVendor::from_oui("00:00:00"), None);
        assert_eq!(RouterVendor::from_oui("zz"), None);
    }

    #[test]
    fn detects_asymmetric_tx_sticky_ap_and_low_snr() {
        let radio = RadioInfo {
            signal_dbm: Some(-68),
            noise_dbm: Some(-84), // SNR 16 dB -> weak despite -68 dBm
            frequency_mhz: Some(2437),
            tx_mbps: Some(12),
            rx_mbps: Some(240),
            stronger_same_ssid_dbm: Some(-54),
            better_band_mhz: Some(5180),
            same_channel_aps: Some(6),
            wifi_standard: Some(6),
            bssid_oui: Some("18:90:88".to_string()),
            ..RadioInfo::default()
        };
        assert_eq!(radio.snr_db(), Some(16));
        assert_eq!(radio.is_weak(), Some(true));
        assert!(radio.is_asymmetric_tx());
        assert_eq!(radio.sticky_ap_gain_db(), Some(14));
        assert!(radio.has_better_band());
        assert!(radio.is_crowded_channel());
        assert_eq!(radio.vendor(), Some(RouterVendor::Eero));
    }

    #[test]
    fn summary_formats_cleanly() {
        let radio = RadioInfo {
            signal_dbm: Some(-61),
            noise_dbm: Some(-92),
            frequency_mhz: Some(5180),
            wifi_standard: Some(6),
            bssid_oui: Some("74:AC:B9".to_string()),
            rtt_distance_m: Some(4.2),
            ..RadioInfo::default()
        };
        assert_eq!(
            radio.summary().as_deref(),
            Some("5 GHz · Wi-Fi 6 · -61 dBm (SNR 31 dB) · ~4.2 m away · UniFi")
        );
    }

    #[cfg(target_os = "linux")]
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
