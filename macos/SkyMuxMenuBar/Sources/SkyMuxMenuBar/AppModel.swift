import AppKit
import Network
import ServiceManagement
import SkyMuxKit

enum Page: Equatable { case welcome, main, fix, getBoost, passCode, ownServer, details, settings }

enum Notice: Equatable {
    case boostUnavailable, passEnded, waitingForPayment, boostReady, settingsRestored
    case restoreFailed, noPaymentYet
    case expressNeedsBoost, expressNotOffered, expressNeedsLink
    case onPlane(airline: String)

    var text: String {
        switch self {
        case .boostUnavailable: return "Boost is unavailable. SkyMux is still on."
        case .passEnded: return "Your pass has ended."
        case .waitingForPayment: return "Finish paying in your browser. Boost turns on by itself."
        case .noPaymentYet: return "No payment has arrived yet. Open Get Boost to finish."
        case .boostReady: return "Boost is ready."
        case .settingsRestored: return "SkyMux closed unexpectedly. Your network settings are back to normal."
        case .restoreFailed: return "Your network settings couldn't be put back."
        case .expressNeedsBoost: return "Express needs Boost. Turn it on, then open the link again."
        case .expressNotOffered: return "Your Boost server doesn't offer Express."
        case .expressNeedsLink: return "There is no web address in that text."
        case .onPlane(let airline): return "You're on \(airline) \(wifi). SkyMux can make it steadier."
        }
    }

    var tone: Tone {
        switch self {
        case .boostUnavailable, .passEnded, .noPaymentYet, .expressNeedsBoost, .expressNotOffered, .expressNeedsLink:
            return .caution
        case .restoreFailed: return .danger
        case .waitingForPayment, .boostReady, .settingsRestored, .onPlane: return .accent
        }
    }
}

enum SpeedCheckState: Equatable { case idle, needsSkyMux, checking, done(SpeedCheck), failed }

enum CheckupState: Equatable {
    /// `step` is what the check says it is doing.
    case idle, checking(step: String), failed
    /// `before` is how many seconds the test page took in the check before this one.
    case done(Checkup, before: Double?)
}

/// Carries out what `Session` decides, and holds what the screens show.
@MainActor
final class AppModel: ObservableObject {
    @Published private(set) var state: ConnectionState = .off
    @Published private(set) var session = Session()
    @Published var page: Page = .main { didSet { setupProblem = nil } }
    @Published var notice: Notice?
    @Published private(set) var speedCheck: SpeedCheckState = .idle

    @Published private(set) var checkup: CheckupState = .idle
    /// Counts checks, so that one that was stopped can't answer for the next.
    private var checkupNumber = 0
    private var lastCheckup: (page: Double, at: Date)?

    /// The server that said it offers Express pages.
    @Published private var expressServer: String?

    @Published private var hasSavedPages = false
    private var lookForSavedPages: () -> Bool = { Express.hasSavedPages() }

    @Published private(set) var boostServer: BoostServer?
    /// The server used before this one. Its secret is still in the Keychain.
    @Published private(set) var previousServer: BoostServer?
    @Published private(set) var pass: Pass?
    @Published private(set) var lastTrip: Trip?
    @Published var passCodeDraft = ""
    @Published var serverDraft = ""
    @Published var codeDraft = "" {
        didSet {
            let formatted = SixDigitCode.format(codeDraft)
            if formatted != codeDraft { codeDraft = formatted }
        }
    }
    @Published private(set) var setupProblem: String?
    @Published private(set) var isSettingUp = false

    @Published private(set) var opensAtLogin = false
    @Published private(set) var loginNeedsApproval = false
    @Published var managesNetworkSettings: Bool {
        didSet { defaults.set(managesNetworkSettings, forKey: Key.managesNetworkSettings) }
    }

    /// Without Boost, look websites up at Cloudflare. Used the next time SkyMux starts.
    @Published var fastNames: Bool {
        didSet { defaults.set(fastNames, forKey: Key.fastNames) }
    }

    /// With Boost, send sites that are closer than the server through it too. Used the next time
    /// SkyMux starts.
    @Published var alwaysRelay: Bool {
        didSet { defaults.set(alwaysRelay, forKey: Key.alwaysRelay) }
    }

