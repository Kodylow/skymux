//! Connections that nobody waits for: updates, backups and folders that sync.

use skymux_proto::Purpose;

/// Servers that only carry such things, with all their subdomains. Someone who downloads from one on
/// purpose loses little, because these wait only while a page loads.
///
/// From the makers' own lists for network administrators:
/// - Apple: <https://support.apple.com/101555>
/// - Google: <https://support.google.com/work/android/answer/10513641>
/// - Microsoft: <https://learn.microsoft.com/windows/privacy/windows-11-endpoints-non-enterprise-editions>
const HOSTS: [&str; 18] = [
    // iCloud Drive, photos and backups.
    "icloud-content.com",
    "icloud-content.com.cn",
    // System updates.
    "appldnld.apple.com",
    "swcdn.apple.com",
    "swdist.apple.com",
    "swdownload.apple.com",
    "updates.cdn-apple.com",
    "updates-http.cdn-apple.com",
    // Google Play, Chrome and Android updates.
    "gvt1.com",
    "dl.google.com",
    "ota.googlezip.net",
    // Windows and Microsoft Store updates.
    "delivery.mp.microsoft.com",
    "do.dsp.mp.microsoft.com",
    "windowsupdate.com",
    "update.microsoft.com",
    "definitionupdates.microsoft.com",
    "adl.windows.com",
    // OneDrive.
    "storage.live.com",
];

pub(crate) fn purpose_of(host: &str) -> Purpose {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let is_background = HOSTS.iter().any(|known| {
        host.strip_suffix(known)
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
    });
    if is_background {
        Purpose::Background
    } else {
        Purpose::Ordinary
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_listed_servers_and_their_subdomains_are_background() {
        for host in [
            "p101-content.icloud-content.com",
            "SWCDN.apple.com.",
            "tlu.dl.delivery.mp.microsoft.com",
            "gvt1.com",
        ] {
            assert_eq!(purpose_of(host), Purpose::Background, "{host}");
        }
        for host in [
            "www.icloud.com",
            "apple.com",
            "notgvt1.com",
            "gvt1.com.example",
            "",
        ] {
            assert_eq!(purpose_of(host), Purpose::Ordinary, "{host}");
        }
    }
}
