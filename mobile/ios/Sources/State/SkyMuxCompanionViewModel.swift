import Foundation
#if canImport(Combine)
import Combine
#endif

/// State and actions for the SkyMux iPhone app. Use it from the main queue.
///
/// Coordinates `SkyMuxCredentialStore` with `SkyMuxTunnelControlling` without exposing bearer
/// tokens in `providerConfiguration` or in anything shown on screen.
public final class SkyMuxCompanionViewModel {
    @Published public private(set) var state: SkyMuxHomeState = .off
    @Published public private(set) var mode: SkyMuxConnectionMode = .direct
    @Published public private(set) var savedConfig: SkyMuxPairingConfig?
    /// The server used before this one.
    @Published public private(set) var previousServer: SkyMuxPairingConfig?
    @Published public private(set) var edgeEnabled = false
    /// Boost also carries sites that are closer than the server.
    @Published public private(set) var alwaysRelay = false
    @Published public private(set) var engine: SkyMuxEngineStatus?
    @Published public private(set) var lastFailureDetail: String?
    /// The server in use offers Express pages.
    @Published public private(set) var offersExpress = false
    /// Pages that open without internet, newest first. Known only while SkyMux is on.
    @Published public private(set) var savedPages: [SkyMuxSavedPage] = []
    /// A file with saved pages, ready for AirDrop.
    @Published public var fileToSend: URL?
    /// What became of pages on their way to or from another device.
    @Published public private(set) var sentPagesMessage: String?
    /// `nil` until the running tunnel extension has answered.
    @Published public private(set) var packList: SkyMuxPackList?
    /// `nil` until this person has chosen.
    @Published public private(set) var sharesLearning: Bool?
    @Published private var lastTrip: SkyMuxTrip?

    /// Shown before iOS asks for VPN permission, so the system prompt is not a surprise.
    @Published public var isExplainingPermission = false

    @Published public var isConnectingServer = false
    @Published public var serverHost = ""
    @Published public var serverCode = "" {
        didSet {
            let digits = SkyMuxPairingInput.normalizeCode(serverCode)
            if digits != serverCode { serverCode = digits }
        }
    }
    @Published public private(set) var isPairing = false
    @Published public private(set) var serverMessage: String?

    @Published public private(set) var isCheckingSpeed = false
    @Published public private(set) var speedCheck: SkyMuxSpeedCheck?
    @Published public private(set) var speedCheckFailed = false

    /// `nil` where the engine isn't there to look for causes.
    public let checkup: SkyMuxCheckupModel?

    private let store: SkyMuxCredentialStore
    private let tunnelController: SkyMuxTunnelControlling
    private let pairingClient: SkyMuxPairingClaiming
    private let networkCheck: SkyMuxNetworkChecking
    private let checkExpress: (String, @escaping (Bool) -> Void) -> Void
    private let now: () -> Date
    /// Where files with pages pass between the app and the extension.
    private let sharedFolder: URL?

    // Published because the switch and status polling depend on them even when `state` stays the same.
    @Published private var tunnel: SkyMuxTunnelStatus
    @Published private var isStarting = false
    /// iOS began connecting in this attempt, so falling back to disconnected means it failed.
    private var didBeginConnecting = false
    private var restartAfterStop = false
    private var permissionDenied = false
    private var issue: SkyMuxIssue?
    private var wasHealthy = false
    private var withoutServerSince: Date?
    private var statusRequestID = 0
    private var unansweredRequests = 0
    private var network = RepeatedCheck(good: SkyMuxNetworkCondition.online, bad: .offline)
    private var pageLoads = RepeatedCheck(good: true, bad: false)
    private var expressCheckedFor: String?

    /// Status requests that may go unanswered in a row before the engine counts as stuck.
    static let silentAfterRequests = 5