    /// Whether to say so when the Mac joins plane Wi-Fi.
    @Published var offersOnFlights: Bool {
        didSet { defaults.set(offersOnFlights, forKey: Key.offersOnFlights) }
    }

    /// Whether SkyMux may compare ways of sending and tell the server which was faster. Nil until
    /// this person has chosen.
    @Published private(set) var sharesLearning: Bool?

    /// The popover or window is on screen, so numbers should be fresh.
    var isVisible = false { didSet { if isVisible, !oldValue { becameVisible() } } }

    let helper = Helper()
    private let secrets: SecretStore
    private let service: BoostService
    private let defaults: UserDefaults
    private var effects: Task<Void, Never>?
    private var ticker: Task<Void, Never>?
    private var internetCheck: Task<Void, Never>?
    private var paymentCheck: Task<Void, Never>?
    private var flightCheck: Task<Void, Never>?
    private var sharingChange: Task<Void, Never>?
    private var trip = TripMeter()
    private let network = NWPathMonitor()
    private var lastPath: String?

    private enum Key {
        static let server = "boostServer"
        static let previousServer = "previousBoostServer"
        static let pass = "pass"
        static let lastTrip = "lastTrip"
        static let offersOnFlights = "offersOnFlights"
        static let lastFlightOffer = "lastFlightOffer"
        static let hasWorked = "hasWorked"
        static let managesNetworkSettings = "managesNetworkSettings"
        static let fastNames = "fastNames"
        static let alwaysRelay = "alwaysRelay"
        static let welcomed = "welcomed"
        static let askedToShare = "askedToShare"
    }

    init(
        secrets: SecretStore = Keychain(),
        service: BoostService = BoostService(),
        defaults: UserDefaults = .standard
    ) {
        self.secrets = secrets
        self.service = service
        self.defaults = defaults
        managesNetworkSettings = defaults.object(forKey: Key.managesNetworkSettings) as? Bool ?? true
        fastNames = defaults.bool(forKey: Key.fastNames)
        alwaysRelay = defaults.bool(forKey: Key.alwaysRelay)
        offersOnFlights = defaults.object(forKey: Key.offersOnFlights) as? Bool ?? true
        boostServer = Self.decode(defaults.data(forKey: Key.server))
        previousServer = Self.decode(defaults.data(forKey: Key.previousServer))
        lastTrip = Self.decode(defaults.data(forKey: Key.lastTrip))
        pass = Self.decode(defaults.data(forKey: Key.pass))
    }

    /// Everything that touches the Mac. Kept out of `init` so tests can draw screens.
    func launch() {
        helper.onExit = { [weak self] in self?.send { $0.helperExited(now: $1) } }
        network.pathUpdateHandler = { [weak self] path in
            let available = path.status == .satisfied
            let route = path.availableInterfaces.first?.name ?? ""
            let isWiFi = path.usesInterfaceType(.wifi)
            Task { @MainActor in self?.networkChanged(available: available, route: route, isWiFi: isWiFi) }
        }
        network.start(queue: .main)
        NSWorkspace.shared.notificationCenter.addObserver(
            forName: NSWorkspace.didWakeNotification, object: nil, queue: .main
        ) { [weak self] _ in
            Task { @MainActor in
                self?.send { $0.wokeUp(now: $1); return [] }
                self?.restartInternetCheck()
            }
        }
        refreshLoginItem()
        enqueue { [helper] in
            if await helper.recover() { self.notice = .settingsRestored }
            await self.refreshSharing()
        }
        Task { await checkPayment(quietly: true) }
    }

    var isFirstLaunch: Bool { !defaults.bool(forKey: Key.welcomed) }
    func finishWelcome() {
        defaults.set(true, forKey: Key.welcomed)
        if page == .welcome { page = .main }
    }

    // MARK: Turning on and off

    func toggle() { session.isActive ? turnOff() : turnOn() }

    func turnOn() { turnOn(boost: boostServer != nil && wantsBoost) }

    private func turnOn(boost: Bool) {
        withdrawOffer()
        speedCheck = .idle
        send { $0.turnOn(boost: boost, now: $1) }
    }

    func turnOff() {
        notice = nil
        speedCheck = .idle
        send { session, _ in session.turnOff() }
    }

    /// Finishes when the Mac's own settings are back and the helper has stopped.
    func shutDown() async {
        helper.stopCheckUp()
        send { session, _ in session.turnOff() }
        await effects?.value
    }

