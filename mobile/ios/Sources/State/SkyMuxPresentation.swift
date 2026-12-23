import Foundation

/// The part of the engine's status that the app shows.
public struct SkyMuxEngineStatus: Decodable, Equatable {
    public var liveCarriers = 0
    public var healthyCarriers = 0
    public var targetCarriers = 0
    public var avgRttMs = 0.0
    public var hedgedFailovers = 0
    public var blackholeEvictions: Int?
    public var bytesTx = 0
    public var bytesRx = 0
    /// Why the server can't be used. Present only while no connection to it works.
    public var lastFailure: Failure?

    public struct Failure: Decodable, Equatable {
        public let reason: String
    }

    public static func decode(_ data: Data) -> SkyMuxEngineStatus? {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try? decoder.decode(SkyMuxEngineStatus.self, from: data)
    }
}

/// A measured comparison of this connection with and without SkyMux.
public struct SkyMuxSpeedCheck: Decodable, Equatable {
    public struct Sample: Decodable, Equatable {
        public let ok: Int
        public let total: Int
        public let bytes: Int
        public let p50Ms: Double

        /// Every round loaded and brought data back. A server that hangs up at once also answers
        /// fast, so a time without data says nothing about speed.
        public var isUsable: Bool {
            ok > 0 && ok == total && bytes > 0 && p50Ms > 0
        }

        private enum CodingKeys: String, CodingKey {
            case ok, total, bytes
            case p50Ms = "p50_ms"
        }
    }

    public let baselineDirect: Sample
    public let withSkyMux: Sample

    private enum CodingKeys: String, CodingKey {
        case baselineDirect = "baseline_direct"
        case withSkyMux = "skymux_socks_e2e"
    }

    public static func decode(_ data: Data) -> SkyMuxSpeedCheck? {
        try? JSONDecoder().decode(SkyMuxSpeedCheck.self, from: data)
    }

    public var headline: String {
        guard baselineDirect.isUsable, withSkyMux.isUsable else {
            return "The check couldn't be completed. Try again in a moment."
        }
        let ratio = baselineDirect.p50Ms / withSkyMux.p50Ms
        guard ratio >= 1.1 else {
            return "SkyMux isn't helping on this Wi\u{2011}Fi right now."
        }
        return "Pages start \(String(format: "%.1f", ratio))× sooner with SkyMux."
    }

    public static func timeLabel(_ sample: Sample) -> String {
        sample.isUsable ? String(format: "%.1f s", sample.p50Ms / 1000) : "No result"
    }
}

/// A failure in words a passenger can act on. The raw reason is kept for Details.
public struct SkyMuxIssue: Equatable {
    public enum Remedy: Equatable {
        case tryAgain
        case turnOffBoost
        case connectServer

        public var label: String {
            switch self {
            case .tryAgain: return "Try again"
            case .turnOffBoost: return "Turn off Boost"
            case .connectServer: return "Connect your server"
            }
        }
    }

    public let sentence: String
    public let remedy: Remedy
    public let detail: String?

    static let permissionErrorCode = 5 // NEVPNError.configurationReadWriteFailed

    /// iOS reports a declined VPN prompt as a failure to write the VPN configuration.
    public static func isPermissionDenied(_ error: Error) -> Bool {
        let error = error as NSError
        return error.domain == "NEVPNErrorDomain" && error.code == permissionErrorCode
    }

    public static func startFailure(_ error: Error?) -> SkyMuxIssue {
        guard let error = error else {
            return SkyMuxIssue(sentence: "Check the Wi\u{2011}Fi, then try again.", remedy: .tryAgain, detail: nil)
        }
        let nsError = (error as? SkyMuxConfigError)?.asNSError() ?? error as NSError
        let isServerDetails = nsError.domain == SkyMuxConfigError.errorDomain
            && SkyMuxConfigError.codeRange.contains(nsError.code)
        return SkyMuxIssue(
            sentence: isServerDetails
                ? "Your server's details are missing or damaged. Connect it again."
                : "Check the Wi\u{2011}Fi, then try again.",
            remedy: isServerDetails ? .connectServer : .tryAgain,
            detail: nsError.localizedDescription
        )
    }

    static let serverUnreachable = SkyMuxIssue(
        sentence: "Boost can't reach your server, so pages won't load.",
        remedy: .turnOffBoost,
        detail: "No healthy connection to the relay."
    )

    static let serverRejected = SkyMuxIssue(
        sentence: "Your server no longer accepts this iPhone. Connect it again with a new code.",
        remedy: .connectServer,
        detail: "The relay rejected the saved token."
    )

    static let serverNotTrusted = SkyMuxIssue(
        sentence: "Boost couldn't make a secure connection to your server, so pages won't load.",
        remedy: .turnOffBoost,
        detail: "TLS failed, for example because of an unexpected relay certificate."
    )

