/// Airline sign-in pages and the addresses devices use to detect them. They only work when asked
/// for over the cabin Wi-Fi itself, so they and their subdomains must never go through SkyMux.
///
/// Every app needs the same list. The tests below compare it with the copies in Android's
/// `FlightDetector.kt` and the iPhone's `SkyMuxTunnelSettings.swift`.
pub const SIGN_IN_HOSTS: [&str; 22] = [
    "captive.apple.com",
    "connectivitycheck.gstatic.com",
    "clients3.google.com",
    "msftconnecttest.com",
    "southwestwifi.com",
    "deltawifi.com",
    "wifi.delta.com",
    "unitedwifi.com",
    "wifi.united.com",
    "aainflight.com",
    "alaskawifi.com",
    "flyfi.com",
    "fly-fi.com",
    "gogoinflight.com",
    "inflightinternet.com",
    "wifionboard.com",
    "inflight-wifi.com",
    "lufthansa-flynet.com",
    "viasat.com",
    "panasonic.aero",
    "pacwisp.net",
    "inflight.onair.aero",
];

/// The proxy auto-config script that sends browser traffic to the local HTTP proxy.
///
/// Sign-in pages and local addresses skip the proxy, and browsers go direct when the proxy is gone.
/// `proxy_host` must already be a plain host name or address, because it is written into the script.
pub fn proxy_pac(proxy_host: &str, proxy_port: u16) -> String {
    let sign_in = SIGN_IN_HOSTS.map(|h| format!("\"{h}\"")).join(", ");
    format!(
        r#"function FindProxyForURL(url, host) {{
  host = host.toLowerCase();
  if (isPlainHostName(host) || shExpMatch(host, "*.local") ||
      /^(127|10|192\.168|169\.254|172\.(1[6-9]|2[0-9]|3[01]))\.[0-9.]+$/.test(host)) {{
    return "DIRECT";
  }}
  var signIn = [{sign_in}];
  for (var i = 0; i < signIn.length; i++) {{
    if (host === signIn[i] || shExpMatch(host, "*." + signIn[i])) {{
      return "DIRECT";
    }}
  }}
  return "PROXY {proxy_host}:{proxy_port}; DIRECT";
}}
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The quoted names in `source` after `start`, up to the next `end`.
    fn quoted<'a>(source: &'a str, start: &str, end: char) -> Vec<&'a str> {
        let list = source
            .split_once(start)
            .and_then(|(_, rest)| rest.split_once(end))
            .unwrap_or_else(|| panic!("no {start}"))
            .0;
        let hosts: Vec<&str> = list.split('"').skip(1).step_by(2).collect();
        assert!(hosts.contains(&"southwestwifi.com"), "parsed {hosts:?}");
        hosts
    }

    #[test]
    fn the_phones_skip_the_same_sign_in_pages() {
        let android = quoted(
            include_str!(
                "../../../mobile/android/app/src/main/java/dev/skymux/flight/FlightDetector.kt"
            ),
            "PORTAL_BYPASS_HOSTS: List<String> = listOf(",
            ')',
        );
        let iphone = quoted(
            include_str!("../../../mobile/ios/Sources/Engine/SkyMuxTunnelSettings.swift"),
            "airlinePortalDomains = [",
            ']',
        );
        for host in android.iter().chain(&iphone) {
            assert!(SIGN_IN_HOSTS.contains(host), "only a phone skips {host}");
        }
        // The others are the addresses that devices other than an iPhone use to detect a page.
        for host in &SIGN_IN_HOSTS[4..] {
            assert!(iphone.contains(host), "the iPhone doesn't skip {host}");
        }
    }
}