    var isBoostOn: Bool { boostServer != nil && (session.isActive ? session.boost : wantsBoost) }

    private var wantsBoost: Bool {
        get { defaults.object(forKey: "wantsBoost") as? Bool ?? true }
        set { defaults.set(newValue, forKey: "wantsBoost") }
    }

    func setBoost(_ on: Bool) {
        guard boostServer != nil else { page = .getBoost; return }
        if on, endPassIfNeeded() { return }
        objectWillChange.send()
        wantsBoost = on
        if session.isActive { turnOn(boost: on) }
    }

    func turnOnBoost() {
        guard boostServer != nil else { page = .getBoost; return }
        if endPassIfNeeded() { return }
        wantsBoost = true
        turnOn(boost: true)
    }

    // MARK: Events in, effects out

    private func send(_ event: (inout Session, Date) -> [Session.Effect]) {
        let wasBoostUnavailable = session.boostWasUnavailable
        for effect in event(&session, Date()) { enqueue { await self.perform(effect) } }
        if session.boostWasUnavailable, !wasBoostUnavailable {
            notice = .boostUnavailable
            Task { await checkPass() }
        }
        if !session.isActive, let finished = trip.finish(now: Date()) {
            lastTrip = finished
            defaults.set(try? JSONEncoder().encode(finished), forKey: Key.lastTrip)
        }
        refreshState()
        updateTicker()
    }

    /// Effects run one at a time and in order: restore, then stop, then start.
    private func enqueue(_ work: @escaping @MainActor () async -> Void) {
        let previous = effects
        effects = Task {
            await previous?.value
            await work()
        }
    }

    private func perform(_ effect: Session.Effect) async {
        switch effect {
        case .startHelper(let boost):
            // Turned off again while this waited its turn.
            guard session.isActive, session.boost == boost else { return }
            let server = boost ? boostServer : nil
            let secret = server.flatMap { secrets.read($0.secret) }
            guard await helper.start(
                server: server?.url, secret: secret, fastNames: fastNames, alwaysRelay: alwaysRelay
            ) else {
                send { session, _ in session.helperMissing() }
                return
            }
        case .stopHelper:
            await helper.stop()
        case .useProxy:
            guard managesNetworkSettings, session.isActive else { return }
            if let problem = await helper.useProxy() {
                send { session, _ in session.proxyFailed(.fromProxyError(problem)) }
            }
        case .restoreProxy:
            if await helper.restoreProxy().error != nil { notice = .restoreFailed }
        }
    }

    /// For the button on `restoreFailed` and the one in Settings.
    func restoreNetworkSettings() {
        if session.isActive { turnOff() }
        enqueue { [helper] in
            self.notice = await helper.restoreProxy().error == nil ? nil : .restoreFailed
        }
    }

    private func refreshState() {
        let new = session.state(now: Date())
        guard new != state else { return }
        state = new
        announce(new.spoken)
        if isWorking { noteThatItWorks() }
        Task { await checkExpress() }
    }

    private func announce(_ text: String) {
        NSAccessibility.post(
            element: NSApp as Any,
            notification: .announcementRequested,
            userInfo: [
                .announcement: text,
                .priority: NSAccessibilityPriorityLevel.medium.rawValue,
            ]
        )
    }

    /// Asks the helper how it is doing, only while it runs. Off costs no battery at all.
    private func updateTicker() {
        guard session.isActive else {
            ticker?.cancel()
            ticker = nil
            internetCheck?.cancel()
            internetCheck = nil
            return
        }
        if internetCheck == nil { restartInternetCheck() }
        guard ticker == nil else { return }
        ticker = Task { [weak self] in
            while !Task.isCancelled {
                guard let self else { return }
                let report = await self.helper.status()
                guard !Task.isCancelled else { return }
                self.send { $0.helperReported(report, now: $1) }
                self.trip.helperReported(report, isWorking: self.isWorking, now: Date())
                if self.session.boost { self.endPassIfNeeded() }
                let seconds: Double = self.state.isWaiting ? 0.5 : self.isVisible ? 1.5 : 5
                try? await Task.sleep(nanoseconds: UInt64(seconds * 1e9))
            }
        }
    }

