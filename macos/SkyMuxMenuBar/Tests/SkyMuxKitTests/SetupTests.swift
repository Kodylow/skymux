import Foundation
import XCTest
@testable import SkyMuxKit

final class SetupTests: XCTestCase {
    func testServerAddressAcceptsWhatPeoplePaste() {
        for text in ["relay.example.com", " https://Relay.Example.com/ ", "wss://relay.example.com/mux"] {
            XCTAssertEqual(ServerAddress(text)?.host, "relay.example.com", text)
        }
        XCTAssertEqual(ServerAddress("relay.example.com:8443")?.host, "relay.example.com:8443")
        for bad in ["", "relay", "http://relay.example.com", "a@evil.example", "relay .com", "ftp://a.b"] {
            XCTAssertNil(ServerAddress(bad), bad)
        }
        let server = ServerAddress("relay.example.com")!
        XCTAssertEqual(server.connectionURL(path: nil), "wss://relay.example.com/mux")
        XCTAssertEqual(server.connectionURL(path: "/x"), "wss://relay.example.com/x")
        XCTAssertEqual(server.connectionURL(path: ".evil.example/"), "wss://relay.example.com/mux")
    }

    func testSixDigitCodeFormatsWhileTyping() {
        XCTAssertEqual(SixDigitCode.format("482"), "482")
        XCTAssertEqual(SixDigitCode.format("4829"), "482-9")
        XCTAssertEqual(SixDigitCode.format("482 917 5"), "482-917")
        XCTAssertTrue(SixDigitCode.isComplete("482-917"))
        XCTAssertFalse(SixDigitCode.isComplete("482-91"))
    }

    func testPassCode() {
        XCTAssertEqual(PassCode.normalize(" skymux-ab12-cd34-ef56\n"), "SKYMUX-AB12-CD34-EF56")
        for bad in ["SKYMUX-", "ab12", "SKYMUX-AB12-CD34\nX-Evil: 1"] {
            XCTAssertNil(PassCode.normalize(bad), bad)
        }
    }

    func testSetupLinks() {
        XCTAssertEqual(
            SetupLink("skymux://pair?relay=relay.example.com&code=482917"),
            .server(host: "relay.example.com", code: "482-917")
        )
        XCTAssertEqual(
            SetupLink("skymux://activate?code=SKYMUX-AB12-CD34-EF56"),
            .pass(code: "SKYMUX-AB12-CD34-EF56")
        )
        for bad in ["https://x.y/pair?relay=a.b&code=482917", "skymux://pair?relay=a.b", "skymux://other"] {
            XCTAssertNil(SetupLink(bad), bad)
        }
    }

    func testInternetCheckTellsSignInPagesFromTheInternet() {
        let success = Data("<HTML><HEAD><TITLE>Success</TITLE></HEAD><BODY>Success</BODY></HTML>".utf8)
        XCTAssertEqual(Internet(status: 200, body: success), .online)
        XCTAssertEqual(Internet(status: 200, body: Data("<html>Welcome aboard</html>".utf8)), .signInNeeded)
        XCTAssertEqual(Internet(status: 302, body: Data()), .signInNeeded)
        XCTAssertEqual(Internet(status: nil, body: nil), .offline)
    }

    func testTimeLeft() {
        let now = Date(timeIntervalSince1970: 1_800_000_000)
        func left(_ seconds: TimeInterval) -> String {
            Pass(expires: now.addingTimeInterval(seconds)).timeLeft(now: now)
        }
        XCTAssertEqual(left(21.5 * 3600), "21 hours left")
        XCTAssertEqual(left(3700), "1 hour left")
        XCTAssertEqual(left(45 * 60), "45 min left")
        XCTAssertEqual(left(12 * 86400), "12 days left")
        XCTAssertEqual(left(-1), "Ended")
        XCTAssertTrue(Pass(expires: now).hasEnded(now: now))
        XCTAssertFalse(Pass(expires: nil).hasEnded(now: now))
    }

    func testStatusDecodesWithAndWithoutBoostCounters() throws {
        let direct = #"{"live_carriers":1,"target_carriers":1,"avg_rtt_ms":610.5,"hedged_failovers":2}"#
        XCTAssertEqual(
            try JSONDecoder().decode(HelperStatus.self, from: Data(direct.utf8)),
            HelperStatus(live: 1, target: 1, delayMs: 610.5, backupFirst: 2, replaced: 0)
        )
    }

    func testStatusReadsWhyTheServerRefused() throws {
        func isRefused(_ failure: String) throws -> Bool {
            let json = #"{"live_carriers":0,"target_carriers":8,"last_failure":\#(failure)}"#
            return try JSONDecoder().decode(HelperStatus.self, from: Data(json.utf8)).isRefused
        }
        XCTAssertTrue(try isRefused(#"{"reason":"pass_rejected","at_unix_ms":123}"#))
        XCTAssertFalse(try isRefused(#"{"reason":"relay_unreachable","at_unix_ms":123}"#))
        XCTAssertFalse(try isRefused("null"))
    }

    func testPortsStepAsideWhenTaken() {
        let ports = HelperPorts.firstFree { ![8080, 18080].contains($0) }
        XCTAssertEqual([ports.socks, ports.http, ports.control], [1080, 18081, 19840])
        XCTAssertEqual(ports.pacURL.absoluteString, "http://127.0.0.1:19840/proxy.pac")
    }

    func testLaunchArgumentsNeverCarryTheSecret() {
        let ports = HelperPorts()
        XCTAssertEqual(Array(HelperLaunch.arguments(server: nil, ports: ports).prefix(2)), ["connect", "--direct"])
        let boost = HelperLaunch.arguments(server: "wss://relay.example.com/mux", ports: ports)
        XCTAssertEqual(Array(boost.prefix(3)), ["connect", "--relay", "wss://relay.example.com/mux"])
        XCTAssertFalse(boost.contains { $0.contains("token") })
    }

    func testReadsWhatTheCommandSaysAboutSharing() {
        XCTAssertEqual(HelperLaunch.sharing(in: "Sharing is on. A running SkyMux follows within seconds.\n"), true)
        XCTAssertEqual(HelperLaunch.sharing(in: "Sharing is off. Change it with `skymux share on`.\n"), false)
        XCTAssertNil(HelperLaunch.sharing(in: ""))
    }

    func testSpeedCheckClaimsOnlyWhatItMeasured() {
        let faster = SpeedCheck(without: [2100, 2000, 2200], with: [1000, 990, 1010])
        XCTAssertEqual(faster?.sentence, "Pages start 2.1× sooner with SkyMux.")
        let same = SpeedCheck(without: [100, 105, 98], with: [100, 99, 101])
        XCTAssertEqual(same?.isFaster, false)
        XCTAssertNil(SpeedCheck(without: [100, nil, nil], with: [90, 91, 92]))
    }

    func testEveryStateHasShortPlainWords() {
        let states: [ConnectionState] = [
            .off, .signIn, .noInternet, .failed(.noConnection), .failed(.helperMissing), .connecting,
            .reconnecting, .slow, .on, .boost,
        ]
        for state in states {
            XCTAssertFalse(state.title.isEmpty)
            XCTAssertFalse((state.title + state.sentence).contains("Wi-Fi"), "needs U+2011: \(state)")
        }
    }
}
