import Foundation

/// Network rules shared by the tunnel extension and its tests.
public enum SkyMuxTunnelSettings {
    /// Hosts that must skip the accelerator. Airline sign-in pages only load over the cabin
    /// Wi-Fi itself, so sending them through a relay would lock the passenger out.
    public static let bypassHosts = [
        "localhost",
        "127.0.0.1",
        "*.local",
        "captive.apple.com",
    ] + airlinePortalDomains.flatMap { [$0, "*.\($0)"] }

    static let airlinePortalDomains = [
        "aainflight.com",
        "deltawifi.com",
        "gogoinflight.com",
        "inflightinternet.com",
        "panasonic.aero",
        "southwestwifi.com",
        "unitedwifi.com",
        "viasat.com",
    ]
}
