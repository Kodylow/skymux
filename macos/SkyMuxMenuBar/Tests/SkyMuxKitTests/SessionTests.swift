import Foundation
import XCTest
@testable import SkyMuxKit

final class SessionTests: XCTestCase {
    private let start = Date(timeIntervalSince1970: 1_800_000_000)
    private func at(_ seconds: TimeInterval) -> Date { start.addingTimeInterval(seconds) }
    private let good = HelperStatus(live: 8, target: 8, delayMs: 120)
    private let dead = HelperStatus(live: 0, target: 8)

    private func running(boost: Bool) -> Session {
        var session = Session()
        _ = session.turnOn(boost: boost, now: start)
        _ = session.internetChecked(.online, now: start)
        _ = session.helperReported(good, now: start)
        return session
    }

    func testTrafficMovesOnlyOnceTheHelperWorks() {
        var session = Session()
        XCTAssertEqual(session.state(now: start), .off)
        XCTAssertEqual(session.turnOn(boost: false, now: start), [.startHelper(boost: false)])
        XCTAssertEqual(session.state(now: start), .connecting)
        XCTAssertEqual(session.helperReported(nil, now: at(1)), [])
        XCTAssertEqual(session.helperReported(dead, now: at(2)), [])
        XCTAssertEqual(session.helperReported(good, now: at(3)), [])
        XCTAssertEqual(session.state(now: at(3)), .connecting, "no page has loaded yet")
        XCTAssertEqual(session.internetChecked(.online, now: at(4)), [.useProxy])
        XCTAssertEqual(session.helperReported(good, now: at(4)), [])
        XCTAssertEqual(session.state(now: at(4)), .on)
    }

    func testTurningOffRestoresBeforeStopping() {
        var session = running(boost: false)
        XCTAssertEqual(session.turnOff(), [.restoreProxy, .stopHelper])
        XCTAssertEqual(session.state(now: start), .off)
        // A late answer from the old helper must not switch anything back on.
        XCTAssertEqual(session.helperReported(good, now: at(1)), [])
        XCTAssertEqual(session.helperExited(now: at(1)), [])
    }

    func testSwitchingBoostRestartsTheHelper() {
        var session = running(boost: false)
        XCTAssertEqual(
            session.turnOn(boost: true, now: at(5)),
            [.restoreProxy, .stopHelper, .startHelper(boost: true)]
        )
        XCTAssertEqual(session.helperReported(good, now: at(6)), [.useProxy])
        XCTAssertEqual(session.state(now: at(6)), .boost)
    }

    func testAShortDropStaysInvisibleAndALongOneGivesTheMacItsWifiBack() {
        var session = running(boost: true)
        XCTAssertEqual(session.helperReported(dead, now: at(1)), [])
        XCTAssertEqual(session.state(now: at(1)), .boost)
        XCTAssertEqual(session.state(now: at(3)), .reconnecting)
        XCTAssertEqual(session.helperReported(dead, now: at(14)), [])
        XCTAssertEqual(session.helperReported(dead, now: at(15)), [.restoreProxy])
        XCTAssertEqual(session.state(now: at(15)), .boostAway)
        XCTAssertEqual(session.helperReported(dead, now: at(16)), [])
        XCTAssertEqual(session.helperReported(good, now: at(20)), [.useProxy])
        XCTAssertEqual(session.state(now: at(20)), .boost)
    }

    func testACrashedHelperRestartsAFewTimesThenFails() {
        var session = running(boost: false)
        for _ in 1...3 {
            XCTAssertEqual(session.helperExited(now: at(1)), [.restoreProxy, .startHelper(boost: false)])
            XCTAssertEqual(session.state(now: at(1)), .reconnecting)
        }
        XCTAssertEqual(session.helperExited(now: at(2)), [.restoreProxy, .stopHelper])
        XCTAssertEqual(session.state(now: at(2)), .failed(.noConnection))

        var longFlight = running(boost: false)
        for hour in 1...5 {
            let now = at(Double(hour) * 3600)
            XCTAssertEqual(longFlight.helperExited(now: now), [.restoreProxy, .startHelper(boost: false)])
            _ = longFlight.helperReported(good, now: now)
        }
    }

    func testStartingFailsAfterThirtySecondsButNotWhileOffline() {
        var session = Session()
        _ = session.turnOn(boost: false, now: start)
        XCTAssertEqual(session.helperReported(nil, now: at(30)), [.restoreProxy, .stopHelper])
        XCTAssertEqual(session.state(now: at(30)), .failed(.noConnection))

        var offline = Session()
        _ = offline.networkChanged(available: false, now: start)
        _ = offline.turnOn(boost: false, now: start)
        XCTAssertEqual(offline.helperReported(nil, now: at(60)), [])
        XCTAssertEqual(offline.state(now: at(60)), .noInternet)
        _ = offline.networkChanged(available: true, now: at(61))
        XCTAssertEqual(offline.helperReported(nil, now: at(62)), [])
        XCTAssertEqual(offline.state(now: at(62)), .connecting)
    }

    func testWithoutBoostSkyMuxCarriesOn() {
        var session = Session()
        _ = session.turnOn(boost: true, now: start)
        XCTAssertEqual(
            session.helperReported(dead, now: at(30)),
            [.restoreProxy, .stopHelper, .startHelper(boost: false)]
        )
        XCTAssertTrue(session.boostWasUnavailable)
        XCTAssertFalse(session.boost)
        _ = session.helperReported(good, now: at(31))
        _ = session.internetChecked(.online, now: at(31))
        XCTAssertEqual(session.state(now: at(31)), .on)
    }

