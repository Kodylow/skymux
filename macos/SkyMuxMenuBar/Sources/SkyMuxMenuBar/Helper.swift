import Darwin
import Foundation
import SkyMuxKit

/// Runs the bundled `skymux` command: the long-lived helper that carries traffic, and
/// the short `macos-proxy` commands that change and restore network settings.
@MainActor
final class Helper {
    private static let savedPidKey = "helperPid"

    private var process: Process?
    private var guardian: Process?
    /// Closing this end, on purpose or because the app died, makes the guardian restore
    /// the Mac's settings. It is held only to stay open.
    private var guardianInput: Pipe?
    private(set) var ports = HelperPorts()
    private(set) var lastError: String?

    /// Called when the helper stops without `stop()`.
    var onExit: () -> Void = {}

    static var executable: URL? {
        let bundled = Bundle.main.bundleURL.appendingPathComponent("Contents/MacOS/skymux").path
        // The others are for running with `swift run` during development.
        let candidates = [
            bundled,
            ProcessInfo.processInfo.environment["SKYMUX_BIN"],
            "/opt/homebrew/bin/skymux",
            "/usr/local/bin/skymux",
            NSHomeDirectory() + "/.cargo/bin/skymux",
        ]
        return candidates.compactMap { $0 }
            .first(where: FileManager.default.isExecutableFile)
            .map(URL.init(fileURLWithPath:))
    }

    /// Returns false when the helper is missing or could not be launched.
    func start(server: String?, secret: String?) async -> Bool {
        await stop()
        guard let executable = Self.executable else {
            lastError = "The skymux command was not found inside the app."
            return false
        }
        ports = .firstFree()

        let process = Process()
        process.executableURL = executable
        process.arguments = HelperLaunch.arguments(server: server, ports: ports)
        if let secret {
            process.environment = ProcessInfo.processInfo.environment
                .merging(["SKYMUX_AUTH_TOKEN": secret]) { $1 }
        }
        process.standardOutput = FileHandle.nullDevice
        let errors = Pipe()
        process.standardError = errors
        let tail = TextTail()
        // Read continuously: a full pipe would freeze the helper.
        errors.fileHandleForReading.readabilityHandler = { handle in
            let data = handle.availableData
            if data.isEmpty { handle.readabilityHandler = nil } else { tail.append(data) }
        }
        process.terminationHandler = { [weak self] ended in
            Task { @MainActor in
                // After `stop()` or a restart this is no longer the current helper.
                guard let self, self.process === ended else { return }
                self.process = nil
                self.lastError = tail.lastLine ?? "The helper stopped with code \(ended.terminationStatus)."
                self.stopGuardian()
                self.onExit()
            }
        }
        do {
            try process.run()
        } catch {
            lastError = error.localizedDescription
            return false
        }
        self.process = process
        UserDefaults.standard.set(Int(process.processIdentifier), forKey: Self.savedPidKey)
        startGuardian(executable, stopping: process.processIdentifier)
        return true
    }

    func stop() async {
        stopGuardian()
        guard let process else { return }
        self.process = nil
        process.terminate()
        // Wait for the ports to be free again, so a restart does not collide with itself.
        for _ in 0..<40 where process.isRunning {
            try? await Task.sleep(nanoseconds: 50_000_000)
        }
        if process.isRunning { kill(process.processIdentifier, SIGKILL) }
        UserDefaults.standard.removeObject(forKey: Self.savedPidKey)
    }

    func status() async -> HelperStatus? {
        guard process != nil else { return nil }
        var request = URLRequest(url: ports.statusURL)
        request.timeoutInterval = 3
        guard let (data, _) = try? await Self.local.data(for: request) else { return nil }
        return try? JSONDecoder().decode(HelperStatus.self, from: data)
    }

    func problemReport() async -> Data? {
        guard process != nil else { return nil }
        return try? await Self.local.data(from: ports.reportURL).0
    }

    /// Talks to the helper directly, whatever proxy the Mac is using.
    private static let local: URLSession = {
        let config = URLSessionConfiguration.ephemeral
        config.connectionProxyDictionary = [:]
        return URLSession(configuration: config)
    }()