    public init(
        store: SkyMuxCredentialStore,
        tunnelController: SkyMuxTunnelControlling,
        pairingClient: SkyMuxPairingClaiming = SkyMuxPairingClient(),
        networkCheck: SkyMuxNetworkChecking = SkyMuxNetworkCheck(),
        checkExpress: @escaping (String, @escaping (Bool) -> Void) -> Void = SkyMuxExpress.check,
        causeFinder: SkyMuxCauseFinding? = nil,
        now: @escaping () -> Date = Date.init,
        sharedFolder: URL? = nil
    ) {
        self.store = store
        self.tunnelController = tunnelController
        self.pairingClient = pairingClient
        self.networkCheck = networkCheck
        self.checkExpress = checkExpress
        self.checkup = causeFinder.map { SkyMuxCheckupModel(finder: $0, now: now) }
        self.now = now
        self.sharedFolder = sharedFolder
        self.tunnel = tunnelController.status
        // Whatever was sent before the app last closed has arrived by now.
        if let folder = sharedFolder {
            try? FileManager.default.removeItem(at: SkyMuxSentPages.outgoing(in: folder))
        }

        tunnelController.onStatusChange = { [weak self] status in
            self?.tunnelDidChange(to: status)
        }
        reloadSettings()
        updateState()
    }

    #if canImport(Security) && canImport(NetworkExtension)
    public static func makeDefault(
        bundle: Bundle = .main, causeFinder: SkyMuxCauseFinding? = nil
    ) -> SkyMuxCompanionViewModel {
        let appGroup = SkyMuxAppConstants.resolvedAppGroupIdentifier(bundle: bundle)
        let keychainGroup = SkyMuxAppConstants.resolvedKeychainAccessGroup(bundle: bundle)
        return SkyMuxCompanionViewModel(
            store: SkyMuxCredentialStore(
                appGroupIdentifier: appGroup,
                keychainAccessGroup: keychainGroup
            ),
            tunnelController: SkyMuxTunnelManager(
                appGroupIdentifier: appGroup,
                keychainAccessGroup: keychainGroup,
                tunnelBundleIdentifier: SkyMuxAppConstants.resolvedTunnelBundleIdentifier(bundle: bundle)
            ),
            causeFinder: causeFinder,
            sharedFolder: SkyMuxSentPages.folder(appGroup: appGroup)
        )
    }
    #endif

    // MARK: - Main switch

    /// Whether the switch sits in its on position, including while it is still connecting.
    public var isSwitchOn: Bool {
        isStarting || tunnel.isActiveOrTransitioning
    }

    public var isBoostOn: Bool {
        mode == .relay
    }

    public func loadInitialState() {
        reloadSettings()
        tunnelController.loadPreferences { [weak self] result in
            guard let self = self else { return }
            switch result {
            case .success(let status):
                self.tunnelDidChange(to: status)
            case .failure(let error):
                self.lastFailureDetail = error.localizedDescription
            }
        }
    }

    public func setOn(_ on: Bool) {
        guard on else {
            turnOff()
            return
        }
        guard !isSwitchOn else { return }
        guard tunnel != .disconnecting else {
            applySettings(startIfOff: true)
            return
        }
        // `.invalid` means no VPN configuration is saved, so iOS is about to ask.
        if tunnel == .invalid && !permissionDenied {
            isExplainingPermission = true
        } else {
            start()
        }
    }

    public func continueToPermission() {
        isExplainingPermission = false
        start()
    }

    public func perform(_ remedy: SkyMuxIssue.Remedy) {
        switch remedy {
        case .tryAgain: applySettings(startIfOff: true)
        case .turnOffBoost: setBoost(false)
        case .connectServer: isConnectingServer = true
        }
    }

    // MARK: - Boost and server

    public func setBoost(_ on: Bool) {
        guard savedConfig != nil else {
            isConnectingServer = on
            return
        }
        store.setConnectionMode(on ? .relay : .direct)
        reloadSettings()
        applySettings(startIfOff: false)
    }

    /// Fill in the server form from a link. Never connects by itself: a link on any web page could
    /// otherwise route this phone's traffic through a stranger's server.
    public func open(_ url: URL) {
        if url.isFileURL {
            receivePages(from: url)
            return
        }
        isConnectingServer = true
        guard case .link(let host, let code)? = SkyMuxPairingInput.parse(url: url) else {
            serverMessage = "That link can't be used on iPhone. Enter your server's address and a 6-digit code."
            return
        }
        fillServer(host: host, code: code)
    }

