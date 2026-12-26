import Foundation

/// Decides what the app does next. It holds no timers, processes or network calls:
/// events go in, effects come out, and the clock is always passed in.
public struct Session: Equatable, Sendable {
    public enum Effect: Equatable, Sendable {
        case startHelper(boost: Bool)
        case stopHelper
        /// Send the Mac's traffic through SkyMux.
        case useProxy
        /// Put the Mac's own network settings back.
        case restoreProxy
    }

    enum Phase: Equatable, Sendable {
        case off
        case connecting(since: Date, again: Bool)
        case running
        case failed(Failure)
    }

    public static let connectTimeout: TimeInterval = 30
    /// Short drops stay invisible for this long.
    public static let reconnectingDelay: TimeInterval = 2
    /// With no working connection for this long, the Mac goes back to plain Wi-Fi.
    public static let giveBackDelay: TimeInterval = 15
    /// More crashes than this in quick succession mean restarting will not help.
    static let maxRestarts = 3
    static let restartWindow: TimeInterval = 120
    static let stallWindow: TimeInterval = 120

    var phase: Phase = .off
    public private(set) var boost = false
    public private(set) var status: HelperStatus?
    /// Set when Boost could not connect and SkyMux carried on without it.
    public private(set) var boostWasUnavailable = false
    var hasNetwork = true
    var usingProxy = false
    var internet: Internet?
    var failedChecks = 0
    var lastWorked = Date.distantPast
    var restarts = 0
    var lastRestart = Date.distantPast
    var isSlow = false
    var stalls: [Stall] = []

    struct Stall: Equatable, Sendable {
        var at: Date
        var total: Int
    }

    public init() {}

    public var isActive: Bool {
        switch phase {
        case .off, .failed: return false
        case .connecting, .running: return true
        }
    }

    public func state(now: Date) -> ConnectionState {
        switch phase {
        case .off: return .off
        case .failed(let failure): return .failed(failure)
        case _ where !hasNetwork: return .noInternet
        case _ where internet == .signInNeeded: return .signIn
        case _ where internet == .offline && !isOnline: return .noInternet
        case .connecting(_, let again): return again ? .reconnecting : .connecting
        case .running:
            // The helper runs without internet too, so it alone is no reason to say On.
            if !isOnline { return .connecting }
            if boost, !usingProxy, status?.liveConnections == 0 { return .boostAway }
            if now.timeIntervalSince(lastWorked) > Self.reconnectingDelay { return .reconnecting }
            if boost { return .boost }
            return isSlow ? .slow : .on
        }
    }

    // MARK: What the person does

    public mutating func turnOn(boost: Bool, now: Date) -> [Effect] {
        let wasActive = isActive
        let network = hasNetwork, checked = internet
        self = Session()
        hasNetwork = network
        if wasActive { internet = checked }
        self.boost = boost
        phase = .connecting(since: now, again: false)
        return (wasActive ? [.restoreProxy, .stopHelper] : []) + [.startHelper(boost: boost)]
    }

    public mutating func turnOff() -> [Effect] {
        let network = hasNetwork
        self = Session()
        hasNetwork = network
        return [.restoreProxy, .stopHelper]
    }

    // MARK: What happens to the connection

    /// The helper answered, or `nil` when it did not.
    public mutating func helperReported(_ report: HelperStatus?, now: Date) -> [Effect] {
        guard isActive else { return [] }
        if let report { status = report }

        if let report, report.liveConnections > 0 {
            lastWorked = now
            noteStalls(report, now: now)
            if case .connecting = phase { phase = .running }
            return useProxyIfReady()
        }

        if boost, report?.isRefused == true { return giveUp(now: now) }

        switch phase {
        case .connecting(let since, _)
            where hasNetwork && !isBlocked && now.timeIntervalSince(since) >= Self.connectTimeout:
            return giveUp(now: now)
        case .running
            where usingProxy && now.timeIntervalSince(lastWorked) >= Self.giveBackDelay:
            usingProxy = false
            return [.restoreProxy]
        default:
            return []
        }
    }