    /// Often until the internet works, for example during sign-in, and then once a minute.
    private func restartInternetCheck() {
        internetCheck?.cancel()
        internetCheck = nil
        guard session.isActive else { return }
        internetCheck = Task { [weak self] in
            while !Task.isCancelled {
                let result = await BoostService.checkInternet()
                guard !Task.isCancelled, let self else { return }
                self.send { $0.internetChecked(result, now: $1) }
                try? await Task.sleep(nanoseconds: result == .online ? 60_000_000_000 : 3_000_000_000)
            }
        }
    }

    /// macOS opens the airline's own page in place of this one.
    func openSignInPage() { NSWorkspace.shared.open(Internet.checkURL) }

    func openExtensionPage() {
        NSWorkspace.shared.open(URL(string: "https://github.com/Kodylow/skymux/blob/main/docs/read-ahead.md#install")!)
    }

    private func networkChanged(available: Bool, route: String, isWiFi: Bool) {
        // The monitor also reports changes that do not matter, such as signal strength.
        let path = "\(available) \(route)"
        guard path != lastPath else { return }
        lastPath = path
        send { $0.networkChanged(available: available, now: $1) }
        restartInternetCheck()
        flightCheck?.cancel()
        if case .onPlane = notice { withdrawOffer() }
        if available, isWiFi { lookForFlight() }
    }

    // MARK: Flights

    private var isWorking: Bool { [.on, .boost, .slow].contains(state) }

    /// Offers wait until SkyMux has worked once, so a new app doesn't start by interrupting.
    private func noteThatItWorks() {
        guard !defaults.bool(forKey: Key.hasWorked) else { return }
        defaults.set(true, forKey: Key.hasWorked)
        if offersOnFlights { FlightFinder.askToNotify() }
    }

    private func lookForFlight() {
        guard offersOnFlights, defaults.bool(forKey: Key.hasWorked), !session.isActive else { return }
        flightCheck = Task { [weak self] in
            // A network that has just been joined often can't answer yet.
            try? await Task.sleep(nanoseconds: 2_000_000_000)
            guard !Task.isCancelled, let flight = await FlightFinder.find(), !Task.isCancelled else { return }
            self?.offer(on: flight)
        }
    }

    private func withdrawOffer() {
        notice = nil
        FlightFinder.clearNotification()
    }

    /// Offers once for each flight, and only while SkyMux is off.
    func offer(on flight: Flight, now: Date = Date()) {
        let last: FlightOffer? = Self.decode(defaults.data(forKey: Key.lastFlightOffer))
        guard !session.isActive, last?.covers(flight, now: now) != true else { return }
        defaults.set(try? JSONEncoder().encode(FlightOffer(flight: flight, made: now)), forKey: Key.lastFlightOffer)
        notice = .onPlane(airline: flight.airline)
        FlightFinder.notify(title: "You're on \(flight.airline) \(wifi)")
    }

    private func becameVisible() {
        refreshLoginItem()
        Task {
            await checkPayment(quietly: true)
            await checkPass()
        }
        Task { await checkExpress() }
        hasSavedPages = lookForSavedPages()
        // It may have been changed in Terminal.
        Task { await refreshSharing() }
    }

    // MARK: Sharing what works

    /// Asked once, when Boost works, because without Boost there is nothing to compare.
    var asksToShare: Bool { state == .boost && notice == nil && sharesLearning == nil }

    func chooseSharing(_ on: Bool) {
        defaults.set(true, forKey: Key.askedToShare)
        sharesLearning = on
        sharingChange?.cancel()
        let previous = sharingChange
        sharingChange = Task { [weak self, helper] in
            await previous?.value
            guard !Task.isCancelled else { return }
            await helper.shareLearning(on)
            // A later choice is about to replace this one.
            guard !Task.isCancelled else { return }
            self?.sharingChange = nil
            // Shows what really holds, also when the choice couldn't be saved.
            await self?.refreshSharing()
        }
    }

    private func refreshSharing() async {
        let on = await helper.sharesLearning()
        // An answer from before a choice made meanwhile no longer counts.
        guard sharingChange == nil else { return }
        sharingReported(on)
    }

    /// Someone who said yes in Terminal isn't asked again.
    func sharingReported(_ on: Bool?) {
        guard let on else { return }
        sharesLearning = on || defaults.bool(forKey: Key.askedToShare) ? on : nil
    }

