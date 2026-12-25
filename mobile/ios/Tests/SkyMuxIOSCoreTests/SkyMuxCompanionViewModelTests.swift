import Foundation
import XCTest
@testable import SkyMuxIOSCore

private final class FakeTokenStore: SkyMuxTokenStore {
    var token: String?
    func saveAuthToken(_ token: String) throws { self.token = token }
    func loadAuthToken() throws -> String? { token }
    func deleteAuthToken() throws { token = nil }
}

/// Moves through tunnel states only when a test says so, as iOS does.
private final class FakeTunnel: SkyMuxTunnelControlling {
    let appGroupIdentifier = "group.test"
    let keychainAccessGroup: String? = nil
    var status: SkyMuxTunnelStatus = .invalid
    var onStatusChange: ((SkyMuxTunnelStatus) -> Void)?
    var targets: [SkyMuxTunnelTarget] = []
    var connectError: Error?
    var answers: [SkyMuxProviderMessage: Data] = [:]
    var sent: [SkyMuxProviderMessage] = []

    func move(to status: SkyMuxTunnelStatus) {
        self.status = status
        onStatusChange?(status)
    }

    func loadPreferences(completion: @escaping (Result<SkyMuxTunnelStatus, Error>) -> Void) {
        completion(.success(status))
    }

    func connect(to target: SkyMuxTunnelTarget, completion: @escaping (Result<Void, Error>) -> Void) {
        targets.append(target)
        if let error = connectError {
            completion(.failure(error))
            return
        }
        move(to: .connecting)
        completion(.success(()))
    }

    func disconnect(completion: @escaping (Result<Void, Error>) -> Void) {
        if status.isActiveOrTransitioning { move(to: .disconnecting) }
        completion(.success(()))
    }

    func send(_ message: SkyMuxProviderMessage, completion: @escaping (Data?) -> Void) {
        sent.append(message)
        completion(answers[message])
    }
}

private final class FakePairing: SkyMuxPairingClaiming {
    var result: Result<SkyMuxPairingGrant, Error> = .failure(SkyMuxPairingError.codeRefused(.used))
    var claims: [String] = []

    func claim(host: String, code: String, completion: @escaping (Result<SkyMuxPairingGrant, Error>) -> Void) {
        claims.append("\(host) \(code)")
        completion(result)
    }
}

private final class FakeNetwork: SkyMuxNetworkChecking {
    var condition = SkyMuxNetworkCondition.online
    var pageLoads = false
    var checks = 0

    func check(completion: @escaping (SkyMuxNetworkCondition) -> Void) {
        checks += 1
        completion(condition)
    }

    func loadPageThroughSkyMux(completion: @escaping (Bool) -> Void) {
        completion(pageLoads)
    }
}

/// Holds each check open until a test ends it.
private final class FakeCauseFinder: SkyMuxCauseFinding {
    var configs: [[String: Any]?] = []
    var step: ((Int) -> Void)?
    var finish: ((SkyMuxCheckupAnswer) -> Void)?
    var stops = 0

    func find(
        config: [String: Any]?,
        onStep: @escaping (Int) -> Void,
        completion: @escaping (SkyMuxCheckupAnswer) -> Void
    ) {
        configs.append(config)
        step = onStep
        finish = completion
    }

    func stop() { stops += 1 }

    func find(tried: String, better: Bool = true, page: Double = 4.2) {
        finish?(SkyMuxCheckupAnswer(json: Data("""
        {"findings":[{"cause":"wifi","page_seconds":2.5,"title":"Your Wi-Fi","explanation":"It is slow.",
        "you":"Move closer."}],"is_complete":true,"download_mbps":null,"upload_mbps":4.8,"wifi_ms":3.2,
        "internet_ms":24.0,"busy_ms":null,"tried":"\(tried)","boost_may_help":false,
        "page_without":\(page),"page_with":1.4,"is_better":\(better)}
        """.utf8)))
    }
}

final class SkyMuxCompanionViewModelTests: XCTestCase {
    private let finder = FakeCauseFinder()
    private var suiteName = ""
    private var pkiURL: URL!
    private var store: SkyMuxCredentialStore!
    private var tunnel: FakeTunnel!
    private var pairing: FakePairing!
    private var network: FakeNetwork!
    private var expressChecks: [String] = []
    private var clock = Date(timeIntervalSince1970: 0)
    private var model: SkyMuxCompanionViewModel!

