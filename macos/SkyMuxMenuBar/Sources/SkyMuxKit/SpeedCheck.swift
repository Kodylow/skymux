import Foundation

/// Compares how long a new page takes to start with and without SkyMux.
public struct SpeedCheck: Equatable, Sendable {
    public let withoutMs: Int
    public let withMs: Int

    /// Times are in milliseconds, with nil for a request that failed.
    /// Returns nil unless most requests worked both ways.
    public init?(without: [Double?], with: [Double?]) {
        guard let a = Self.median(without), let b = Self.median(with) else { return nil }
        withoutMs = Int(a.rounded())
        withMs = Int(b.rounded())
    }

    static func median(_ samples: [Double?]) -> Double? {
        let good = samples.compactMap { $0 }.sorted()
        guard !good.isEmpty, good.count * 2 > samples.count else { return nil }
        let middle = good.count / 2
        return good.count.isMultiple(of: 2) ? (good[middle - 1] + good[middle]) / 2 : good[middle]
    }

    /// Anything under 10% is within the noise of a few requests.
    public var isFaster: Bool { Double(withoutMs) >= Double(max(withMs, 1)) * 1.1 }

    public var sentence: String {
        guard isFaster else { return "SkyMux isn't helping on this \(wifi) right now." }
        let ratio = String(format: "%.1f", Double(withoutMs) / Double(max(withMs, 1)))
        return "Pages start \(ratio)× sooner with SkyMux."
    }
}
