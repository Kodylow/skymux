import AppKit
import SkyMuxKit
import SwiftUI
import UserNotifications

@main
struct SkyMuxMenuBarApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) private var delegate

    var body: some Scene {
        MenuBarExtra {
            RootView(model: delegate.model)
                .onAppear { delegate.model.isVisible = true }
                .onDisappear { delegate.model.isVisible = false }
        } label: {
            MenuBarLabel(model: delegate.model)
        }
        .menuBarExtraStyle(.window)
    }
}

private struct MenuBarLabel: View {
    @ObservedObject var model: AppModel

    var body: some View {
        Image(nsImage: WingMark.menuBarImage(model.state.menuBarMark))
            .accessibilityLabel(model.state.spoken)
            .help(model.state.spoken)
    }
}

@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate, NSWindowDelegate, UNUserNotificationCenterDelegate {
    let model = AppModel()
    private var window: NSWindow?
    private var signals: [DispatchSourceSignal] = []
    private var isQuitting = false
    private var isSecondCopy = false

    func applicationWillFinishLaunching(_ notification: Notification) {
        // Two copies would fight over the same ports and network settings.
        let others = NSRunningApplication
            .runningApplications(withBundleIdentifier: Bundle.main.bundleIdentifier ?? "")
            .filter { $0 != .current && !$0.isTerminated }
        isSecondCopy = !others.isEmpty
        if let running = others.first?.bundleURL {
            // Opening it again makes the first copy show its window.
            NSWorkspace.shared.openApplication(at: running, configuration: .init()) { _, _ in exit(0) }
        }
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        guard !isSecondCopy else { return }
        ProcessInfo.processInfo.disableSuddenTermination()
        ProcessInfo.processInfo.disableAutomaticTermination("SkyMux manages network settings")
        // `kill`, and tools that stop apps politely, go through the normal quit.
        for number in [SIGTERM, SIGINT, SIGHUP] {
            signal(number, SIG_IGN)
            let source = DispatchSource.makeSignalSource(signal: number, queue: .main)
            source.setEventHandler { NSApp.terminate(nil) }
            source.resume()
            signals.append(source)
        }
        NSApp.servicesProvider = self
        FlightFinder.answerClicks(with: self)
        model.launch()
        if model.isFirstLaunch {
            model.page = .welcome
            showWindow()
        }
    }

    /// Opening the app again shows a window, in case the menu bar icon is hidden
    /// behind the camera housing or by too many other icons.
    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows: Bool) -> Bool {
        showWindow()
        return false
    }

    func application(_ application: NSApplication, open urls: [URL]) {
        guard let link = urls.lazy.compactMap({ SetupLink($0.absoluteString) }).first else { return }
        model.open(link)
        showWindow()
    }

    /// "Open in Express" in the Services menu of any app. The name and selector match
    /// `NSServices` in Info.plist.
    @objc(openInExpress:userData:error:)
    func openInExpress(_ pasteboard: NSPasteboard, userData: String, error: AutoreleasingUnsafeMutablePointer<NSString>) {
        let text = pasteboard.string(forType: .URL) ?? pasteboard.string(forType: .string) ?? ""
        Task { if await !model.openInExpress(text) { showWindow() } }
    }

    /// The only notification offers to turn SkyMux on.
    nonisolated func userNotificationCenter(
        _ center: UNUserNotificationCenter, didReceive response: UNNotificationResponse
    ) async {
        guard response.actionIdentifier == UNNotificationDefaultActionIdentifier else { return }
        await MainActor.run {
            if !model.session.isActive { model.turnOn() }
            showWindow()
        }
    }

    /// Covers Quit, Command-Q, logging out, restarting and shutting down.
    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        guard !isQuitting else { return .terminateLater }
        isQuitting = true
        Task {
            // If this ever hangs, quit anyway: the guardian then restores the settings.
            let limit = Task {
                try await Task.sleep(nanoseconds: 8_000_000_000)
                sender.reply(toApplicationShouldTerminate: true)
            }
            await model.shutDown()
            limit.cancel()
            sender.reply(toApplicationShouldTerminate: true)
        }
        return .terminateLater
    }

    private func showWindow() {
        if window == nil {
            let window = NSWindow(contentViewController: NSHostingController(rootView: RootView(model: model)))
            window.title = "SkyMux"
            window.styleMask = [.titled, .closable, .fullSizeContentView]
            window.titlebarAppearsTransparent = true
            window.titleVisibility = .hidden
            window.isReleasedWhenClosed = false
            window.delegate = self
            window.center()
            self.window = window
        }
        model.isVisible = true
        NSApp.activate(ignoringOtherApps: true)
        window?.makeKeyAndOrderFront(nil)
    }

    func windowWillClose(_ notification: Notification) {
        model.finishWelcome()
        model.isVisible = false
    }
}