    override func setUp() {
        super.setUp()
        suiteName = "dev.skymux.ios.model.\(UUID().uuidString)"
        pkiURL = FileManager.default.temporaryDirectory.appendingPathComponent(suiteName, isDirectory: true)
        store = SkyMuxCredentialStore(
            defaults: UserDefaults(suiteName: suiteName)!,
            tokenStore: FakeTokenStore(),
            previousTokenStore: FakeTokenStore(),
            pkiDirURL: pkiURL
        )
        tunnel = FakeTunnel()
        pairing = FakePairing()
        network = FakeNetwork()
        makeModel()
    }

    override func tearDown() {
        UserDefaults(suiteName: suiteName)?.removePersistentDomain(forName: suiteName)
        try? FileManager.default.removeItem(at: pkiURL)
        super.tearDown()
    }

    private func makeModel() {
        model = SkyMuxCompanionViewModel(
            store: store,
            tunnelController: tunnel,
            pairingClient: pairing,
            networkCheck: network,
            checkExpress: { [unowned self] relay, completion in
                self.expressChecks.append(relay)
                completion(true)
            },
            causeFinder: finder,
            now: { [unowned self] in self.clock }
        )
        model.loadInitialState()
    }

    private func saveServer() throws {
        try store.saveWsPairing(
            relayRaw: "wss://relay.example.com/mux",
            serverNameRaw: "relay.example.com",
            authTokenRaw: "token"
        )
        makeModel()
    }

    private var foundCause: SkyMuxCheckup? {
        guard case .done(let found, _, _)? = model.checkup?.state else { return nil }
        return found
    }

    func testACheckNamesTheCauseAndOffersWhatHelped() throws {
        try saveServer()
        model.setBoost(false)
        model.findCause()
        XCTAssertEqual(finder.configs.last??["relay"] as? String, "wss://relay.example.com/mux")
        finder.step?(3)
        XCTAssertEqual(model.checkup?.state, .checking(step: "Timing downloads…"))

        finder.find(tried: "turn_on_boost")
        XCTAssertEqual(foundCause?.findings.first?.title, "Your Wi‑Fi")
        XCTAssertEqual(foundCause?.verdict, "Pages start 3.0× sooner with SkyMux.")
        XCTAssertEqual(model.offeredFix, .turnOnBoost)

        tunnel.status = .disconnected
        model.loadInitialState()
        model.keep(.turnOnBoost)
        XCTAssertTrue(model.isBoostOn)
        XCTAssertTrue(model.isSwitchOn)
        XCTAssertNil(model.offeredFix)
    }

    func testAFasterLookupIsLeftToThePerson() {
        makeModel()
        model.findCause()
        XCTAssertEqual(finder.configs.count, 1)
        XCTAssertNil(finder.configs[0])
        finder.find(tried: "fast_names")
        XCTAssertNil(model.offeredFix)
        XCTAssertEqual(foundCause?.verdict, "Pages start 3.0× sooner with a faster lookup.")
    }

    func testNothingIsOfferedWhenItDidNotHelp() {
        makeModel()
        model.findCause()
        finder.find(tried: "turn_on", better: false)
        XCTAssertNil(model.offeredFix)
        XCTAssertEqual(foundCause?.verdict, "SkyMux isn't helping on this Wi‑Fi right now.")
    }

    func testAStoppedCheckCannotAnswerForTheNext() {
        makeModel()
        model.findCause()
        let late = finder.finish
        model.checkup?.leaveScreen()
        XCTAssertEqual(finder.stops, 1)
        XCTAssertEqual(model.checkup?.state, .left)

        model.findCause()
        late?(SkyMuxCheckupAnswer(json: nil))
        XCTAssertEqual(model.checkup?.state, .checking(step: "Timing the Wi‑Fi and the internet…"))
        finder.finish?(SkyMuxCheckupAnswer(json: nil))
        XCTAssertEqual(model.checkup?.state, .failed)
        model.checkup?.stop()
        XCTAssertEqual(finder.stops, 1)
    }

