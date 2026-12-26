import Foundation

/// The part of the helper's `/status` answer the app uses. Direct connections do not
/// report every counter, so missing ones count as zero instead of failing the decode.
public struct HelperStatus: Decodable, Equatable, Sendable {
    public var liveConnections: Int
    public var targetConnections: Int
    public var delayMs: Double
    public var backupFirst: Int
    public var replaced: Int
    /// The server refused the pass or key, so waiting longer will not help.
    public var isRefused: Bool

    public init(
        live: Int, target: Int, delayMs: Double = 0, backupFirst: Int = 0, replaced: Int = 0,
        isRefused: Bool = false
    ) {
        liveConnections = live
        targetConnections = target
        self.delayMs = delayMs
        self.backupFirst = backupFirst
        self.replaced = replaced
        self.isRefused = isRefused
    }

    enum CodingKeys: String, CodingKey {
        // Not `live_carriers`: that counts connections to whatever stands in front of a server that is down.
        case liveConnections = "healthy_carriers"
        case targetConnections = "target_carriers"
        case delayMs = "avg_rtt_ms"
        case backupFirst = "hedged_failovers"
        case replaced = "blackhole_evictions"
        case lastFailure = "last_failure"
    }

    private struct LastFailure: Decodable { let reason: String }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        liveConnections = try c.decode(Int.self, forKey: .liveConnections)
        targetConnections = try c.decode(Int.self, forKey: .targetConnections)
        delayMs = try c.decodeIfPresent(Double.self, forKey: .delayMs) ?? 0
        backupFirst = try c.decodeIfPresent(Int.self, forKey: .backupFirst) ?? 0
        replaced = try c.decodeIfPresent(Int.self, forKey: .replaced) ?? 0
        let failure = try c.decodeIfPresent(LastFailure.self, forKey: .lastFailure)
        isRefused = failure?.reason == "pass_rejected"
    }
}