    public func pasteServerDetails(_ text: String) {
        switch SkyMuxPairingInput.parse(text) {
        case .link(let host, let code)?:
            fillServer(host: host, code: code)
        case .code(let code)?:
            serverCode = code
            serverMessage = nil
        case .bundle(let json)?:
            finishPairing(Result { try store.importPairingBundle(jsonString: json) })
        case nil:
            serverMessage = "That isn't a SkyMux link, code or setup bundle."
        }
    }

    public func connectServer() {
        guard !isPairing else { return }
        isPairing = true
        serverMessage = nil
        pairingClient.claim(host: serverHost, code: serverCode) { [weak self] result in
            guard let self = self else { return }
            self.isPairing = false
            self.finishPairing(result.flatMap { grant in
                Result {
                    try self.store.saveWsPairing(
                        relayRaw: grant.relay,
                        serverNameRaw: grant.serverName,
                        authTokenRaw: grant.authToken
                    )
                }
            })
        }
    }

    public func usePreviousServer() {
        finishPairing(Result { try store.usePreviousServer() })
    }

    public func removeServer() {
        let usedServer = isBoostOn
        do {
            try store.clearAll()
        } catch {
            lastFailureDetail = error.localizedDescription
        }
        reloadSettings()
        if usedServer {
            applySettings(startIfOff: false)
        }
    }

    public func setEdgeEnabled(_ enabled: Bool) {
        store.setEdgeEnabled(enabled)
        reloadSettings()
        if isBoostOn {
            applySettings(startIfOff: false)
        }
    }

    public func setAlwaysRelay(_ always: Bool) {
        store.setAlwaysRelay(always)
        reloadSettings()
        if isBoostOn {
            applySettings(startIfOff: false)
        }
    }

    /// Forget a typed code when the app leaves the screen.
    public func clearSensitiveInput() {
        serverCode = ""
    }

    // MARK: - Engine status

    /// Whether the engine should be asked for its status.
    public var isEngineRunning: Bool {
        tunnel == .connected
    }

    public func refreshEngineStatus() {
        guard isEngineRunning else { return }
        statusRequestID += 1
        let id = statusRequestID
        unansweredRequests += 1
        tunnelController.send(.status) { [weak self] data in
            guard let self = self, id == self.statusRequestID, self.isEngineRunning else { return }
            if let status = data.flatMap(SkyMuxEngineStatus.decode) {
                self.unansweredRequests = 0
                self.engineDidReport(status)
            }
            self.updateState()
        }
        updateState()
        checkNetworkIfDue()
        checkPageIfDue()
    }

    /// Boost proves itself through its server. Otherwise try a real request.
    private func checkNetworkIfDue() {
        guard state != .boost, network.begin(at: now()) else { return }
        networkCheck.check { [weak self] condition in
            guard let self = self else { return }
            self.network.finish(self.isEngineRunning ? condition : nil)
            self.updateState()
        }
    }

    /// While Boost's server is away the engine opens pages directly. Only a real page shows that
    /// it works.
    private func checkPageIfDue() {
        guard isServerAway, pageLoads.begin(at: now()) else { return }
        networkCheck.loadPageThroughSkyMux { [weak self] loads in
            guard let self = self else { return }
            // An answer that came after the server returned says nothing about being without it.
            self.pageLoads.finish(self.isServerAway ? loads : nil)
            self.updateState()
        }
    }

    private var isServerAway: Bool {
        isEngineRunning && isBoostOn && engine?.healthyCarriers == 0
    }

    public func checkSpeed() {
        guard !isCheckingSpeed else { return }
        isCheckingSpeed = true
        speedCheckFailed = false
        speedCheck = nil
        tunnelController.send(.speedCheck) { [weak self] data in
            guard let self = self, self.isCheckingSpeed else { return }
            self.isCheckingSpeed = false
            self.speedCheck = data.flatMap(SkyMuxSpeedCheck.decode)
            self.speedCheckFailed = self.speedCheck == nil
        }
    }

