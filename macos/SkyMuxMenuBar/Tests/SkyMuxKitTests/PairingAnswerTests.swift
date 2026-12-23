import Foundation
import SkyMuxKit
import XCTest

final class PairingAnswerTests: XCTestCase {
    private func answer(_ status: Int, _ body: String) -> PairingAnswer {
        PairingAnswer(status: status, body: Data(body.utf8))
    }

    func testReadsTheKey() {
        XCTAssertEqual(
            answer(200, #"{"ok":true,"device_id":"d1","auth_token":"secret","ws_path":"/mux"}"#),
            .paired(key: "secret", path: "/mux")
        )
    }

    func testEveryReasonGetsItsOwnMessage() {
        // The values of `ClaimError` in crates/skymux-proto/src/api.rs.
        let reasons: [(String, PairingProblem)] = [
            ("unknown", .unknownCode), ("expired", .expired), ("used", .used), ("cancelled", .cancelled),
        ]
        for (reason, problem) in reasons {
            XCTAssertEqual(answer(401, #"{"ok":false,"error":"x","reason":"\#(reason)"}"#), .refused(problem))
        }
        let messages = reasons.map { $0.1.message(host: "relay.example.com") }
        XCTAssertEqual(Set(messages).count, reasons.count)
        XCTAssertTrue(messages[0].contains("relay.example.com"))
    }

    func testOtherFailuresAreNotBlamedOnTheCode() {
        XCTAssertEqual(answer(429, #"{"ok":false,"error":"Too many attempts"}"#), .refused(.tooManyTries))
        XCTAssertEqual(answer(500, #"{"ok":false,"error":"Failed"}"#), .refused(.serverProblem))
        XCTAssertEqual(answer(404, "<html>"), .refused(.notSkyMux))
        XCTAssertEqual(answer(200, #"{"ok":true,"auth_token":""}"#), .refused(.serverProblem))
    }
}