    /// The helper stopped without being asked to.
    public mutating func helperExited(now: Date) -> [Effect] {
        guard isActive else { return [] }
        usingProxy = false
        let everWorked = lastWorked != .distantPast
        if now.timeIntervalSince(lastRestart) > Self.restartWindow { restarts = 0 }
        guard everWorked, restarts < Self.maxRestarts else { return giveUp(now: now) }
        restarts += 1
        lastRestart = now
        phase = .connecting(since: now, again: true)
        return [.restoreProxy, .startHelper(boost: boost)]
    }

    public mutating func helperMissing() -> [Effect] {
        phase = .failed(.helperMissing)
        return [.restoreProxy]
    }

    public mutating func proxyFailed(_ failure: Failure) -> [Effect] {
        guard isActive else { return [] }
        phase = .failed(failure)
        usingProxy = false
        return [.restoreProxy, .stopHelper]
    }

    public mutating func networkChanged(available: Bool, now: Date) -> [Effect] {
        let returned = available && !hasNetwork
        hasNetwork = available
        // Another network may want its own sign-in.
        if returned { internet = nil }
        if returned { restartClocks(now: now) }
        // The Mac may have moved from Wi-Fi to a cable, which has its own proxy settings.
        return available && usingProxy ? [.useProxy] : []
    }

    /// Time asleep must not count as time without a connection.
    public mutating func wokeUp(now: Date) { restartClocks(now: now) }

    /// A real page was requested over the Wi-Fi itself, not through SkyMux.
    public mutating func internetChecked(_ result: Internet, now: Date) -> [Effect] {
        guard isActive else { return [] }
        failedChecks = result == .offline ? failedChecks + 1 : 0
        // One lost request is normal on satellite Wi-Fi.
        if result == .offline, internet == .online, failedChecks < 2 { return [] }
        let wasBlocked = isBlocked
        internet = result
        if isBlocked {
            guard usingProxy else { return [] }
            // The sign-in page only opens on plain Wi-Fi.
            usingProxy = false
            return [.restoreProxy]
        }
        if wasBlocked { restartClocks(now: now) }
        return useProxyIfReady()
    }

    // MARK: Private

    /// Boost has its own proof: a live connection to the server.
    private var isOnline: Bool {
        internet == .online || (boost && internet != .signInNeeded && (status?.liveConnections ?? 0) > 0)
    }

    private var isBlocked: Bool {
        internet == .signInNeeded || (internet == .offline && !isOnline)
    }

    private mutating func useProxyIfReady() -> [Effect] {
        guard phase == .running, isOnline, !usingProxy, (status?.liveConnections ?? 0) > 0 else { return [] }
        usingProxy = true
        return [.useProxy]
    }

    private mutating func restartClocks(now: Date) {
        if case .connecting(_, let again) = phase { phase = .connecting(since: now, again: again) }
        if case .running = phase { lastWorked = now }
    }

    private mutating func giveUp(now: Date) -> [Effect] {
        usingProxy = false
        guard boost else {
            phase = .failed(.noConnection)
            return [.restoreProxy, .stopHelper]
        }
        // Losing Boost should not cost the person SkyMux itself.
        boost = false
        boostWasUnavailable = true
        restarts = 0
        lastWorked = .distantPast
        status = nil
        phase = .connecting(since: now, again: true)
        return [.restoreProxy, .stopHelper, .startHelper(boost: false)]
    }

    private mutating func noteStalls(_ report: HelperStatus, now: Date) {
        // A backup connection answering first is normal, so only stuck ones count.
        let total = report.replaced
        if let last = stalls.last, total < last.total { stalls = [] }
        stalls.append(Stall(at: now, total: total))
        // Keep one sample older than the window as the baseline.
        while stalls.count > 2, now.timeIntervalSince(stalls[1].at) >= Self.stallWindow {
            stalls.removeFirst()
        }
        let recent = total - (stalls.first?.total ?? total)
        // Different limits for entering and leaving, so the message does not flicker.
        isSlow = report.delayMs >= (isSlow ? 300 : 350) || recent >= 3
    }
}
