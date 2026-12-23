import SkyMuxKit
import XCTest
@testable import SkyMuxMenuBar

/// Runs the real helper and changes this Mac's real proxy settings, then checks they are
/// back. Opt in with SKYMUX_LIVE_TESTS=1 and SKYMUX_BIN=/path/to/skymux.
@MainActor
final class LiveTests: XCTestCase {
    private var model: AppModel!

    override func setUp() async throws {
        let env = ProcessInfo.processInfo.environment
        try XCTSkipUnless(env["SKYMUX_LIVE_TESTS"] == "1", "changes this Mac's network settings")
        let defaults = UserDefaults(suiteName: "skymux-live-\(UUID().uuidString)")!
        model = AppModel(secrets: MemorySecrets(), defaults: defaults)
        model.launch()
    }

    override func tearDown() async throws { await model?.shutDown() }

    private func waitFor(_ what: String, timeout: Double = 20, _ check: () -> Bool) async throws {
        let deadline = Date().addingTimeInterval(timeout)
        while !check() {
            guard Date() < deadline else {
                return XCTFail("timed out waiting for \(what); state \(model.state), \(model.helper.lastError ?? "")")
            }
            try await Task.sleep(nanoseconds: 100_000_000)
        }
    }

    /// What macOS itself tells every app to use.
    private func macUsesSkyMux() -> Bool {
        let settings = CFNetworkCopySystemProxySettings()?.takeRetainedValue() as? [String: Any]
        let url = settings?[kCFNetworkProxiesProxyAutoConfigURLString as String] as? String
        let isOn = settings?[kCFNetworkProxiesProxyAutoConfigEnable as String] as? Int == 1
        return isOn && url == model.helper.ports.pacURL.absoluteString
    }

    private func opensAPage() async -> Bool {
        let session = URLSession(configuration: .ephemeral)
        return (try? await session.data(from: URL(string: "https://www.apple.com/robots.txt")!)) != nil
    }

    func testOnCarriesTrafficAndOffRestores() async throws {
        XCTAssertFalse(macUsesSkyMux())
        model.turnOn()
        try await waitFor("the proxy") { self.macUsesSkyMux() }
        let opened = await opensAPage()
        XCTAssertTrue(opened)
        await model.shutDown()
        XCTAssertFalse(macUsesSkyMux())
        XCTAssertEqual(model.state, .off)
    }

    func testAHelperThatDiesIsRestarted() async throws {
        model.turnOn()
        try await waitFor("the proxy") { self.macUsesSkyMux() }
        let killed = Process()
        killed.executableURL = URL(fileURLWithPath: "/usr/bin/pkill")
        killed.arguments = ["-9", "-f", "skymux connect --direct"]
        try killed.run()
        killed.waitUntilExit()
        try await waitFor("reconnecting") { self.model.state == .reconnecting }
        try await waitFor("on again") { [.on, .slow].contains(self.model.state) && self.macUsesSkyMux() }
        let opened = await opensAPage()
        XCTAssertTrue(opened)
    }
}
