//! What a check of someone's connection found, in names from fixed lists. The app explains them, and
//! a device whose owner agreed to share sends them to its relay.

use serde::{Deserialize, Serialize};

/// Why the internet is slow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    /// Nothing on the internet answers.
    Offline,
    /// The network shows its own page until someone signs in.
    SignInNeeded,
    /// Slow Wi-Fi between this device and the router, on a device that doesn't say why.
    Wifi,
    /// The Wi-Fi signal is too weak here.
    WeakSignal,
    /// The Wi-Fi uses 2.4 GHz, which is slow and shared with many neighbors.
    SlowBand,
    /// The device is on 2.4 GHz even though the same router offers 5 or 6 GHz nearby.
    BetterBandAvailable,
    /// The device is stuck on a distant access point while a stronger one for the same network is nearby.
    StickyAccessPoint,
    /// The device receives from the router well, but struggles to transmit back.
    WeakUploadLink,
    /// Neighboring networks are saturating the same Wi-Fi channel.
    CrowdedChannel,
    /// Active Bluetooth on 2.4 GHz is adding Wi-Fi jitter.
    BluetoothInterference,
    /// Device battery saver or low-power mode is holding back the Wi-Fi radio.
    LowPowerMode,
    /// Other devices keep the Wi-Fi busy. The signal is good and the band is fast.
    CrowdedWifi,
    /// Downloads or uploads fill a long queue at the router, and everything else waits in it.
    RouterQueue,
    /// Someone or something else on this network is using most of it.
    OthersBusy,
    /// An app on this device is using most of the connection.
    BackgroundApp,
    /// The internet connection itself has little speed.
    SlowLine,
    /// The internet connection loses packets beyond the router.
    LineLoss,
    /// A satellite or another very long way to everything.
    FarLink,
    /// Each connection gets only a small part of the speed.
    ConnectionLimit,
    /// Looking up names takes long or fails.
    SlowNames,
    /// IPv6 is offered but leads nowhere.
    BrokenIpv6,
    /// Full-size packets vanish.
    BigPacketsLost,
    /// The way to this one website is long or loses packets.
    Route,
    /// The website itself takes long to answer.
    SlowSite,
    /// The Boost server is too far away or doesn't answer.
    BoostServer,
}

/// Something SkyMux can change by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Fix {
    /// Look names up at a fast public server.
    FastNames,
    /// Send traffic over several connections through a server.
    TurnOnBoost,
    /// Go straight to websites instead of through a server.
    TurnOffBoost,
    /// Try IPv4 and IPv6 side by side. SkyMux always does this while it is on.
    TurnOn,
}

/// The longest page time that anyone reports, in seconds. Longer ones count as this.
pub const MAX_PAGE_SECS: f64 = 20.0;

/// How one check went on one device.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Checkup {
    /// The worst cause. `None` if the connection was fine.
    pub slowest: Option<Cause>,
    /// `None` if there was no fix to try.
    pub tried: Option<Fix>,
    /// Seconds to open a test page, in half seconds.
    pub without: f64,
    /// The same with the fix.
    pub with: Option<f64>,
}

impl Checkup {
    pub fn new(slowest: Option<Cause>, tried: Option<(Fix, f64)>, without: f64) -> Self {
        let roughly = |secs: f64| (secs * 2.0).round().clamp(0.0, MAX_PAGE_SECS * 2.0) / 2.0;
        Self {
            slowest,
            tried: tried.map(|(fix, _)| fix),
            without: roughly(without),
            with: tried.map(|(_, with)| roughly(with)),
        }
    }

    /// Whether a device could have made it.
    pub(crate) fn is_possible(&self) -> bool {
        let fits = |secs: f64| (0.0..=MAX_PAGE_SECS).contains(&secs);
        self.tried.is_some() == self.with.is_some()
            && fits(self.without)
            && self.with.is_none_or(fits)
    }
}