    func testTheNextCheckShowsTheOneBeforeUntilItIsOld() {
        makeModel()
        func check(page: Double) -> Double? {
            model.findCause()
            finder.find(tried: "turn_on", page: page)
            guard case .done(_, let before, _)? = model.checkup?.state else { return nil }
            return before
        }
        XCTAssertNil(check(page: 5))
        XCTAssertEqual(check(page: 2), 5)
        clock += 3 * 3600
        XCTAssertNil(check(page: 3))
    }

    func testSwitchesBackToTheEarlierServerAndForgetsBothOnRemoval() throws {
        try saveServer()
        XCTAssertNil(model.previousServer)
        try store.saveWsPairing(
            relayRaw: "wss://home.example.com/mux", serverNameRaw: "home.example.com", authTokenRaw: "home"
        )
        makeModel()
        XCTAssertEqual(model.previousServer?.hostLabel, "relay.example.com")

        model.usePreviousServer()
        XCTAssertEqual(model.savedConfig?.hostLabel, "relay.example.com")
        XCTAssertEqual(model.savedConfig?.authToken, "token")
        XCTAssertEqual(model.previousServer?.authToken, "home")

        model.removeServer()
        XCTAssertNil(model.savedConfig)
        XCTAssertNil(model.previousServer)
    }

    func testANewCodeForTheSameServerKeepsTheEarlierOne() throws {
        try saveServer()
        for token in ["first", "second"] {
            try store.saveWsPairing(
                relayRaw: "wss://home.example.com/mux", serverNameRaw: "home.example.com", authTokenRaw: token
            )
        }
        XCTAssertEqual(store.previousServer()?.authToken, "token")
    }

    func testListsAndRemovesSavedPagesOnlyWhileOn() {
        let page = #"{"url":"https://www.example.com/a?b=1","title":"A","kind":"picked","saved_at":1766400000,"is_unchecked":false,"bytes":9}"#
        tunnel.answers[.savedPages] = Data("[\(page)]".utf8)
        tunnel.answers[.removePage("https://www.example.com/a?b=1")] = Data("[]".utf8)
        model.loadSavedPages()
        XCTAssertEqual(model.savedPages, [])

        tunnel.move(to: .connected)
        model.loadSavedPages()
        XCTAssertEqual(model.savedPages.map(\.site), ["example.com"])
        model.removeSavedPage(model.savedPages[0])
        XCTAssertEqual(model.savedPages, [])

        model.loadSavedPages()
        tunnel.move(to: .disconnected)
        XCTAssertEqual(model.savedPages, [])
    }

