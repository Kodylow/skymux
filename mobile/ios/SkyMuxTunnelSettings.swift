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

    /// The same list as `SIGN_IN_HOSTS` in crates/skymux-client/src/pac.rs.
    static let airlinePortalDomains = [
        "aainflight.com",
        "alaskawifi.com",
        "deltawifi.com",
        "fly-fi.com",
        "flyfi.com",
        "gogoinflight.com",
        "inflight-wifi.com",
        "inflight.onair.aero",
        "inflightinternet.com",
        "lufthansa-flynet.com",
        "pacwisp.net",
        "panasonic.aero",
        "southwestwifi.com",
        "unitedwifi.com",
        "viasat.com",
        "wifi.delta.com",
        "wifi.united.com",
        "wifionboard.com",
    ]
}

/// Events the engine understands (`SKYMUX_NETWORK_*` in skymux.h).
public enum SkyMuxNetworkEvent: Int32 {
    case lost = 0
    case changed = 1
    case usableAgain = 2
}

/// Turns the many path updates iOS sends into the few that the engine should act on.
public struct SkyMuxNetworkTracker {
    private var lastNetwork: String?
    private var isLost = false

    public init() {}

    /// `network` identifies the current one, for example by its interfaces and gateways.
    public mutating func event(isUsable: Bool, network: String) -> SkyMuxNetworkEvent? {
        guard isUsable else {
            defer { isLost = true }
            return isLost ? nil : .lost
        }
        defer {
            lastNetwork = network
            isLost = false
        }
        if let last = lastNetwork, last != network { return .changed }
        return isLost ? .usableAgain : nil
    }
}