    // MARK: - Finding what is slow

    /// With a saved server, the check also tries Boost.
    public func findCause() {
        let config = savedConfig.flatMap { try? SkyMuxValidator.buildEnginePayload(config: $0) }
        checkup?.start(config: config)
    }

    /// What helped and isn't on yet. Never the faster lookup: iOS doesn't tell apps whether another
    /// one, such as a private DNS app, already looks websites up.
    public var offeredFix: SkyMuxCheckup.Fix? {
        guard case .done(let found, _, _)? = checkup?.state, found.isBetter, let fix = found.tried else { return nil }
        switch fix {
        case .fastNames: return nil
        case .turnOnBoost: return isSwitchOn && isBoostOn ? nil : fix
        case .turnOffBoost: return isSwitchOn && isBoostOn ? fix : nil
        case .turnOn: return isSwitchOn ? nil : fix
        }
    }

    public func keep(_ fix: SkyMuxCheckup.Fix) {
        store.setConnectionMode(fix == .turnOnBoost ? .relay : .direct)
        reloadSettings()
        if isSwitchOn {
            applySettings(startIfOff: true)
        } else {
            setOn(true)
        }
    }

    // MARK: - Saved pages

    /// Pages are saved in the browser, so look again whenever the app comes back on screen.
    public func loadSavedPages() {
        updateSavedPages(after: .savedPages)
    }

    public func removeSavedPage(_ page: SkyMuxSavedPage) {
        updateSavedPages(after: .removePage(page.url))
    }

    private func updateSavedPages(after message: SkyMuxProviderMessage) {
        guard isEngineRunning else { return }
        tunnelController.send(message) { [weak self] data in
            guard let self = self, self.isEngineRunning,
                  let pages = data.flatMap(SkyMuxSavedPage.decodeList) else { return }
            self.savedPages = pages
        }
    }

    // MARK: - Saved pages to and from another device

    /// Get `page`, or every page that the person saved, ready to send.
    public func sendPages(_ page: SkyMuxSavedPage? = nil) {
        guard isEngineRunning, let folder = sharedFolder else { return }
        sentPagesMessage = nil
        tunnelController.send(.sendPages(page?.url)) { [weak self] data in
            if data == Data("sent".utf8) {
                self?.fileToSend = SkyMuxSentPages.outgoing(in: folder)
            } else {
                self?.sentPagesMessage = "The pages couldn't be sent. Try again."
            }
        }
    }

    private func receivePages(from file: URL) {
        guard let folder = sharedFolder else { return }
        let isScoped = file.startAccessingSecurityScopedResource()
        defer { if isScoped { file.stopAccessingSecurityScopedResource() } }
        let incoming = SkyMuxSentPages.incoming(in: folder)
        do {
            try? FileManager.default.removeItem(at: incoming)
            try FileManager.default.copyItem(at: file, to: incoming)
        } catch {
            sentPagesMessage = "That file couldn't be read."
            return
        }
        if isEngineRunning {
            addReceivedPages()
        } else {
            sentPagesMessage = "Turn on SkyMux to add the pages from the other device."
        }
    }

    /// Add what another device sent, if anything is waiting. The extension keeps the pages, and it
    /// runs only while SkyMux is on.
    public func addReceivedPages() {
        guard isEngineRunning, let folder = sharedFolder,
              FileManager.default.fileExists(atPath: SkyMuxSentPages.incoming(in: folder).path) else { return }
        tunnelController.send(.receivePages) { [weak self] data in
            let received = data.flatMap(SkyMuxReceivedPages.decode)
            self?.sentPagesMessage = received?.summary ?? "That file holds no saved pages."
            self?.loadSavedPages()
        }
    }

    // MARK: - Packing for a flight

    /// Packing needs a server to load the pages.
    public var offersPacking: Bool {
        packList != nil && savedConfig != nil
    }

    public func loadPackList() {
        updatePackList(after: .packList)
    }

    public func changePackList(_ change: SkyMuxPackChange) {
        guard let message = change.message else { return }
        updatePackList(after: message)
        loadSavedPages()
    }

