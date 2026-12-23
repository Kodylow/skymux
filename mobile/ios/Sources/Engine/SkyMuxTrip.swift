import Foundation

/// What SkyMux did the last time it was on. Kept on this iPhone and never sent anywhere.
public struct SkyMuxTrip: Codable, Equatable {
    public let minutes: Int
    public let stuckReplaced: Int
    public let ended: Date

    /// Anything shorter is someone trying the switch.
    static let shortest = 10
    static let shownFor: TimeInterval = 24 * 3600

    public init(minutes: Int, stuckReplaced: Int, ended: Date) {
        self.minutes = minutes
        self.stuckReplaced = stuckReplaced
        self.ended = ended
    }

    /// `nil` for a trip too short to say anything about. `status` is the engine's last status report.
    public init?(started: Date, ended: Date, status: String?) {
        let minutes = Int(ended.timeIntervalSince(started) / 60)
        guard minutes >= Self.shortest else { return nil }
        let report = status.flatMap { try? JSONSerialization.jsonObject(with: Data($0.utf8)) } as? [String: Any]
        self.init(
            minutes: minutes,
            stuckReplaced: (report?["blackhole_evictions"] as? NSNumber)?.intValue ?? 0,
            ended: ended
        )
    }

    /// One line for the main screen, or `nil` once the trip is a day old.
    public func summary(now: Date) -> String? {
        guard now.timeIntervalSince(ended) < Self.shownFor else { return nil }
        let time = [(minutes / 60, "hr"), (minutes % 60, "min")]
            .filter { $0.0 > 0 }.map { "\($0.0) \($0.1)" }.joined(separator: " ")
        guard stuckReplaced > 0 else { return "Last time on: \(time)" }
        let connections = stuckReplaced == 1 ? "connection" : "connections"
        return "Last time on: \(time) · \(stuckReplaced) stuck \(connections) replaced"
    }
}
