import Foundation

/// The part of the helper's `/status` answer the app uses. Direct connections do not
/// report every counter, so missing ones count as zero instead of failing the decode.
public struct HelperStatus: Decodable, Equatable, Sendable {
    public var liveConnections: Int
    public var targetConnections: Int
    public var delayMs: Double
    public var backupFirst: Int
    public var replaced: Int

    public init(live: Int, target: Int, delayMs: Double = 0, backupFirst: Int = 0, replaced: Int = 0) {
        liveConnections = live
        targetConnections = target
        self.delayMs = delayMs
        self.backupFirst = backupFirst
        self.replaced = replaced
    }

    enum CodingKeys: String, CodingKey {
        case liveConnections = "live_carriers"
        case targetConnections = "target_carriers"
        case delayMs = "avg_rtt_ms"
        case backupFirst = "hedged_failovers"
        case replaced = "blackhole_evictions"
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        liveConnections = try c.decode(Int.self, forKey: .liveConnections)
        targetConnections = try c.decode(Int.self, forKey: .targetConnections)
        delayMs = try c.decodeIfPresent(Double.self, forKey: .delayMs) ?? 0
        backupFirst = try c.decodeIfPresent(Int.self, forKey: .backupFirst) ?? 0
        replaced = try c.decodeIfPresent(Int.self, forKey: .replaced) ?? 0
    }
}