    private func updatePackList(after message: SkyMuxProviderMessage) {
        guard isEngineRunning else { return }
        tunnelController.send(message) { [weak self] data in
            guard let self = self, self.isEngineRunning,
                  let list = data.flatMap(SkyMuxPackList.decode) else { return }
            self.packList = list
        }
    }

    // MARK: - Sharing what works

    /// Asked once, when Boost works, because without Boost there is nothing to compare.
    public var asksToShare: Bool {
        state == .boost && sharesLearning == nil
    }

    public func chooseSharing(_ share: Bool) {
        store.setSharesLearning(share)
        sharesLearning = share
        passOnSharing()
    }

    /// The extension reads the choice when it starts, so tell it about one made since then.
    private func passOnSharing() {
        guard isEngineRunning, let share = sharesLearning else { return }
        tunnelController.send(.shareLearning(share)) { _ in }
    }

    /// One line about the last time SkyMux was on, while it is off.
    public var lastTripSummary: String? {
        state == .off ? lastTrip?.summary(now: now()) : nil
    }

    /// The engine's redacted report, for sharing. `nil` when SkyMux is off.
    public func loadReport(completion: @escaping (String?) -> Void) {
        tunnelController.send(.diagnostics) { data in
            completion(data.flatMap { String(data: $0, encoding: .utf8) })
        }
    }

    // MARK: - Private

    private func reloadSettings() {
        edgeEnabled = store.isEdgeEnabled()
        alwaysRelay = store.isAlwaysRelay()
        mode = store.connectionMode()
        previousServer = store.previousServer()
        lastTrip = store.lastTrip()
        sharesLearning = store.sharesLearning()
        do {
            savedConfig = try store.loadConfig()
        } catch {
            savedConfig = nil
            lastFailureDetail = error.localizedDescription
        }
    }

    private func fillServer(host: String, code: String) {
        serverHost = host
        serverCode = code
        serverMessage = nil
    }

    private func finishPairing(_ result: Result<SkyMuxPairingConfig, Error>) {
        switch result {
        case .success:
            serverCode = ""
            serverMessage = nil
            isConnectingServer = false
            reloadSettings()
            applySettings(startIfOff: true)
        case .failure(let error):
            serverMessage = error.localizedDescription
        }
    }

    /// Put changed settings to work: restart when running, or start when asked to.
    private func applySettings(startIfOff: Bool) {
        issue = nil
        if isSwitchOn || tunnel == .disconnecting {
            restartAfterStop = true
            isStarting = true
            resetEngine()
            updateState()
            stopTunnel()
        } else if startIfOff {
            start()
        } else {
            updateState()
        }
    }

    private func start() {
        issue = nil
        permissionDenied = false
        lastFailureDetail = nil
        restartAfterStop = false
        didBeginConnecting = false
        resetEngine()

        let target: SkyMuxTunnelTarget
        do {
            target = try startTarget()
        } catch {
            startDidFail(error)
            return
        }

        _ = store.takeTunnelFailure()
        isStarting = true
        updateState()
        tunnelController.connect(to: target) { [weak self] result in
            guard let self = self else { return }
            guard self.isStarting else {
                // Turned off while iOS was still preparing the tunnel.
                self.stopTunnel()
                return
            }
            if case .failure(let error) = result {
                self.startDidFail(error)
            }
        }
    }

    private func startTarget() throws -> SkyMuxTunnelTarget {
        guard mode == .relay else { return .direct }
        guard let config = try store.loadConfig() else { throw SkyMuxConfigError.missingConfiguration }
        try store.validateForTunnelStart(config)
        return .relay(config)
    }

    private func startDidFail(_ error: Error?) {
        isStarting = false
        if let error = error, SkyMuxIssue.isPermissionDenied(error) {
            permissionDenied = true
        } else {
            issue = SkyMuxIssue.startFailure(error)
        }
        lastFailureDetail = error?.localizedDescription
        updateState()
    }

    private func turnOff() {
        isStarting = false
        restartAfterStop = false
        issue = nil
        resetEngine()
        if tunnel.isActiveOrTransitioning {
            tunnel = .disconnecting
        }
        updateState()
        stopTunnel()
    }

