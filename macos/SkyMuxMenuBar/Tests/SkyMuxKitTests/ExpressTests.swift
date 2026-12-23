import Foundation
import SkyMuxKit
import XCTest

final class ExpressTests: XCTestCase {
    func testTheWholeLinkReachesThePage() {
        let link = URL(string: "https://example.com/a%20b?x=1&y=2+3#part")!
        let page = Express.page(for: link, httpPort: 8081)
        XCTAssertEqual(
            page.absoluteString,
            "http://127.0.0.1:8081/page?url=https%3A%2F%2Fexample.com%2Fa%2520b%3Fx%3D1%26y%3D2%2B3%23part"
        )
        XCTAssertEqual(Express.addressBox(httpPort: 18081).absoluteString, "http://127.0.0.1:18081/")
    }

    func testFindsTheLinkInSelectedText() {
        func found(_ text: String) -> String? { Express.link(in: text)?.absoluteString }
        XCTAssertEqual(found("Read (https://example.com/a?b=1), then reply."), "https://example.com/a?b=1")
        XCTAssertEqual(found("\n example.com/news \n"), "https://example.com/news")
        XCTAssertNil(found("hello there"))
        XCTAssertNil(found("someone@example.com"))
        XCTAssertNil(found("file:///etc/hosts.txt"))
        XCTAssertNil(found("javascript:alert(1.5)"))
        XCTAssertNil(found(""))
    }

    func testFindsSavedPages() throws {
        let home = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: home) }
        XCTAssertFalse(Express.hasSavedPages(home: home))
        let folder = home.appendingPathComponent(".config/skymux/pages")
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        try Data().write(to: folder.appendingPathComponent("a.part"))
        XCTAssertFalse(Express.hasSavedPages(home: home))
        try Data().write(to: folder.appendingPathComponent("a.page"))
        XCTAssertTrue(Express.hasSavedPages(home: home))
    }

    func testReadsWhatTheServerOffers() {
        XCTAssertEqual(
            Express.healthURL(server: "wss://relay.example.com:8443/mux")?.absoluteString,
            "https://relay.example.com:8443/health"
        )
        XCTAssertEqual(Express.isOffered(health: Data(#"{"ok":true,"express_pages":true}"#.utf8)), true)
        XCTAssertEqual(Express.isOffered(health: Data(#"{"ok":true,"express_pages":false}"#.utf8)), false)
        XCTAssertEqual(Express.isOffered(health: Data(#"{"ok":true}"#.utf8)), false)
        XCTAssertNil(Express.isOffered(health: Data("<html>".utf8)))
    }
}