    // MARK: Network settings

    /// Points the active network at SkyMux. Returns what went wrong, or nil.
    func useProxy() async -> String? {
        let url = ports.pacURL.absoluteString
        return await run(["macos-proxy", "on", "--pac-url", url]).error
    }

    /// Puts the Mac's own settings back. Safe to call at any time. `restored` is true
    /// when there was something to put back.
    @discardableResult
    func restoreProxy() async -> (restored: Bool, error: String?) {
        let result = await run(["macos-proxy", "off"])
        if let error = result.error { lastError = error }
        return (result.output.hasPrefix("Restored"), result.error)
    }

    /// Cleans up after a crash, a forced restart or a flat battery.
    func recover() async -> Bool {
        let restored = await restoreProxy().restored
        let pid = pid_t(UserDefaults.standard.integer(forKey: Self.savedPidKey))
        UserDefaults.standard.removeObject(forKey: Self.savedPidKey)
        // The number may belong to another program by now, so check before stopping it.
        if pid > 1, let executable = Self.executable, Self.path(of: pid) == executable.path {
            kill(pid, SIGTERM)
        }
        return restored
    }

    private static func path(of pid: pid_t) -> String? {
        var buffer = [CChar](repeating: 0, count: 4 * Int(MAXPATHLEN))
        guard proc_pidpath(pid, &buffer, UInt32(buffer.count)) > 0 else { return nil }
        return String(cString: buffer)
    }

    // MARK: Sharing

    /// The choice is kept by the command, so it also holds for `skymux connect` in Terminal, and
    /// a running helper follows it within seconds. Nil when the command could not say.
    func sharesLearning() async -> Bool? {
        HelperLaunch.sharing(in: await run(["share"]).output)
    }

    func shareLearning(_ on: Bool) async {
        if let error = await run(["share", on ? "on" : "off"]).error { lastError = error }
    }

    // MARK: Guardian

    private func startGuardian(_ executable: URL, stopping pid: pid_t) {
        let input = Pipe()
        let guardian = Process()
        guardian.executableURL = executable
        guardian.arguments = ["macos-proxy", "guard", "--stop-pid", "\(pid)"]
        guardian.standardInput = input
        guardian.standardOutput = FileHandle.nullDevice
        guardian.standardError = FileHandle.nullDevice
        guard (try? guardian.run()) != nil else { return }
        self.guardian = guardian
        guardianInput = input
    }

    /// Stopped by signal, before its input closes, so it cannot undo the next session.
    private func stopGuardian() {
        guard let guardian else { return }
        guardian.terminate()
        guardian.waitUntilExit()
        self.guardian = nil
        guardianInput = nil
    }

    // MARK: Short commands

    private func run(_ arguments: [String]) async -> (output: String, error: String?) {
        guard let executable = Self.executable else { return ("", "The skymux command is missing.") }
        return await withCheckedContinuation { continuation in
            // Off the main thread: networksetup can take a second and must not freeze the menu.
            DispatchQueue.global(qos: .userInitiated).async {
                let process = Process()
                let output = Pipe(), errors = Pipe()
                process.executableURL = executable
                process.arguments = arguments
                process.standardOutput = output
                process.standardError = errors
                do {
                    try process.run()
                } catch {
                    continuation.resume(returning: ("", error.localizedDescription))
                    return
                }
                // Both are a few lines, far below the size at which a pipe would block.
                let text = String(decoding: output.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
                let problem = String(decoding: errors.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
                process.waitUntilExit()
                let failed = process.terminationStatus != 0
                continuation.resume(returning: (text, failed ? problem : nil))
            }
        }
    }
}

/// Keeps the end of a stream of text. Written from a background queue.
private final class TextTail: @unchecked Sendable {
    private let lock = NSLock()
    private var data = Data()

    func append(_ more: Data) {
        lock.lock()
        defer { lock.unlock() }
        data = Data((data + more).suffix(4096))
    }

    var lastLine: String? {
        lock.lock()
        defer { lock.unlock() }
        return String(decoding: data, as: UTF8.self)
            .split(whereSeparator: \.isNewline).last.map(String.init)
    }
}