    private func stopTunnel() {
        tunnelController.disconnect { [weak self] result in
            guard let self = self else { return }
            if case .failure(let error) = result {
                self.restartAfterStop = false
                self.startDidFail(error)
            } else if !self.tunnelController.status.isActiveOrTransitioning {
                self.tunnelDidChange(to: self.tunnelController.status)
            }
        }
    }

    private func tunnelDidChange(to status: SkyMuxTunnelStatus) {
        tunnel = status
        switch status {
        case .connected:
            if !restartAfterStop {
                isStarting = false
            }
            passOnSharing()
        case .disconnected, .invalid:
            resetEngine()
            savedPages = []
            packList = nil
            lastTrip = store.lastTrip()
            if restartAfterStop {
                start()
                return
            }
            if isStarting && didBeginConnecting {
                startDidFail(store.takeTunnelFailure())
                return
            }
        case .connecting:
            didBeginConnecting = true
        case .reasserting, .disconnecting:
            break
        }
        updateState()
    }

    private func engineDidReport(_ status: SkyMuxEngineStatus) {
        engine = status
        if status.healthyCarriers > 0 {
            wasHealthy = true
            withoutServerSince = nil
            pageLoads.reset()
        } else if withoutServerSince == nil {
            withoutServerSince = now()
        }
    }

    private func resetEngine() {
        statusRequestID += 1
        unansweredRequests = 0
        engine = nil
        wasHealthy = false
        withoutServerSince = nil
        network.reset()
        pageLoads.reset()
        expressCheckedFor = nil
        offersExpress = false
        isCheckingSpeed = false
        speedCheck = nil
        speedCheckFailed = false
    }

    private func updateState() {
        let next = SkyMuxHomeInputs(
            tunnel: tunnel,
            mode: mode,
            isStarting: isStarting,
            permissionDenied: permissionDenied,
            issue: issue,
            engine: engine,
            engineIsSilent: unansweredRequests > Self.silentAfterRequests,
            network: network.answer,
            pageLoads: pageLoads.answer,
            wasHealthy: wasHealthy,
            secondsWithoutServer: withoutServerSince.map { now().timeIntervalSince($0) } ?? 0
        ).state
        if next != state {
            state = next
        }
        checkExpressOnce()
    }

    /// Ask each time Boost comes up, because the server's operator can change the setting.
    private func checkExpressOnce() {
        guard state == .boost, let relay = savedConfig?.relay, expressCheckedFor != relay else { return }
        expressCheckedFor = relay
        checkExpress(relay) { [weak self] offered in
            guard let self = self, self.expressCheckedFor == relay else { return }
            self.offersExpress = offered
        }
    }
}

/// A request repeated often while it fails and rarely once it works.
private struct RepeatedCheck<Answer: Equatable> {
    let good: Answer
    let bad: Answer
    /// `nil` until the first request is done.
    private(set) var answer: Answer?
    private var isRunning = false
    private var failures = 0
    private var lastStart: Date?

    init(good: Answer, bad: Answer) {
        self.good = good
        self.bad = bad
    }

    /// Whether to send a request now. Follow with `finish`.
    mutating func begin(at now: Date) -> Bool {
        let interval: TimeInterval = answer == good ? 30 : 5
        if isRunning { return false }
        if let last = lastStart, now.timeIntervalSince(last) < interval { return false }
        lastStart = now
        isRunning = true
        return true
    }

    /// Pass `nil` for an answer that no longer counts.
    mutating func finish(_ new: Answer?) {
        isRunning = false
        guard let new = new else { return }
        failures = new == bad ? failures + 1 : 0
        // One lost request is normal on satellite Wi-Fi.
        if new != bad || answer != good || failures > 1 {
            answer = new
        } else {
            lastStart = nil
        }
    }

    /// Forget the answers. A request on its way still has to finish.
    mutating func reset() {
        answer = nil
        failures = 0
        lastStart = nil
    }
}

#if canImport(Combine)
extension SkyMuxCompanionViewModel: ObservableObject {}
#endif
