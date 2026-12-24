import Foundation
#if canImport(Combine)
import Combine
#endif

/// What `skymux_fix` found: which part slows the internet down, and what SkyMux can do.
public struct SkyMuxCheckup: Decodable, Equatable {
    /// Something to blame, in the engine's words.
    public struct Part: Decodable, Equatable {
        public let title: String
        public let explanation: String
        /// What only the person can do.
        public let you: String
    }

    public enum Fix: String, Decodable {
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

    /// `nil` when the check failed or was stopped.
    public static func decode(_ data: Data) -> SkyMuxCheckup? {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        // The engine writes a plain hyphen, which would let the word break in two.
        let text = String(decoding: data, as: UTF8.self).replacingOccurrences(of: "Wi-Fi", with: "Wi‑Fi")
        return try? decoder.decode(SkyMuxCheckup.self, from: Data(text.utf8))
    }

    /// `nil` when the findings say it all.
    public var summary: String? {
        if !isComplete { return "This Wi‑Fi blocks part of the check, so there may be causes it can't see." }
        return findings.isEmpty ? "Your connection is fine. Nothing here slows websites down." : nil
    }

    /// Whether what was tried helped.
    public var verdict: String? {
        guard let without = pageWithout else { return nil }
        guard let with = pageWith else { return "The test page opens in \(Self.seconds(without))." }
        guard isBetter else { return "SkyMux isn't helping on this Wi‑Fi right now." }
        let helper = tried == .fastNames ? "a faster lookup" : "SkyMux"
        return String(format: "Pages start %.1f× sooner with ", without / max(with, 0.01)) + helper + "."
    }

    public static func seconds(_ value: Double) -> String {
        String(format: "%.1f s", value)
    }
}

public struct SkyMuxCheckupAnswer: Equatable {
    /// JSON for `SkyMuxCheckup`.
    public var json: Data?
    /// iOS doesn't let SkyMux talk to the router, so the check can't tell the Wi‑Fi from the line behind it.
    public var isRouterHidden = false

    public init(json: Data?, isRouterHidden: Bool = false) {
        self.json = json
        self.isRouterHidden = isRouterHidden
    }
}

/// Runs the engine's check on the main queue's behalf. Both closures are called on the main queue.
public protocol SkyMuxCauseFinding: AnyObject {
    /// `config` is for `skymux_start` with the saved server, to try Boost. `onStep` gets 1 to 5, as
    /// in skymux.h.
    func find(
        config: [String: Any]?,
        onStep: @escaping (Int) -> Void,
        completion: @escaping (SkyMuxCheckupAnswer) -> Void
    )
    /// The completion still follows.
    func stop()
}

/// The state behind "Fix slow internet". Use it from the main queue.
public final class SkyMuxCheckupModel {
    public enum State: Equatable {
        case idle
        /// Stopped because the app left the screen, where iOS would freeze the check.
        case left
        case checking(step: String)
        case failed
        /// `before` is how many seconds the test page took in the check before this one.
        case done(SkyMuxCheckup, before: Double?, isRouterHidden: Bool)
    }

    @Published public private(set) var state: State = .idle

    private let finder: SkyMuxCauseFinding
    private let now: () -> Date
    /// Counts checks, so that one that was stopped can't answer for the next.
    private var number = 0
    private var last: (page: Double, at: Date)?

    init(finder: SkyMuxCauseFinding, now: @escaping () -> Date) {
        self.finder = finder
        self.now = now
    }

    func start(config: [String: Any]?) {
        if case .checking = state { return }
        number += 1
        let current = number
        state = .checking(step: Self.label(1))
        finder.find(config: config, onStep: { [weak self] step in
            guard let self = self, self.number == current else { return }
            self.state = .checking(step: Self.label(step))
        }, completion: { [weak self] answer in
            guard let self = self, self.number == current else { return }
            self.finish(answer)
        })
    }

    public func stop() {
        end(as: .idle)
    }

    public func leaveScreen() {
        end(as: .left)
    }

    private func end(as next: State) {
        guard case .checking = state else { return }
        number += 1
        state = next
        finder.stop()
    }

    private func finish(_ answer: SkyMuxCheckupAnswer) {
        // A step that is still on its way must not hide the result.
        number += 1
        guard let found = answer.json.flatMap(SkyMuxCheckup.decode) else {
            state = .failed
            return
        }
        // An older one was probably on another network.
        let before = last.flatMap { now().timeIntervalSince($0.at) < 2 * 3600 ? $0.page : nil }
        state = .done(found, before: before, isRouterHidden: answer.isRouterHidden)
        if let page = found.pageWithout { last = (page, now()) }
    }

    private static func label(_ step: Int) -> String {
        switch step {
        case ..<3: return "Timing the Wi‑Fi and the internet…"
        case 3: return "Timing downloads…"
        case 4: return "Timing uploads…"
        default: return "Trying a fix…"
        }
    }
}

#if canImport(Combine)
extension SkyMuxCheckupModel: ObservableObject {}
#endif