    static let engineSilent = SkyMuxIssue(
        sentence: "SkyMux stopped responding. Try again to restart it.",
        remedy: .tryAgain,
        detail: "The tunnel extension did not answer status messages."
    )
}

/// The one state the main screen shows. Words come from the shared design system.
public enum SkyMuxHomeState: Equatable {
    case needsPermission
    case off
    case signIn
    case noInternet
    case failed(SkyMuxIssue)
    case connecting
    case reconnecting
    case slow
    case on
    case boost
    /// Boost is chosen but its server doesn't answer, so the engine opens pages directly.
    case boostAway

    public var title: String {
        switch self {
        case .needsPermission: return "Allow SkyMux to connect"
        case .off: return "Off"
        case .signIn: return "Sign in to the Wi\u{2011}Fi first"
        case .noInternet: return "No internet"
        case .failed: return "Couldn't connect"
        case .connecting: return "Connecting…"
        case .reconnecting: return "Reconnecting…"
        case .slow: return "On, but Wi\u{2011}Fi is slow"
        case .on: return "On"
        case .boost: return "On with Boost"
        case .boostAway: return "On, without Boost"
        }
    }

    public var sentence: String {
        switch self {
        case .needsPermission: return "Your iPhone needs your OK first."
        case .off: return "Turn on for steadier Wi\u{2011}Fi."
        case .signIn: return "Open the airline's page, then come back."
        case .noInternet: return "SkyMux will continue when Wi\u{2011}Fi is back."
        case .failed(let issue): return issue.sentence
        case .connecting: return "This can take a few seconds."
        case .reconnecting: return "The connection dropped. No need to do anything."
        case .slow: return "Boost may help."
        case .on: return "Working on this Wi\u{2011}Fi."
        case .boost: return "Using several connections at once."
        case .boostAway: return "Boost can't be reached. It will come back by itself."
        }
    }

    public var isWaiting: Bool {
        self == .connecting || self == .reconnecting
    }
}

/// Everything that decides the main screen's state.
struct SkyMuxHomeInputs {
    var tunnel: SkyMuxTunnelStatus
    var mode: SkyMuxConnectionMode
    var isStarting = false
    var permissionDenied = false
    var issue: SkyMuxIssue?
    var engine: SkyMuxEngineStatus?
    var engineIsSilent = false
    /// `nil` until a real request has been tried.
    var network: SkyMuxNetworkCondition?
    /// Whether a page loads while Boost's server is away. `nil` until one has been tried.
    var pageLoads: Bool?
    var wasHealthy = false
    /// Seconds since Boost last had, or first tried for, a working connection.
    var secondsWithoutServer: TimeInterval = 0

    static let slowDelayMs = 350.0
    static let reconnectingAfter: TimeInterval = 2
    /// A first connection over a satellite can take this long.
    static let awayAtStartAfter: TimeInterval = 8
    static let unreachableAfter: TimeInterval = 15

    var state: SkyMuxHomeState {
        if permissionDenied { return .needsPermission }
        if isStarting { return .connecting }
        switch tunnel {
        case .invalid, .disconnected, .disconnecting:
            return issue.map(SkyMuxHomeState.failed) ?? .off
        case .connecting:
            return .connecting
        case .reasserting:
            return .reconnecting
        case .connected:
            return connectedState
        }
    }

    private var connectedState: SkyMuxHomeState {
        if mode == .relay, let engine = engine, engine.healthyCarriers > 0 { return .boost }
        switch network {
        case .signInNeeded?: return .signIn
        case .offline?: return .noInternet
        case .online?, nil: break
        }
        if engineIsSilent { return .failed(.engineSilent) }
        guard mode == .relay else {
            // Without a server the engine always calls itself healthy, so wait for a real answer.
            guard network != nil else { return .connecting }
            return (engine?.avgRttMs ?? 0) >= Self.slowDelayMs ? .slow : .on
        }
        // The tunnel reports "connected" as soon as the engine runs, even if the server is down.
        guard let engine = engine else { return .connecting }
        let failure = engine.lastFailure?.reason
        if failure == "pass_rejected" { return .failed(.serverRejected) }
        switch pageLoads {
        case true?:
            let patience = wasHealthy ? Self.reconnectingAfter : Self.awayAtStartAfter
            if secondsWithoutServer >= patience { return .boostAway }
        case false?:
            if failure == "tls_failed" { return .failed(.serverNotTrusted) }
            // The engine keeps retrying by itself, so give it time.
            if secondsWithoutServer >= Self.unreachableAfter { return .failed(.serverUnreachable) }
        case nil:
            break
        }
        guard wasHealthy else { return .connecting }
        return secondsWithoutServer >= Self.reconnectingAfter ? .reconnecting : .boost
    }
}
