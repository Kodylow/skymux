//! Plain words for each cause, what SkyMux can do about it, and the one thing only a person can do.

use super::judge::Verdict;
use serde::Serialize;
use skymux_proto::checkup::{Cause, Fix};

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Advice {
    /// Which part is to blame, in a few words.
    pub title: &'static str,
    pub explanation: &'static str,
    /// What SkyMux can do itself, if anything.
    pub fix: Option<Fix>,
    /// The one thing only the person can do.
    pub you: &'static str,
}

impl Verdict {
    /// Whether Boost fits what was found.
    pub fn wants_boost(&self) -> bool {
        let causes = || self.findings.iter().map(|f| f.cause);
        // Turning on the server that is itself to blame would make it worse.
        causes().all(|c| c != Cause::BoostServer)
            && causes().any(|c| c.advice().fix == Some(Fix::TurnOnBoost))
    }
}

/// What to tell people about a cause.
pub trait Advise {
    fn advice(self) -> Advice;
}

impl Advise for Cause {
    fn advice(self) -> Advice {
        let (title, explanation, fix, you) = match self {
            Self::Offline => (
                "No internet",
                "Nothing on the internet answers.",
                None,
                "Check that Wi-Fi is on. If it is, restart the router.",
            ),
            Self::SignInNeeded => (
                "Sign in to the Wi-Fi first",
                "This network shows its own page until you sign in.",
                None,
                "Open http://neverssl.com in a browser and sign in.",
            ),
            Self::Wifi => (
                "Your Wi-Fi",
                "The slow part is between this device and the router. The internet behind it is faster.",
                Some(Fix::TurnOnBoost),
                "Move closer to the router, or switch to its 5 GHz network.",
            ),
            Self::WeakSignal => (
                "A weak Wi-Fi signal",
                "The router is too far away, or walls are in between. The internet behind it is faster.",
                Some(Fix::TurnOnBoost),
                "Move closer to the router, or move the router into the open. Then check again.",
            ),
            Self::SlowBand => (
                "The slow Wi-Fi band",
                "This device uses 2.4 GHz, which is slow and shared with many neighbors.",
                Some(Fix::TurnOnBoost),
                "Connect to the router's 5 GHz network. Its name often ends in 5G.",
            ),
            Self::CrowdedWifi => (
                "Crowded Wi-Fi",
                "Your signal is good, but other devices keep the Wi-Fi busy.",
                Some(Fix::TurnOnBoost),
                "Pause downloads on other devices. At home, set the router's channel to automatic and restart it.",
            ),
            Self::RouterQueue => (
                "Your router's queue",
                "When something downloads or uploads, everything else waits in a long line.",
                Some(Fix::TurnOnBoost),
                "Turn on SQM or Smart Queues in the router's settings. eero, UniFi and GL.iNet have it.",
            ),
            Self::OthersBusy => (
                "Someone else on this Wi-Fi",
                "Another device is using most of the connection. It isn't this one.",
                Some(Fix::TurnOnBoost),
                "Pause big downloads, uploads and cloud backups on other devices.",
            ),
            Self::BackgroundApp => (
                "An app on this device",
                "Something here is downloading or uploading in the background.",
                Some(Fix::TurnOnBoost),
                "Pause cloud backups, app updates and downloads on this device.",
            ),
            Self::SlowLine => (
                "Your internet connection",
                "The Wi-Fi is fine, but the line behind the router is slow.",
                None,
                "Restart the router. If it stays slow, ask the provider to check the line.",
            ),
            Self::LineLoss => (
                "Your internet connection",
                "Data gets lost after it leaves your router, and has to be sent again.",
                Some(Fix::TurnOnBoost),
                "Ask the provider to check the line for lost packets.",
            ),
            Self::FarLink => (
                "A long way to the internet",
                "Every answer takes long to come back, as it does over a satellite.",
                Some(Fix::TurnOnBoost),
                "Nothing you can change. If there is another network, try that one.",
            ),
            Self::ConnectionLimit => (
                "A limit on each connection",
                "This network gives each connection only a small part of its speed.",
                Some(Fix::TurnOnBoost),
                "Ask whoever runs this network, or use another one.",
            ),
            Self::SlowNames => (
                "Looking up websites",
                "The network is slow to find websites' addresses, so every page starts late.",
                Some(Fix::FastNames),
                "Set the router's DNS server to 1.1.1.1.",
            ),
            Self::BrokenIpv6 => (
                "Broken IPv6",
                "The network offers a second way to websites, called IPv6, that leads nowhere.",
                Some(Fix::TurnOn),
                "Turn IPv6 off in the router's settings.",
            ),
            Self::BigPacketsLost => (
                "Big packets get lost",
                "Small requests work, but larger answers vanish, so pages hang half way.",
                Some(Fix::TurnOnBoost),
                "Set the router's MTU to 1400. If you use another VPN, turn it off.",
            ),
            Self::Route => (
                "The way to this website",
                "Your connection is fine, but the path to this website is long.",
                Some(Fix::TurnOnBoost),
                "Try again later. Other websites aren't affected.",
            ),
            Self::SlowSite => (
                "This website",
                "Your connection is fine. The website takes long to answer.",
                None,
                "Try again later. Nothing on your side will help.",
            ),
            Self::BoostServer => (
                "Your Boost server",
                "The server is too far away or doesn't answer, so SkyMux itself slows you down.",
                Some(Fix::TurnOffBoost),
                "Turn Boost off here, or use a server closer to you.",
            ),
        };
        Advice {
            title,
            explanation,
            fix,
            you,
        }
    }
}