    // MARK: Express pages

    private var isBoosting: Bool { session.boost && (state == .boost || state == .slow) }

    var offersExpress: Bool { isBoosting && expressServer != nil && expressServer == boostServer?.url }

    /// Saved pages open without Boost and without internet, which is when people need them.
    var offersSavedPages: Bool { hasSavedPages && !offersExpress && session.isActive }

    /// Nil when the server couldn't be asked.
    @discardableResult
    private func checkExpress() async -> Bool? {
        guard isBoosting, let server = boostServer?.url else { return nil }
        if expressServer == server { return true }
        let offered = await service.offersExpress(server: server)
        if offered == true { expressServer = server }
        return offered
    }

    func openExpress() { NSWorkspace.shared.open(Express.addressBox(httpPort: helper.ports.http)) }

    /// Opens the link in selected text. If it can't, `notice` says why and this returns false.
    func openInExpress(_ text: String) async -> Bool {
        var problem: Notice?
        let link = Express.link(in: text)
        if link == nil {
            problem = .expressNeedsLink
        } else if !isBoosting, session.isActive, lookForSavedPages() {
            // The helper opens it if it is saved, and otherwise offers the full page.
        } else if !isBoosting {
            problem = .expressNeedsBoost
        } else if await checkExpress() == false {
            problem = .expressNotOffered
        }
        guard problem == nil, let link else {
            page = .main
            notice = problem
            return false
        }
        NSWorkspace.shared.open(Express.page(for: link, httpPort: helper.ports.http))
        return true
    }

    // MARK: Pass

    func buyPass() {
        guard let code = secrets.read(.pendingPass) ?? Keychain.newPassCode(),
              // Never send someone to pay for a code that would then be lost.
              secrets.write(code, to: .pendingPass)
        else {
            setupProblem = "Your Mac's Keychain is locked. Unlock it, then try again."
            return
        }
        NSWorkspace.shared.open(BoostService.checkoutURL(code: code))
        page = .main
        notice = .waitingForPayment
        paymentCheck?.cancel()
        paymentCheck = Task { [weak self] in
            for _ in 0..<120 {
                try? await Task.sleep(nanoseconds: 3_000_000_000)
                guard !Task.isCancelled, let self else { return }
                if await self.checkPayment(quietly: true) { return }
            }
            if self?.notice == .waitingForPayment { self?.notice = .noPaymentYet }
        }
    }

    /// True once there is nothing left to wait for.
    @discardableResult
    private func checkPayment(quietly: Bool) async -> Bool {
        guard let code = secrets.read(.pendingPass) else { return true }
        guard case .active(let pass) = await service.check(pass: code) else { return false }
        guard secrets.write(code, to: .pass) else { return false }
        secrets.remove(.pendingPass)
        useBoost(.skymux, pass: pass)
        return true
    }

    func submitPassCode() async {
        guard let code = PassCode.normalize(passCodeDraft) else {
            setupProblem = "A pass code starts with SKYMUX- and has letters and numbers."
            return
        }
        isSettingUp = true
        defer { isSettingUp = false }
        switch await service.check(pass: code) {
        case .active(let pass):
            guard secrets.write(code, to: .pass) else {
                setupProblem = "Your Mac's Keychain is locked. Unlock it, then try again."
                return
            }
            passCodeDraft = ""
            useBoost(.skymux, pass: pass)
        case .inactive:
            setupProblem = "This pass has ended, or hasn't been paid for yet."
        case .unreachable:
            setupProblem = "Couldn't check the code. Check the \(wifi), then try again."
        }
    }

    private func checkPass() async {
        guard boostServer?.kind == .pass, let code = secrets.read(.pass) else { return }
        switch await service.check(pass: code) {
        case .active(let pass): save(pass)
        case .inactive:
            save(Pass(expires: Date()))
            endPassIfNeeded()
        case .unreachable: break
        }
    }

    /// Carries on without Boost when the pass is over. Returns true if it was.
    @discardableResult
    private func endPassIfNeeded() -> Bool {
        guard boostServer?.kind == .pass, pass?.hasEnded(now: Date()) == true else { return false }
        if session.isActive, session.boost { turnOn(boost: false) }
        notice = .passEnded
        return true
    }

    func continueWithoutBoost() {
        notice = nil
        forgetBoost()
    }