    func testPagesFromAnotherDeviceWaitUntilOn() throws {
        let folder = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: folder) }
        let model = SkyMuxCompanionViewModel(
            store: store, tunnelController: tunnel, checkExpress: { _, _ in }, sharedFolder: folder
        )
        tunnel.answers[.receivePages] = Data(#"{"added":2,"had":1,"left_out":0}"#.utf8)
        tunnel.answers[.sendPages(nil)] = Data("sent".utf8)
        let file = folder.appendingPathComponent("from AirDrop.skymuxpages")
        try Data("pages".utf8).write(to: file)

        model.open(file)
        XCTAssertFalse(model.isConnectingServer, "a file is not a pairing link")
        XCTAssertEqual(model.sentPagesMessage, "Turn on SkyMux to add the pages from the other device.")
        XCTAssertEqual(try Data(contentsOf: SkyMuxSentPages.incoming(in: folder)), Data("pages".utf8))

        tunnel.move(to: .connected)
        model.addReceivedPages()
        XCTAssertEqual(model.sentPagesMessage, "2 pages added. You had 1 already.")
        model.sendPages()
        XCTAssertEqual(model.fileToSend, SkyMuxSentPages.outgoing(in: folder))
        tunnel.answers[.sendPages(nil)] = nil
        model.sendPages()
        XCTAssertEqual(model.sentPagesMessage, "The pages couldn't be sent. Try again.")
    }

    func testPacksOnlyWithAServerAndWhileOn() throws {
        let list = { (isOn: Bool) in
            Data(#"""
            {"is_on":\#(isOn),"links":false,"sites":false,"mobile_data":false,"packed_at":0,"problem":null,
             "later":[{"url":"https://a.b/","problem":"Gone","tries":1}],"bytes":9,"packed":0}
            """#.utf8)
        }
        tunnel.answers[.packList] = list(false)
        let on = #"{"choices":{"is_on":true,"links":false,"mobile_data":false,"sites":false}}"#
        tunnel.answers[.changePackList(on)] = list(true)
        tunnel.answers[.changePackList(#""remove_packed""#)] = list(false)
        let later = try JSONSerialization.data(withJSONObject: ["forget_later": "https://a.b/"], options: .sortedKeys)
        tunnel.answers[.changePackList(String(decoding: later, as: UTF8.self))] = list(true)

        tunnel.move(to: .connected)
        model.loadPackList()
        XCTAssertFalse(model.offersPacking, "there is no server to load the pages")
        try saveServer()
        tunnel.move(to: .connected)
        XCTAssertFalse(model.offersPacking)
        model.loadPackList()
        XCTAssertTrue(model.offersPacking)
        XCTAssertNil(model.packList?.packedAt)
        XCTAssertEqual(model.packList?.later.map(\.problem), ["Gone"])

        var choices = model.packList!.choices
        choices.isOn = true
        model.changePackList(.choices(choices))
        XCTAssertEqual(model.packList?.choices.isOn, true)
        model.changePackList(.removePacked)
        XCTAssertEqual(model.packList?.choices.isOn, false)
        model.changePackList(.forgetLater("https://a.b/"))
        XCTAssertEqual(model.packList?.choices.isOn, true)

        tunnel.move(to: .disconnected)
        XCTAssertNil(model.packList)
    }

    func testAsksOnceToShareAndPassesTheAnswerOn() throws {
        try saveServer()
        XCTAssertFalse(model.asksToShare)
        answerStatus(healthy: 8)
        tunnel.move(to: .connected)
        model.refreshEngineStatus()
        XCTAssertTrue(model.asksToShare)
        XCTAssertFalse(tunnel.sent.contains(.shareLearning(false)), "nothing was chosen yet")

        model.chooseSharing(true)
        XCTAssertFalse(model.asksToShare)
        XCTAssertEqual(tunnel.sent.last, .shareLearning(true))

        // Chosen while the extension was starting with the old answer.
        tunnel.move(to: .connecting)
        model.chooseSharing(false)
        XCTAssertEqual(tunnel.sent.filter { $0 == .shareLearning(false) }.count, 0)
        tunnel.move(to: .connected)
        XCTAssertEqual(tunnel.sent.filter { $0 == .shareLearning(false) }.count, 1)
        makeModel()
        XCTAssertEqual(model.sharesLearning, false)
    }

    func testShowsTheLastTripOnlyWhileOffAndForADay() {
        let end = clock
        XCTAssertNil(SkyMuxTrip(started: end.addingTimeInterval(-540), ended: end, status: nil))
        let trip = SkyMuxTrip(
            started: end.addingTimeInterval(-130 * 60), ended: end, status: #"{"blackhole_evictions":14}"#
        )!
        tunnel.move(to: .connected)
        store.recordTrip(trip)
        XCTAssertNil(model.lastTripSummary)
        tunnel.move(to: .disconnected)
        XCTAssertEqual(model.lastTripSummary, "Last time on: 2 hr 10 min · 14 stuck connections replaced")
        clock += 25 * 3600
        XCTAssertNil(model.lastTripSummary)
    }

    func testEveryMessageReachesTheExtensionWhole() {
        let messages: [SkyMuxProviderMessage] = [
            .status, .diagnostics, .speedCheck, .savedPages, .removePage("https://example.com/a b?c=d"),
            .sendPages(nil), .sendPages("https://example.com/a b?c=d"), .receivePages,
            .packList, .changePackList("\"remove_packed\""),
            .shareLearning(true), .shareLearning(false),
        ]
        XCTAssertEqual(messages.map { SkyMuxProviderMessage(text: $0.text) }, messages)
        XCTAssertNil(SkyMuxProviderMessage(text: "unknown"))
    }

    private func answerStatus(healthy: Int, delay: Double = 80, failure: String? = nil) {
        let failure = failure.map { #"{"reason":"\#($0)","at_unix_ms":1}"# } ?? "null"
        tunnel.answers[.status] = Data("""
        {"live_carriers":\(healthy),"healthy_carriers":\(healthy),"target_carriers":8,"avg_rtt_ms":\(delay),
         "hedged_failovers":0,"bytes_tx":1,"bytes_rx":2,"mode":"relay","last_failure":\(failure)}
        """.utf8)
        model.refreshEngineStatus()
    }

    // MARK: - Turning on

    func testFirstRunExplainsPermissionThenTurnsOnWithoutAServer() {
        XCTAssertEqual(model.state, .off)
        model.setOn(true)
        XCTAssertTrue(model.isExplainingPermission)
        XCTAssertTrue(tunnel.targets.isEmpty, "iOS must not ask before the app has explained why")

        model.continueToPermission()
        XCTAssertEqual(tunnel.targets, [.direct])
        XCTAssertEqual(model.state, .connecting)
        XCTAssertTrue(model.isSwitchOn)

        tunnel.move(to: .connected)
        XCTAssertEqual(model.state, .connecting, "nothing has loaded yet")
        model.refreshEngineStatus()
        XCTAssertEqual(model.state, .on)
    }

    func testLaterRunsSkipTheExplanation() {
        tunnel.status = .disconnected
        makeModel()
        model.setOn(true)
        XCTAssertFalse(model.isExplainingPermission)
        XCTAssertEqual(model.state, .connecting)
    }

    func testDeclinedPermissionIsNotAnErrorAndCanBeRetried() {
        tunnel.connectError = NSError(domain: "NEVPNErrorDomain", code: 5)
        model.setOn(true)
        model.continueToPermission()
        XCTAssertEqual(model.state, .needsPermission)
        XCTAssertFalse(model.isSwitchOn)

        tunnel.connectError = nil
        model.setOn(true)
        XCTAssertFalse(model.isExplainingPermission)
        tunnel.move(to: .connected)
        model.refreshEngineStatus()
        XCTAssertEqual(model.state, .on)
    }

    func testFailureInsideTheTunnelIsReported() {
        tunnel.status = .disconnected
        makeModel()
        model.setOn(true)
        store.recordTunnelFailure(NSError(
            domain: "engine", code: 3, userInfo: [NSLocalizedDescriptionKey: "port 8080 in use"]
        ))
        tunnel.move(to: .disconnecting)
        tunnel.move(to: .disconnected)

        guard case .failed(let issue) = model.state else {
            return XCTFail("expected a failure, got \(model.state)")
        }
        XCTAssertEqual(issue.remedy, .tryAgain)
        XCTAssertFalse(issue.sentence.contains("8080"), "raw errors belong in Details")
        XCTAssertEqual(model.lastFailureDetail, "port 8080 in use")
        XCTAssertNil(store.takeTunnelFailure(), "a failure must be reported once")
    }

    func testTurningOffWhileConnectingReturnsToOff() {
        tunnel.status = .disconnected
        makeModel()
        model.setOn(true)
        model.setOn(false)
        XCTAssertEqual(model.state, .off)
        tunnel.move(to: .disconnected)
        XCTAssertEqual(model.state, .off)
    }

    func testTurningOnWhileStillStoppingWaitsForTheStop() {
        tunnel.status = .connected
        makeModel()
        model.setOn(false)
        model.setOn(true)
        XCTAssertTrue(tunnel.targets.isEmpty)
        XCTAssertEqual(model.state, .connecting)
        tunnel.move(to: .disconnected)
        XCTAssertEqual(tunnel.targets, [.direct])
    }

    func testTurnedOffFromIOSSettingsShowsOff() {
        tunnel.status = .connected
        makeModel()
        tunnel.move(to: .disconnecting)
        tunnel.move(to: .disconnected)
        XCTAssertEqual(model.state, .off)
    }

    // MARK: - The Wi-Fi itself

    func testSignInPageIsShownInsteadOfOnAndClearsAfterSigningIn() {
        network.condition = .signInNeeded
        tunnel.move(to: .connected)
        answerStatus(healthy: 1)
        XCTAssertEqual(model.state, .signIn)

        network.condition = .online
        clock += 1
        answerStatus(healthy: 1)
        XCTAssertEqual(network.checks, 1, "retries are spaced out")
        clock += 5
        answerStatus(healthy: 1)
        XCTAssertEqual(model.state, .on)
    }

    func testOneLostRequestDoesNotMeanOfflineButTwoDo() {
        tunnel.move(to: .connected)
        answerStatus(healthy: 1)
        network.condition = .offline
        clock += 31
        answerStatus(healthy: 1)
        XCTAssertEqual(model.state, .on)
        answerStatus(healthy: 1)
        XCTAssertEqual(model.state, .noInternet)
    }

    func testMissingWifiIsNotBlamedOnTheServer() throws {
        try saveServer()
        network.condition = .offline
        tunnel.move(to: .connected)
        answerStatus(healthy: 0)
        clock += 20
        answerStatus(healthy: 0)
        XCTAssertEqual(model.state, .noInternet)
    }

    func testReadsAppleSignInCheck() {
        let success = Data("<HTML><HEAD><TITLE>Success</TITLE></HEAD><BODY>Success</BODY></HTML>".utf8)
        XCTAssertEqual(SkyMuxNetworkCheck.interpret(status: 200, body: success), .online)
        XCTAssertEqual(SkyMuxNetworkCheck.interpret(status: 200, body: Data("<html>Welcome".utf8)), .signInNeeded)
        XCTAssertEqual(SkyMuxNetworkCheck.interpret(status: 302, body: nil), .signInNeeded)
        XCTAssertEqual(SkyMuxNetworkCheck.interpret(status: nil, body: nil), .offline)
    }

    // MARK: - Boost health

    func testBoostIsNotReportedUntilTheServerAnswers() throws {
        try saveServer()
        tunnel.move(to: .connected)
        XCTAssertEqual(model.state, .connecting)
        answerStatus(healthy: 0)
        XCTAssertEqual(model.state, .connecting)
        answerStatus(healthy: 8)
        XCTAssertEqual(model.state, .boost)
    }

    func testDeadServerOffersToTurnOffBoostWhichRestartsWithoutIt() throws {
        try saveServer()
        tunnel.move(to: .connected)
        answerStatus(healthy: 0)
        clock += 16
        answerStatus(healthy: 0)
        XCTAssertEqual(model.state, .failed(.serverUnreachable))
        XCTAssertTrue(model.isSwitchOn)

        model.perform(.turnOffBoost)
        XCTAssertEqual(model.state, .connecting)
        tunnel.move(to: .disconnected)
        XCTAssertEqual(tunnel.targets, [.direct])
        tunnel.move(to: .connected)
        model.refreshEngineStatus()
        XCTAssertEqual(model.state, .on)
        XCTAssertNotNil(model.savedConfig, "turning Boost off must keep the server")
    }

    func testPagesThatLoadWithoutTheServerAreNotAFailure() throws {
        try saveServer()
        network.pageLoads = true
        tunnel.move(to: .connected)
        answerStatus(healthy: 0)
        clock += 7
        answerStatus(healthy: 0)
        XCTAssertEqual(model.state, .connecting, "the first connection may still be on its way")
        clock += 1
        answerStatus(healthy: 0, failure: "relay_unreachable")
        XCTAssertEqual(model.state, .boostAway)
        clock += 60
        answerStatus(healthy: 0, failure: "tls_failed")
        XCTAssertEqual(model.state, .boostAway)

        answerStatus(healthy: 8)
        XCTAssertEqual(model.state, .boost)
        answerStatus(healthy: 0)
        XCTAssertEqual(model.state, .boost)
        clock += 2
        answerStatus(healthy: 0)
        XCTAssertEqual(model.state, .boostAway)

        answerStatus(healthy: 0, failure: "pass_rejected")
        XCTAssertEqual(model.state, .failed(.serverRejected), "only the person can fix this one")
    }

    func testPagesThatStopLoadingWithoutTheServerAreAFailure() throws {
        try saveServer()
        network.pageLoads = true
        tunnel.move(to: .connected)
        answerStatus(healthy: 0)
        clock += 20
        answerStatus(healthy: 0)
        XCTAssertEqual(model.state, .boostAway)
        network.pageLoads = false
        clock += 31
        answerStatus(healthy: 0)
        XCTAssertEqual(model.state, .boostAway, "one lost request is normal")
        answerStatus(healthy: 0)
        XCTAssertEqual(model.state, .failed(.serverUnreachable))
    }

    func testServerFailuresAreExplainedWithoutWaiting() throws {
        try saveServer()
        tunnel.move(to: .connected)
        answerStatus(healthy: 0, failure: "relay_unreachable")
        XCTAssertEqual(model.state, .connecting, "the engine is still retrying")
        answerStatus(healthy: 0, failure: "tls_failed")
        XCTAssertEqual(model.state, .failed(.serverNotTrusted))
        answerStatus(healthy: 0, failure: "pass_rejected")
        XCTAssertEqual(model.state, .failed(.serverRejected))
        model.perform(.connectServer)
        XCTAssertTrue(model.isConnectingServer)
        answerStatus(healthy: 8, failure: "pass_rejected")
        XCTAssertEqual(model.state, .boost)
    }

    func testShortDropsDoNotFlashReconnecting() throws {
        try saveServer()
        tunnel.move(to: .connected)
        answerStatus(healthy: 8)
        answerStatus(healthy: 0)
        XCTAssertEqual(model.state, .boost)
        clock += 3
        answerStatus(healthy: 0)
        XCTAssertEqual(model.state, .reconnecting)
        answerStatus(healthy: 2)
        XCTAssertEqual(model.state, .boost)
    }

    func testSlowWifiSuggestsBoostOnlyWithoutIt() throws {
        tunnel.move(to: .connected)
        answerStatus(healthy: 1, delay: 700)
        XCTAssertEqual(model.state, .slow)

        try saveServer()
        answerStatus(healthy: 8, delay: 700)
        XCTAssertEqual(model.state, .boost)
    }

    func testSilentEngineIsReported() {
        tunnel.move(to: .connected)
        for _ in 0...SkyMuxCompanionViewModel.silentAfterRequests {
            model.refreshEngineStatus()
        }
        XCTAssertEqual(model.state, .failed(.engineSilent))
    }

    // MARK: - Connecting a server

    func testLinkFillsTheFormButNeverConnects() {
        model.open(URL(string: "skymux://pair?relay=relay.example.com&code=482917")!)
        XCTAssertTrue(model.isConnectingServer)
        XCTAssertEqual(model.serverHost, "relay.example.com")
        XCTAssertEqual(model.serverCode, "482917")
        XCTAssertTrue(pairing.claims.isEmpty)
        XCTAssertNil(model.savedConfig)
    }

    func testConnectingAServerSavesItAndTurnsOnWithBoost() {
        tunnel.status = .disconnected
        makeModel()
        pairing.result = .success(SkyMuxPairingGrant(
            relay: "wss://relay.example.com/mux", serverName: "relay.example.com", authToken: "secret"
        ))
        model.isConnectingServer = true
        model.serverHost = "relay.example.com"
        model.serverCode = "482-917"
        model.connectServer()

        XCTAssertEqual(pairing.claims, ["relay.example.com 482917"])
        XCTAssertFalse(model.isConnectingServer)
        XCTAssertEqual(model.serverCode, "")
        XCTAssertTrue(model.isBoostOn)
        guard case .relay(let config)? = tunnel.targets.last else {
            return XCTFail("expected Boost to start")
        }
        XCTAssertEqual(config.authToken, "secret")
    }

    func testRejectedCodeKeepsTheFormOpenWithAReason() {
        model.isConnectingServer = true
        model.serverHost = "relay.example.com"
        model.serverCode = "111111"
        model.connectServer()
        XCTAssertTrue(model.isConnectingServer)
        XCTAssertEqual(model.serverMessage, SkyMuxPairingError.codeRefused(.used).localizedDescription)
        XCTAssertFalse(model.isPairing)
    }

    func testRemovingTheServerInUseFallsBackToRunningWithoutIt() throws {
        try saveServer()
        tunnel.move(to: .connected)
        model.removeServer()
        tunnel.move(to: .disconnected)
        XCTAssertNil(model.savedConfig)
        XCTAssertEqual(tunnel.targets, [.direct])
    }

    func testSendingNearbySitesThroughBoostRestartsWithTheChoice() throws {
        try saveServer()
        tunnel.move(to: .connected)
        XCTAssertFalse(model.alwaysRelay)
        model.setAlwaysRelay(true)
        tunnel.move(to: .disconnected)
        XCTAssertTrue(model.alwaysRelay)
        guard case .relay(let config)? = tunnel.targets.last else {
            return XCTFail("expected Boost to start again")
        }
        XCTAssertTrue(config.alwaysRelay)
    }

    func testBoostWithoutAServerOpensTheForm() {
        model.setBoost(true)
        XCTAssertTrue(model.isConnectingServer)
        XCTAssertFalse(model.isBoostOn)
    }

    // MARK: - Express pages

    func testExpressIsOfferedOnlyWhileBoostWorksAndAskedOnce() throws {
        try saveServer()
        tunnel.move(to: .connected)
        answerStatus(healthy: 0)
        XCTAssertFalse(model.offersExpress)
        answerStatus(healthy: 8)
        answerStatus(healthy: 8)
        XCTAssertTrue(model.offersExpress)
        XCTAssertEqual(expressChecks, ["wss://relay.example.com/mux"])
        model.setOn(false)
        XCTAssertFalse(model.offersExpress)
    }

    func testExpressPageKeepsTheWholeAddress() {
        XCTAssertEqual(
            SkyMuxExpress.pageURL(for: "https://example.com/a?b=1&c=x+y#top")?.absoluteString,
            "http://127.0.0.1:8080/page?url=https%3A%2F%2Fexample.com%2Fa%3Fb%3D1%26c%3Dx%2By%23top"
        )
        for address in ["", "about:blank", "file:///etc/hosts", "javascript:alert(1)"] {
            XCTAssertNil(SkyMuxExpress.pageURL(for: address), address)
        }
    }

    func testOpenInExpressSaysWhyItCannotOpen() {
        let done = expectation(description: "answered")
        SkyMuxExpress.open("about:blank") {
            XCTAssertEqual($0, .notAWebPage)
            XCTAssertNil($0.scriptArguments["page"])
            done.fulfill()
        }
        wait(for: [done], timeout: 1)
        XCTAssertEqual(
            SkyMuxExpress.Outcome.boostIsOff.scriptArguments,
            ["message": "Turn on Boost in SkyMux first, then try again."]
        )
    }

    func testReadsExpressSupportFromTheServer() {
        XCTAssertEqual(
            SkyMuxExpress.healthURL(relay: "wss://relay.example.com:8443/mux?a=1")?.absoluteString,
            "https://relay.example.com:8443/health"
        )
        XCTAssertNil(SkyMuxExpress.healthURL(relay: "relay.example.com:4433"))
        XCTAssertTrue(SkyMuxExpress.isOffered(health: Data(#"{"ok":true,"express_pages":true}"#.utf8)))
        XCTAssertFalse(SkyMuxExpress.isOffered(health: Data(#"{"ok":true}"#.utf8)))
        XCTAssertFalse(SkyMuxExpress.isOffered(health: Data("<html>".utf8)))
    }

    // MARK: - Speed check

    func testSpeedCheckReportsMeasuredTimesAndFailure() throws {
        try saveServer()
        tunnel.move(to: .connected)
        tunnel.answers[.speedCheck] = Data("""
        {"baseline_direct":{"ok":3,"total":3,"bytes":900,"p50_ms":2100.0},
         "skymux_socks_e2e":{"ok":3,"total":3,"bytes":900,"p50_ms":1000.0}}
        """.utf8)
        model.checkSpeed()
        XCTAssertEqual(model.speedCheck?.headline, "Pages start 2.1× sooner with SkyMux.")

        tunnel.answers[.speedCheck] = nil
        model.checkSpeed()
        XCTAssertNil(model.speedCheck)
        XCTAssertTrue(model.speedCheckFailed)
        XCTAssertFalse(model.isCheckingSpeed)
    }

    func testSpeedCheckClaimsNothingWithoutDataOrAfterAFailedRound() {
        let good = SkyMuxSpeedCheck.Sample(ok: 3, total: 3, bytes: 900, p50Ms: 2100)
        let empty = SkyMuxSpeedCheck.Sample(ok: 3, total: 3, bytes: 0, p50Ms: 0.5)
        let partial = SkyMuxSpeedCheck.Sample(ok: 2, total: 3, bytes: 600, p50Ms: 500)
        for (direct, skymux) in [(good, empty), (good, partial), (empty, good), (partial, good)] {
            let check = SkyMuxSpeedCheck(baselineDirect: direct, withSkyMux: skymux)
            XCTAssertEqual(check.headline, "The check couldn't be completed. Try again in a moment.")
        }
        XCTAssertEqual(SkyMuxSpeedCheck.timeLabel(empty), "No result")
    }
}
