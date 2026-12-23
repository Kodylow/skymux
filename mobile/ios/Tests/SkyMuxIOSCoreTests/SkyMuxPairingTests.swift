import Foundation
import XCTest
@testable import SkyMuxIOSCore

final class SkyMuxPairingTests: XCTestCase {
    func testParsesLinksCodesAndBundles() {
        XCTAssertEqual(
            SkyMuxPairingInput.parse(" skymux://pair?relay=relay.example.com:8443&code=482917\n"),
            .link(host: "relay.example.com:8443", code: "482917")
        )
        XCTAssertEqual(SkyMuxPairingInput.parse("482-917"), .code("482917"))
        XCTAssertEqual(SkyMuxPairingInput.parse("{\"relay\":\"x\"}"), .bundle("{\"relay\":\"x\"}"))
        for bad in ["", "hello", "12345", "4829171", "skymux://pair?code=482917", "skymux://activate?code=SKYMUX-1",
                    "https://relay.example.com", "skymux://pair?relay=http://relay.example.com&code=482917"] {
            XCTAssertNil(SkyMuxPairingInput.parse(bad), bad)
        }
    }

    func testNormalizesTypedAddresses() throws {
        for typed in ["relay.example.com", " https://Relay.example.com/ ", "wss://relay.example.com/mux"] {
            XCTAssertEqual(try SkyMuxPairingClient.normalizeHost(typed), "relay.example.com")
        }
        XCTAssertEqual(try SkyMuxPairingClient.normalizeHost("relay.example.com:8443"), "relay.example.com:8443")
        for bad in ["", "http://relay.example.com", "ws://relay.example.com", "a b", "good.com@evil.com", "relay:0"] {
            XCTAssertThrowsError(try SkyMuxPairingClient.normalizeHost(bad), bad) {
                XCTAssertEqual($0 as? SkyMuxPairingError, .invalidHost)
            }
        }
    }

    func testClaimRequestMatchesTheRelayContract() throws {
        let request = try SkyMuxPairingClient.makeRequest(host: "relay.example.com", code: "482-917")
        XCTAssertEqual(request.url?.absoluteString, "https://relay.example.com/pair/claim")
        XCTAssertEqual(request.httpMethod, "POST")
        let body = try XCTUnwrap(request.httpBody)
        XCTAssertEqual(try JSONSerialization.jsonObject(with: body) as? [String: String], ["code": "482917"])
        XCTAssertThrowsError(try SkyMuxPairingClient.makeRequest(host: "relay.example.com", code: "4829")) {
            XCTAssertEqual($0 as? SkyMuxPairingError, .incompleteCode)
        }
    }

    func testInterpretsRelayAnswers() throws {
        func interpret(_ status: Int?, _ body: String) throws -> SkyMuxPairingGrant {
            try SkyMuxPairingClient.interpret(host: "relay.example.com", status: status, body: Data(body.utf8))
        }
        XCTAssertEqual(
            try interpret(200, #"{"ok":true,"ws_path":"/mux","auth_token":"secret","carriers":8}"#),
            SkyMuxPairingGrant(
                relay: "wss://relay.example.com/mux", serverName: "relay.example.com", authToken: "secret"
            )
        )
        let failures: [(Int?, String, SkyMuxPairingError)] = [
            (401, #"{"ok":false,"error":"No such code","reason":"unknown"}"#, .codeRefused(.unknown)),
            (401, #"{"ok":false,"error":"Too late","reason":"expired"}"#, .codeRefused(.expired)),
            (401, #"{"ok":false,"error":"Used","reason":"used"}"#, .codeRefused(.used)),
            (401, #"{"ok":false,"error":"Cancelled","reason":"cancelled"}"#, .codeRefused(.cancelled)),
            (429, #"{"ok":false,"error":"Too many attempts"}"#, .tooManyAttempts),
            (302, "", .wifiSignInNeeded),
            (nil, "", .unreachable(host: "relay.example.com")),
            (200, "<html>Welcome aboard</html>", .notASkyMuxServer(host: "relay.example.com")),
        ]
        for (status, body, expected) in failures {
            XCTAssertThrowsError(try interpret(status, body)) {
                XCTAssertEqual($0 as? SkyMuxPairingError, expected)
            }
        }
    }

    func testNetworkTrackerReportsOnlyRealChanges() {
        var tracker = SkyMuxNetworkTracker()
        let steps: [(Bool, String, SkyMuxNetworkEvent?)] = [
            (true, "cabin", nil), (true, "cabin", nil),
            (false, "", .lost), (false, "", nil),
            (true, "cabin", .usableAgain), (true, "airport", .changed),
        ]
        for (usable, network, expected) in steps {
            XCTAssertEqual(tracker.event(isUsable: usable, network: network), expected)
        }
    }

    func testAirlineSignInPagesSkipTheAccelerator() {
        for host in ["captive.apple.com", "southwestwifi.com", "*.southwestwifi.com", "*.unitedwifi.com",
                     "*.aainflight.com", "*.inflightinternet.com", "*.deltawifi.com", "*.viasat.com"] {
            XCTAssertTrue(SkyMuxTunnelSettings.bypassHosts.contains(host), host)
        }
    }
}