    var passCode: String? { boostServer?.kind == .pass ? secrets.read(.pass) : nil }

    /// Offers a pass bought on this Mac again, for example after trying another server.
    func fillInSavedPassCode() {
        if passCodeDraft.isEmpty, let saved = secrets.read(.pass) { passCodeDraft = saved }
    }

    // MARK: Own server

    func connectOwnServer() async {
        guard let server = ServerAddress(serverDraft) else {
            setupProblem = "Enter your server's address, such as relay.example.com."
            return
        }
        guard SixDigitCode.isComplete(codeDraft) else {
            setupProblem = "Enter all 6 digits of the code."
            return
        }
        isSettingUp = true
        defer { isSettingUp = false }
        do {
            let (boost, key) = try await service.connect(to: server, code: codeDraft)
            guard secrets.write(key, to: .ownServer) else {
                setupProblem = "Your Mac's Keychain is locked. Unlock it, then try again."
                return
            }
            codeDraft = ""
            useBoost(boost, pass: nil)
        } catch {
            setupProblem = (error as? SetupError)?.message ?? "Something went wrong. Try again."
        }
    }

    /// Fills in the form and waits: the person still has to confirm.
    func open(_ link: SetupLink) {
        switch link {
        case .server(let host, let code):
            serverDraft = host
            codeDraft = code
            page = .ownServer
        case .pass(let code):
            passCodeDraft = code
            page = .passCode
        }
    }

    /// Lets people paste a whole skymux:// link where a code or address is expected.
    func pasteSetup() {
        let text = NSPasteboard.general.string(forType: .string) ?? ""
        if let link = SetupLink(text) {
            open(link)
        } else if page == .passCode {
            passCodeDraft = text.trimmingCharacters(in: .whitespacesAndNewlines)
        } else {
            codeDraft = text
        }
    }

    // MARK: Boost choice

    private func useBoost(_ server: BoostServer, pass: Pass?) {
        keepCurrentServer(for: server)
        boostServer = server
        defaults.set(try? JSONEncoder().encode(server), forKey: Key.server)
        save(pass)
        wantsBoost = true
        page = .main
        let wasOn = session.isActive
        if wasOn { turnOn(boost: true) }
        notice = wasOn ? nil : .boostReady
    }

    /// The Keychain has one place for a pass and one for the person's own server, so the one
    /// before this can come back when it is of the other kind.
    private func keepCurrentServer(for next: BoostServer) {
        if let current = boostServer, current.kind != next.kind {
            let hasEnded = current.kind == .pass && pass?.hasEnded(now: Date()) == true
            previousServer = hasEnded ? nil : current
        } else if previousServer?.kind == next.kind {
            previousServer = nil
        }
        defaults.set(previousServer.flatMap { try? JSONEncoder().encode($0) }, forKey: Key.previousServer)
    }

    func usePreviousServer() {
        guard let previousServer else { return }
        useBoost(previousServer, pass: nil)
        // When the pass ends isn't kept while another server is in use.
        Task { await checkPass() }
    }

    func forgetBoost() {
        let wasBoosting = session.isActive && session.boost
        if let server = boostServer, server.kind == .own { secrets.remove(.ownServer) }
        // A pass code stays in the Keychain while it is valid: it cannot be recovered.
        if pass?.hasEnded(now: Date()) == true { secrets.remove(.pass) }
        boostServer = nil
        defaults.removeObject(forKey: Key.server)
        save(nil)
        if wasBoosting { turnOn(boost: false) }
    }

    private func save(_ pass: Pass?) {
        self.pass = pass
        defaults.set(pass.flatMap { try? JSONEncoder().encode($0) }, forKey: Key.pass)
    }

    private static func decode<T: Decodable>(_ data: Data?) -> T? {
        data.flatMap { try? JSONDecoder().decode(T.self, from: $0) }
    }

    // MARK: Speed check

    func runSpeedCheck() async {
        guard speedCheck != .checking else { return }
        guard isWorking else {
            speedCheck = .needsSkyMux
            return
        }
        speedCheck = .checking
        let result = await BoostService.speedCheck(httpPort: helper.ports.http)
        // Turned off or switched while checking: the numbers would mean nothing.
        guard speedCheck == .checking else { return }
        speedCheck = result.map(SpeedCheckState.done) ?? .failed
    }

