import AppKit
import SkyMuxKit
import SwiftUI
import XCTest
@testable import SkyMuxMenuBar

final class MemorySecrets: SecretStore {
    var values: [Secret: String] = [:]
    func read(_ secret: Secret) -> String? { values[secret] }
    func write(_ value: String, to secret: Secret) -> Bool { values[secret] = value; return true }
    func remove(_ secret: Secret) { values[secret] = nil }
}

/// Draws every screen in light and dark. Set SKYMUX_SCREENSHOTS to a folder to keep them.
@MainActor
final class ScreenTests: XCTestCase {
    private let own = BoostServer(kind: .own, host: "relay.example.com", url: "wss://relay.example.com/mux")
    private var defaults: UserDefaults!
    private let secrets = MemorySecrets()

    override func setUp() async throws {
        defaults = UserDefaults(suiteName: "skymux-tests-\(UUID().uuidString)")
    }

    private func model(
        _ state: ConnectionState, _ page: Page = .main, boost: BoostServer? = nil, pass: Pass? = nil,
        status: HelperStatus? = nil
    ) -> AppModel {
        .preview(state, page: page, boost: boost, pass: pass, status: status, secrets: secrets, defaults: defaults)
    }

    func testEveryScreenDraws() throws {
        let flightPass = Pass(expires: Date().addingTimeInterval(21.5 * 3600))
        let status = HelperStatus(live: 8, target: 8, delayMs: 612, backupFirst: 19, replaced: 3)
        var screens: [(String, AppModel)] = [
            ("off", model(.off)),
            ("connecting", model(.connecting)),
            ("on", model(.on, status: status)),
            ("boost", model(.boost, boost: .skymux, pass: flightPass, status: status)),
            ("slow", model(.slow, status: status)),
            ("reconnecting", model(.reconnecting)),
            ("sign-in", model(.signIn)),
            ("no-internet", model(.noInternet)),
            ("failed", model(.failed(.noConnection))),
            ("failed-locked", model(.failed(.networkSettingsLocked))),
            ("welcome", model(.off, .welcome)),
            ("get-boost", model(.off, .getBoost)),
            ("pass-code", model(.off, .passCode)),
            ("own-server", model(.off, .ownServer)),
            ("details", model(.boost, .details, boost: own, status: status)),
            ("settings", model(.boost, .settings, boost: .skymux, pass: flightPass)),
        ]
        let ended = model(.on, boost: .skymux, pass: Pass(expires: .distantPast), status: status)
        ended.notice = .passEnded
        screens.append(("pass-ended", ended))
        let checked = model(.on, status: status)
        checked.previewSpeedCheck(.done(SpeedCheck(without: [2100, 2000, 2200], with: [1000, 990, 1010])!))
        screens.append(("speed-check", checked))
        let express = model(.boost, boost: own, status: status)
        express.previewExpress()
        XCTAssertTrue(express.offersExpress)
        screens.append(("express", express))

        let sharing = model(.boost, boost: own, status: status)
        sharing.sharingReported(false)
        XCTAssertTrue(sharing.asksToShare)
        screens.append(("share-question", sharing))

        XCTAssertFalse(express.offersSavedPages)
        let offline = model(.noInternet)
        offline.previewSavedPages()
        XCTAssertTrue(offline.offersSavedPages)
        screens.append(("saved-pages", offline))

        let landed = model(.off)
        landed.previewLastTrip(Trip(minutes: 130, stuckReplaced: 14, ended: Date()))
        screens.append(("last-trip", landed))
        let onPlane = model(.off)
        onPlane.offer(on: Flight(airline: "Southwest", number: "WN 1234"))
        XCTAssertEqual(onPlane.notice, .onPlane(airline: "Southwest"))
        screens.append(("on-plane", onPlane))
        for page in [Page.getBoost, .settings] {
            let switched = model(.off, page, boost: .skymux)
            switched.previewBoost(own)
            switched.page = page
            screens.append((page == .settings ? "settings-previous-server" : "get-boost-previous-server", switched))
        }

        screens.append(("fix", model(.off, .fix)))
        let checking = model(.off, .fix)
        checking.previewCheckup(.checking(step: "Downloading…"))
        screens.append(("fix-checking", checking))
        let slowNames = model(.off, .fix)
        slowNames.previewCheckup(.done(try checkup(causes: 1, tried: "fast_names", with: 0.6), before: nil))
        XCTAssertEqual(slowNames.offeredFix, .fastNames)
        screens.append(("fix-names", slowNames))
        let busy = model(.on, .fix, boost: own, status: status)
        busy.previewCheckup(.done(try checkup(causes: 2, tried: "turn_on_boost", with: 1.2), before: 5.6))
        XCTAssertEqual(busy.offeredFix, .turnOnBoost)
        screens.append(("fix-boost", busy))
        let fine = model(.off, .fix)
        fine.previewCheckup(.done(try checkup(causes: 0, tried: nil, with: nil), before: 2.8))
        XCTAssertNil(fine.offeredFix)
        screens.append(("fix-fine", fine))

        for (name, model) in screens {
            for appearance in [NSAppearance.Name.aqua, .darkAqua] {
                let image = try draw(RootView(model: model), appearance)
                XCTAssertEqual(image.size.width, 320, name)
                XCTAssertLessThan(image.size.height, 620, "\(name) would not fit a small laptop screen")
                try save(image, "\(name)-\(appearance == .aqua ? "light" : "dark")")
            }
        }
    }

