import Foundation

/// What `skymux fix --json` found: which part slows the internet down, and what SkyMux can do.
public struct Checkup: Equatable, Sendable, Decodable {
    /// Something to blame, in the words of the command.
    public struct Part: Equatable, Sendable, Decodable {
        public let title: String
        public let explanation: String
        /// What only the person can do.
        public let you: String
    }

    public enum Fix: String, Sendable, Decodable {
        case fastNames = "fast_names"
        case turnOnBoost = "turn_on_boost"
        case turnOffBoost = "turn_off_boost"
        case turnOn = "turn_on"
    }

    /// Worst first. Empty when nothing slows the connection down.
    public let findings: [Part]
    /// False when the network blocked part of the check.
    public let isComplete: Bool
    public let tried: Fix?
    /// Boost fits, but there was no server to try it with.
    public let boostMayHelp: Bool
    /// Seconds to open the test page.
    public let pageWithout: Double?
    public let pageWith: Double?
    public let isBetter: Bool
    public let wifiMs: Double?
    public let internetMs: Double?
    public let busyMs: Double?
    public let downloadMbps: Double?
    public let uploadMbps: Double?
    public let networkSummary: String?

    public init?(json: Data) {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        // The command writes a plain hyphen, which would let the word break in two.
        let text = String(decoding: json, as: UTF8.self).replacingOccurrences(of: "Wi-Fi", with: wifi)
        guard let checkup = try? decoder.decode(Checkup.self, from: Data(text.utf8)) else { return nil }
        self = checkup
    }

    /// Nil when the findings say it all.
    public var summary: String? {
        if !isComplete { return "This \(wifi) blocks part of the check, so there may be causes it can't see." }
        return findings.isEmpty ? "Your connection is fine. Nothing here slows websites down." : nil
    }

    /// Whether what was tried helped.
    public var verdict: String? {
        guard let without = pageWithout else { return nil }
        guard let with = pageWith else { return "The test page opens in \(Self.seconds(without))." }
        guard isBetter else { return "SkyMux isn't helping on this \(wifi) right now." }
        return String(format: "Pages start %.1f× sooner with SkyMux.", without / max(with, 0.01))
    }

    public static func seconds(_ value: Double) -> String { String(format: "%.1f s", value) }
}