    // MARK: Finding what is slow

    func findCause() async {
        if case .checking = checkup { return }
        checkup = .checking(step: "Starting…")
        checkupNumber += 1
        let number = checkupNumber
        let secret = boostServer.flatMap { secrets.read($0.secret) }
        let server = secret == nil ? nil : boostServer?.url
        let found = await helper.checkUp(server: server, secret: secret) { [weak self] step in
            guard let self, self.checkupNumber == number else { return }
            self.checkup = .checking(step: step)
        }
        guard checkupNumber == number else { return }
        guard let found else {
            checkupNumber += 1
            checkup = .failed
            return
        }
        // An older one was probably on another network.
        let before = lastCheckup.flatMap { Date().timeIntervalSince($0.at) < 2 * 3600 ? $0.page : nil }
        // A step that is still on its way must not hide the result.
        checkupNumber += 1
        checkup = .done(found, before: before)
        if let page = found.pageWithout { lastCheckup = (page, Date()) }
    }

    func stopFindingCause() {
        checkup = .idle
        checkupNumber += 1
        helper.stopCheckUp()
    }

    /// What helped and isn't on yet.
    var offeredFix: Checkup.Fix? {
        guard case .done(let found, _) = checkup, found.isBetter, let fix = found.tried else { return nil }
        guard session.isActive else { return fix }
        switch fix {
        case .turnOnBoost: return session.boost ? nil : fix
        case .fastNames: return fastNames && !session.boost ? nil : fix
        case .turnOn: return nil
        case .turnOffBoost: return session.boost ? fix : nil
        }
    }

    func keep(_ fix: Checkup.Fix) {
        page = .main
        if fix == .turnOnBoost { return turnOnBoost() }
        if fix == .fastNames { fastNames = true }
        // With Boost the server looks websites up, so this works only without it.
        wantsBoost = false
        turnOn(boost: false)
    }

    // MARK: Open at login

    func setOpensAtLogin(_ on: Bool) {
        do {
            if on { try SMAppService.mainApp.register() } else { try SMAppService.mainApp.unregister() }
        } catch {
            NSLog("SkyMux: login item change failed: \(error.localizedDescription)")
        }
        refreshLoginItem()
    }

    func refreshLoginItem() {
        opensAtLogin = SMAppService.mainApp.status == .enabled
        loginNeedsApproval = SMAppService.mainApp.status == .requiresApproval
    }

    func openLoginItemSettings() { SMAppService.openSystemSettingsLoginItems() }

    // MARK: Report

    func saveReport() async {
        var report = await helper.problemReport() ?? Data()
        if let error = helper.lastError { report.append(Data("\n\nLast error: \(error)\n".utf8)) }
        let panel = NSSavePanel()
        panel.nameFieldStringValue = "SkyMux report.txt"
        panel.message = "The report has no pass codes or browsing history. Send it with a description of the problem."
        NSApp.activate(ignoringOtherApps: true)
        guard panel.runModal() == .OK, let url = panel.url else { return }
        try? report.write(to: url)
    }

    static var version: String {
        Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "dev"
    }
}

extension AppModel {
    /// A model stopped in one state, for drawing screens in tests.
    static func preview(
        _ state: ConnectionState, page: Page = .main, boost: BoostServer? = nil, pass: Pass? = nil,
        status: HelperStatus? = nil, secrets: SecretStore, defaults: UserDefaults
    ) -> AppModel {
        let model = AppModel(secrets: secrets, defaults: defaults)
        model.state = state
        model.page = page
        model.boostServer = boost
        model.pass = pass
        model.lookForSavedPages = { false }
        model.sharesLearning = false
        if state.isSwitchOn {
            _ = model.session.turnOn(boost: boost != nil && state == .boost, now: Date())
            if let status { _ = model.session.helperReported(status, now: Date()) }
        }
        return model
    }

    func previewBoost(_ server: BoostServer) { useBoost(server, pass: nil) }
    func previewLastTrip(_ trip: Trip) { lastTrip = trip }
    func previewSavedPages() { hasSavedPages = true }
    func previewExpress() { expressServer = boostServer?.url }
    func previewCheckup(_ result: CheckupState) { checkup = result }
    func previewSpeedCheck(_ result: SpeedCheckState) { speedCheck = result }
}