    private func checkup(causes: Int, tried: String?, with: Double?) throws -> Checkup {
        let part = [
            "title": "Your router's queue",
            "explanation": "When something downloads or uploads, everything else waits in a long line.",
            "you": "Turn on SQM or Smart Queues in the router's settings. eero, UniFi and GL.iNet have it.",
        ]
        let json: [String: Any] = [
            "findings": Array(repeating: part, count: causes), "is_complete": true, "boost_may_help": false,
            "tried": tried as Any? ?? NSNull(), "page_without": 2.8, "page_with": with as Any? ?? NSNull(), "is_better": with != nil,
            "wifi_ms": 3.2, "internet_ms": 21.4, "busy_ms": 612, "download_mbps": 84.2, "upload_mbps": 9.1,
        ]
        return try XCTUnwrap(Checkup(json: JSONSerialization.data(withJSONObject: json)))
    }

    func testMenuBarMarksAreTemplatesAndAllDiffer() throws {
        let drawn = try MenuBarMark.allCases.map { mark -> Data in
            let image = WingMark.menuBarImage(mark)
            XCTAssertTrue(image.isTemplate)
            return try XCTUnwrap(image.tiffRepresentation)
        }
        XCTAssertEqual(Set(drawn).count, drawn.count)
        let strip = HStack(spacing: 12) {
            ForEach(Array(MenuBarMark.allCases.enumerated()), id: \.offset) {
                Image(nsImage: WingMark.menuBarImage($0.element))
            }
        }.padding(8)
        for appearance in [NSAppearance.Name.aqua, .darkAqua] {
            try save(try draw(strip, appearance), "menu-bar-marks-\(appearance == .aqua ? "light" : "dark")")
        }
    }

    func testALinkOnlyFillsInTheForm() {
        let model = AppModel(secrets: secrets, defaults: defaults)
        model.open(SetupLink("skymux://pair?relay=relay.example.com&code=482917")!)
        XCTAssertEqual(model.page, .ownServer)
        XCTAssertEqual(model.codeDraft, "482-917")
        XCTAssertNil(model.boostServer)
    }

    func testSwitchingBackSwapsThePassAndTheOwnServer() {
        let model = model(.off, boost: .skymux)
        XCTAssertNil(model.previousServer)
        model.previewBoost(own)
        XCTAssertEqual(model.previousServer, .skymux)
        model.usePreviousServer()
        XCTAssertEqual(model.boostServer, .skymux)
        XCTAssertEqual(model.previousServer, own)
        // The choice survives a restart.
        XCTAssertEqual(AppModel(secrets: secrets, defaults: defaults).previousServer, own)
    }

    func testAnEndedPassIsNotOfferedAgain() {
        let model = model(.off, boost: .skymux, pass: Pass(expires: Date().addingTimeInterval(-60)))
        model.previewBoost(own)
        XCTAssertNil(model.previousServer)
    }

    func testOneFlightGetsOneOffer() {
        let model = model(.off)
        let flight = Flight(airline: "Delta", number: "1234")
        model.offer(on: flight)
        XCTAssertEqual(model.notice, .onPlane(airline: "Delta"))
        model.notice = nil
        model.offer(on: flight)
        XCTAssertNil(model.notice)
    }

    func testAsksOnceToShareWhatWorks() {
        let withoutBoost = self.model(.on)
        withoutBoost.sharingReported(false)
        XCTAssertFalse(withoutBoost.asksToShare)

        let model = self.model(.boost, boost: own)
        model.sharingReported(false)
        XCTAssertTrue(model.asksToShare, "off because nobody was asked yet")
        model.notice = .boostUnavailable
        XCTAssertFalse(model.asksToShare, "one message at a time")
        model.notice = nil
        model.sharingReported(true)
        XCTAssertFalse(model.asksToShare, "said yes in Terminal")

        defaults.set(true, forKey: "askedToShare")
        model.sharingReported(false)
        XCTAssertEqual(model.sharesLearning, false)
        XCTAssertFalse(model.asksToShare)
    }

    func testExpressExplainsWhyALinkDidNotOpen() async {
        let model = model(.on)
        let openedText = await model.openInExpress("no link here")
        XCTAssertFalse(openedText)
        XCTAssertEqual(model.notice, .expressNeedsLink)
        let openedLink = await model.openInExpress("https://example.com")
        XCTAssertFalse(openedLink)
        XCTAssertEqual(model.notice, .expressNeedsBoost)
    }

    private func draw(_ view: some View, _ name: NSAppearance.Name) throws -> NSImage {
        let host = NSHostingView(rootView: view.background(Color(nsColor: .windowBackgroundColor)))
        let window = NSWindow(contentRect: .zero, styleMask: .borderless, backing: .buffered, defer: false)
        window.appearance = NSAppearance(named: name)
        window.contentView = host
        host.setFrameSize(host.fittingSize)
        window.setContentSize(host.fittingSize)
        host.layoutSubtreeIfNeeded()
        RunLoop.main.run(until: Date().addingTimeInterval(0.1))
        let size = host.bounds.size
        let bitmap = try XCTUnwrap(NSBitmapImageRep(
            bitmapDataPlanes: nil, pixelsWide: Int(size.width * 2), pixelsHigh: Int(size.height * 2),
            bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
            colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0
        ))
        bitmap.size = size
        host.cacheDisplay(in: host.bounds, to: bitmap)
        let image = NSImage(size: size)
        image.addRepresentation(bitmap)
        return image
    }

    private func save(_ image: NSImage, _ name: String) throws {
        guard let folder = ProcessInfo.processInfo.environment["SKYMUX_SCREENSHOTS"] else { return }
        let bitmap = try XCTUnwrap(image.representations.first as? NSBitmapImageRep)
        let png = try XCTUnwrap(bitmap.representation(using: .png, properties: [:]))
        let url = URL(fileURLWithPath: folder)
        try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
        try png.write(to: url.appendingPathComponent(name + ".png"))
    }
}