    func testARefusedPassDoesNotWaitForTheTimeout() {
        var session = Session()
        _ = session.turnOn(boost: true, now: start)
        XCTAssertEqual(
            session.helperReported(HelperStatus(live: 0, target: 8, isRefused: true), now: at(1)),
            [.restoreProxy, .stopHelper, .startHelper(boost: false)]
        )
    }

    func testMovingToAnotherNetworkAppliesTheProxyThere() {
        var session = running(boost: false)
        XCTAssertEqual(session.networkChanged(available: false, now: at(1)), [])
        XCTAssertEqual(session.state(now: at(1)), .noInternet)
        XCTAssertEqual(session.networkChanged(available: true, now: at(100)), [.useProxy])
        XCTAssertEqual(session.internetChecked(.online, now: at(100)), [])
        XCTAssertEqual(session.state(now: at(101)), .on)
    }

    func testSleepIsNotADroppedConnection() {
        var session = running(boost: false)
        session.wokeUp(now: at(7200))
        XCTAssertEqual(session.helperReported(nil, now: at(7201)), [])
        XCTAssertEqual(session.state(now: at(7201)), .on)
    }

    func testSlowNeedsDelayOrRecentStallsAndRecovers() {
        var session = running(boost: false)
        _ = session.helperReported(HelperStatus(live: 1, target: 1, delayMs: 640), now: at(1))
        XCTAssertEqual(session.state(now: at(1)), .slow)
        _ = session.helperReported(HelperStatus(live: 1, target: 1, delayMs: 320), now: at(2))
        XCTAssertEqual(session.state(now: at(2)), .slow)
        _ = session.helperReported(HelperStatus(live: 1, target: 1, delayMs: 200), now: at(3))
        XCTAssertEqual(session.state(now: at(3)), .on)

        _ = session.helperReported(HelperStatus(live: 1, target: 1, delayMs: 200, backupFirst: 9), now: at(3.5))
        XCTAssertEqual(session.state(now: at(3.5)), .on)
        _ = session.helperReported(HelperStatus(live: 1, target: 1, delayMs: 200, replaced: 3), now: at(4))
        XCTAssertEqual(session.state(now: at(4)), .slow)
        for second in stride(from: 5.0, through: 200, by: 5) {
            _ = session.helperReported(
                HelperStatus(live: 1, target: 1, delayMs: 200, replaced: 3), now: at(second))
        }
        XCTAssertEqual(session.state(now: at(200)), .on)
    }

    func testSignInComesFirstAndSkyMuxContinuesAfterIt() {
        var session = Session()
        _ = session.turnOn(boost: false, now: start)
        _ = session.helperReported(good, now: at(1))
        XCTAssertEqual(session.internetChecked(.signInNeeded, now: at(1)), [])
        XCTAssertEqual(session.state(now: at(1)), .signIn)
        // Reading the airline's page takes minutes and is not a failure.
        XCTAssertEqual(session.helperReported(good, now: at(300)), [])
        XCTAssertEqual(session.internetChecked(.online, now: at(300)), [.useProxy])
        XCTAssertEqual(session.state(now: at(300)), .on)
        // The airline's session ran out: its page must open without SkyMux in between.
        XCTAssertEqual(session.internetChecked(.signInNeeded, now: at(900)), [.restoreProxy])
        XCTAssertEqual(session.state(now: at(900)), .signIn)
    }

    func testBoostWaitsForSignInInsteadOfGivingUp() {
        var session = Session()
        _ = session.turnOn(boost: true, now: start)
        _ = session.internetChecked(.signInNeeded, now: start)
        XCTAssertEqual(session.helperReported(dead, now: at(300)), [])
        XCTAssertEqual(session.internetChecked(.online, now: at(301)), [])
        XCTAssertEqual(session.helperReported(dead, now: at(302)), [])
        XCTAssertEqual(session.helperReported(good, now: at(303)), [.useProxy])
        XCTAssertEqual(session.state(now: at(303)), .boost)
    }

    func testOneLostCheckIsIgnoredAndTwoMeanNoInternet() {
        var session = running(boost: false)
        XCTAssertEqual(session.internetChecked(.offline, now: at(1)), [])
        XCTAssertEqual(session.state(now: at(1)), .on)
        XCTAssertEqual(session.internetChecked(.offline, now: at(2)), [.restoreProxy])
        XCTAssertEqual(session.state(now: at(2)), .noInternet)

        var boosted = running(boost: true)
        _ = boosted.internetChecked(.offline, now: at(1))
        XCTAssertEqual(boosted.internetChecked(.offline, now: at(2)), [])
        XCTAssertEqual(boosted.state(now: at(2)), .boost, "a live server connection is proof enough")
    }

    func testAProxyErrorStopsSafelyAndExplains() {
        var session = running(boost: false)
        let failure = Failure.fromProxyError("Error: Command requires admin privileges.")
        XCTAssertEqual(session.proxyFailed(failure), [.restoreProxy, .stopHelper])
        XCTAssertEqual(session.state(now: start), .failed(.networkSettingsLocked))
    }
}
