import Foundation

/// What SkyMux did the last time it was on. Kept on the Mac and never sent anywhere.
public struct Trip: Codable, Equatable, Sendable {
    public let minutes: Int
    public let stuckReplaced: Int
    public let ended: Date

    static let shownFor: TimeInterval = 24 * 3600

    public init(minutes: Int, stuckReplaced: Int, ended: Date) {
        self.minutes = minutes
        self.stuckReplaced = stuckReplaced
        self.ended = ended
    }

    /// One line for the main screen, or nil once the trip is a day old.
    public func summary(now: Date) -> String? {
        guard now.timeIntervalSince(ended) < Self.shownFor else { return nil }
        let time = [(minutes / 60, "hr"), (minutes % 60, "min")]
            .filter { $0.0 > 0 }.map { "\($0.0) \($0.1)" }.joined(separator: " ")
        guard stuckReplaced > 0 else { return "Last time on: \(time)" }
        let connections = stuckReplaced == 1 ? "connection" : "connections"
        return "Last time on: \(time) · \(stuckReplaced) stuck \(connections) replaced"
    }
}

/// Adds up one trip. The helper counts from zero again each time it starts, such as when Boost
/// is switched on or off.
public struct TripMeter: Equatable, Sendable {
    /// Anything shorter is someone trying the switch.
    static let shortest = 10

    private var started: Date?
    private var fromEarlierHelpers = 0
    private var fromThisHelper = 0

    public init() {}

    /// The trip begins with the first report that shows a working connection.
    public mutating func helperReported(_ status: HelperStatus?, isWorking: Bool, now: Date) {
        if started == nil, isWorking { started = now }
        guard started != nil, let status else { return }
        if status.replaced < fromThisHelper { fromEarlierHelpers += fromThisHelper }
        fromThisHelper = status.replaced
    }

    /// The finished trip, or nil when it was too short to say anything about.
    public mutating func finish(now: Date) -> Trip? {
        defer { self = TripMeter() }
        guard let started else { return nil }
        let minutes = Int(now.timeIntervalSince(started) / 60)
        guard minutes >= Self.shortest else { return nil }
        return Trip(minutes: minutes, stuckReplaced: fromEarlierHelpers + fromThisHelper, ended: now)
    }
}
