import SwiftUI
import AppKit
import Foundation
import Security

// MARK: - Models

struct PoolStatus: Decodable {
    let live_carriers: Int
    let target_carriers: Int
    let avg_rtt_ms: Double
    let total_streams_opened: Int
    let blackhole_evictions: Int
    let hedged_failovers: Int
}

struct BillingStatusResponse: Decodable {
    let ok: Bool
    let active: Bool
    let plan_tier: String?
    let active_until_unix: Int64?
    let anon_id_prefix: String?
}

struct PairClaimResponse: Decodable {
    let ok: Bool
    let ws_path: String?
    let auth_token: String?
    let error: String?
}

enum ConnectionMode: String, CaseIterable {
    case direct = "direct"
    case relay = "relay"

    var label: String {
        switch self {
        case .direct: return "Direct (Free)"
        case .relay: return "Relay (8× Speed)"
        }
    }
}

enum RelaySourceTab: String, CaseIterable {
    case managed = "managed"
    case byo = "byo"
}

// MARK: - Keychain Helper (Zero plaintext tokens on disk)

enum KeychainStore {
    private static let service = "dev.skymux.menubar"

    static func save(_ value: String, account: String) {
        guard let data = value.data(using: .utf8) else { return }
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
        ]
        SecItemDelete(query as CFDictionary)
        var attrs = query
        attrs[kSecValueData as String] = data
        attrs[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlock
        SecItemAdd(attrs as CFDictionary, nil)
    }

    static func load(account: String) -> String? {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
            kSecReturnData as String: true,
            kSecMatchLimit as String: kSecMatchLimitOne,
        ]
        var result: AnyObject?
        guard SecItemCopyMatching(query as CFDictionary, &result) == errSecSuccess,
              let data = result as? Data,
              let str = String(data: data, encoding: .utf8),
              !str.isEmpty else {
            return nil
        }
        return str
    }

    static func delete(account: String) {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
        ]
        SecItemDelete(query as CFDictionary)
    }

    static func generateAnonCode() -> String {
        var bytes = [UInt8](repeating: 0, count: 16)
        _ = SecRandomCopyBytes(kSecRandomDefault, bytes.count, &bytes)
        let hex = bytes.map { String(format: "%02X", $0) }.joined()
        var groups: [String] = []
        var idx = hex.startIndex
        while idx < hex.endIndex {
            let next = hex.index(idx, offsetBy: 4, limitedBy: hex.endIndex) ?? hex.endIndex
            groups.append(String(hex[idx..<next]))
            idx = next
        }
        return "SKYMUX-" + groups.joined(separator: "-")
    }
}

// MARK: - Controller

@MainActor
final class SkyMuxController: ObservableObject {
    static let defaultRelayHost = "skymux.replit.app"
    static let defaultRelayURL = "wss://skymux.replit.app/mux"
    static let appVersion = "0.6.7"

    @Published var running = false
    @Published var connecting = false
    @Published var proxyEnabled = false
    @Published var status: PoolStatus?
    @Published var lastError: String?
    @Published var infoBanner: String?

    @Published var showSetupSheet = false
    @Published var sourceTab: RelaySourceTab = .managed
    @Published var turboPromptDismissed = false

    // Managed zero-PII pass state
    @Published var passActive = false
    @Published var passTier: String = "free"
    @Published var passExpiresUnix: Int64?
    @Published var awaitingCheckout = false
    @Published var manualAnonCodeInput: String = ""

    // BYO Relay 6-digit pairing state
    @Published var pairCodeInput: String = ""
    @Published var customRelayHost: String = SkyMuxController.defaultRelayHost
    @Published var isClaimingPair = false

    // Live A/B speed test & binary discovery
    @Published var speedTestResult: String?
    @Published var isRunningSpeedTest = false
    @Published var detectedBinaryPath: String?

    @AppStorage("connectionMode") var modeRaw: String = ConnectionMode.direct.rawValue
    @AppStorage("relayUrl") var relayUrl: String = ""
    @AppStorage("relayHost") var relayHost: String = SkyMuxController.defaultRelayHost
    @AppStorage("autoSystemProxy") var autoSystemProxy: Bool = true
    @AppStorage("customBinaryPath") var customBinaryPath: String = ""

    private var daemon: Process?
    private var pollTimer: Timer?
    private var checkoutTimer: Timer?

    var mode: ConnectionMode {
        get { ConnectionMode(rawValue: modeRaw) ?? .direct }
        set { modeRaw = newValue.rawValue; objectWillChange.send() }
    }

    var hasConfiguredRelay: Bool {
        !relayUrl.isEmpty && (KeychainStore.load(account: "relay_auth_token") != nil)
    }

    var isUsingDefaultManagedRelay: Bool {
        relayUrl.contains(Self.defaultRelayHost) &&
        (KeychainStore.load(account: "relay_auth_token")?.uppercased().hasPrefix("SKYMUX-") == true)
    }

    var shouldSuggestTurboBoost: Bool {
        guard running, mode == .direct, !turboPromptDismissed, let s = status else { return false }
        return s.avg_rtt_ms >= 350.0 || s.hedged_failovers >= 3 || s.blackhole_evictions >= 1
    }

    var turboSuggestReason: String {
        guard let s = status else { return "Slow satellite link detected" }
        if s.avg_rtt_ms >= 350.0 {
            return String(format: "High satellite latency detected (%.0f ms RTT)", s.avg_rtt_ms)
        }
        return "Stalled sockets detected (\(s.hedged_failovers) hedged saves)"
    }

    var passTimeRemainingText: String? {
        guard passActive, let exp = passExpiresUnix else { return nil }
        let rem = Int(exp) - Int(Date().timeIntervalSince1970)
        if rem <= 0 { return "Expired" }
        let hours = rem / 3600
        let mins = (rem % 3600) / 60
        if hours >= 24 {
            return "\(hours / 24)d \(hours % 24)h left"
        }
        return "\(hours)h \(mins)m left"
    }

    init() {
        detectedBinaryPath = discoverSkyMuxBinary()
        pollTimer = Timer.scheduledTimer(withTimeInterval: 1.5, repeats: true) { [weak self] _ in
            Task { @MainActor in
                await self?.pollStatus()
            }
        }
        Task {
            await refreshStoredPassStatus()
        }
    }

    func discoverSkyMuxBinary() -> String? {
        let bundled = Bundle.main.bundleURL
            .appendingPathComponent("Contents/MacOS/skymux")
            .path
        let candidates = [
            bundled,
            customBinaryPath,
            "/opt/homebrew/bin/skymux",
            "/usr/local/bin/skymux",
            NSHomeDirectory() + "/.cargo/bin/skymux",
            NSHomeDirectory() + "/bin/skymux",
            FileManager.default.currentDirectoryPath + "/bin/skymux",
        ].filter { !$0.isEmpty }
        for path in candidates {
            if FileManager.default.isExecutableFile(atPath: path) {
                return path
            }
        }
        return nil
    }

    func selectMode(_ newMode: ConnectionMode) {
        if newMode == .relay && !hasConfiguredRelay {
            showSetupSheet = true
            infoBanner = "Pick Managed Relay ($4.99 · Zero-PII) or Bring Your Own Relay (Free) to unlock 8× speed."
            return
        }
        let wasRunning = running
        mode = newMode
        if wasRunning {
            stop()
            start()
        }
    }

    func toggleAccelerator() {
        if running || connecting {
            stop()
        } else {
            start()
        }
    }

    func start() {
        lastError = nil
        infoBanner = nil
        guard let bin = discoverSkyMuxBinary() else {
            detectedBinaryPath = nil
            lastError = "SkyMux CLI binary not found. Install via cargo or place `skymux` in /usr/local/bin."
            return
        }
        detectedBinaryPath = bin

        if mode == .relay && !hasConfiguredRelay {
            showSetupSheet = true
            lastError = "Configure Managed Relay or Bring Your Own Relay first — or switch to Direct (Free)."
            return
        }

        connecting = true
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: bin)
        var env = ProcessInfo.processInfo.environment

        if mode == .direct {
            proc.arguments = [
                "direct",
                "--socks-listen", "127.0.0.1:1080",
                "--http-listen", "127.0.0.1:8080",
                "--control-listen", "127.0.0.1:19840",
            ]
        } else {
            guard let token = KeychainStore.load(account: "relay_auth_token") else {
                connecting = false
                lastError = "Missing relay token in macOS Keychain."
                return
            }
            // Pass token via environment variable so it is NEVER visible in `ps aux` arguments.
            env["SKYMUX_AUTH_TOKEN"] = token
            proc.arguments = [
                "client",
                "--relay", relayUrl,
                "--carriers", "8",
                "--socks-listen", "127.0.0.1:1080",
                "--http-listen", "127.0.0.1:8080",
                "--control-listen", "127.0.0.1:19840",
            ]
        }
        proc.environment = env

        let stderrPipe = Pipe()
        proc.standardError = stderrPipe
        proc.terminationHandler = { [weak self] p in
            let errData = stderrPipe.fileHandleForReading.readDataToEndOfFile()
            let errText = String(data: errData, encoding: .utf8)?
                .trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            Task { @MainActor in
                guard let self else { return }
                if self.running || self.connecting {
                    self.running = false
                    self.connecting = false
                    self.status = nil
                    if p.terminationStatus != 0 {
                        let snippet = errText.split(separator: "\n").last.map(String.init) ?? "exited with code \(p.terminationStatus)"
                        if snippet.contains("401") || snippet.lowercased().contains("unauthorized") {
                            self.passActive = false
                            self.lastError = "Relay token rejected or Flight Pass expired. Renew or re-pair below."
                            self.showSetupSheet = true
                        } else {
                            self.lastError = "SkyMux stopped: \(snippet)"
                        }
                    }
                    if self.proxyEnabled {
                        self.runProxyCommand("off")
                        self.proxyEnabled = false
                    }
                }
            }
        }

        do {
            try proc.run()
            daemon = proc
            running = true
            connecting = false
            if autoSystemProxy {
                runProxyCommand("on")
                proxyEnabled = true
            }
        } catch {
            connecting = false
            lastError = "Failed to launch skymux: \(error.localizedDescription)"
        }
    }

    func stop() {
        if proxyEnabled {
            runProxyCommand("off")
            proxyEnabled = false
        }
        daemon?.terminate()
        daemon = nil
        running = false
        connecting = false
        status = nil
    }

    func repairProxy() {
        runProxyCommand("off")
        proxyEnabled = false
        infoBanner = "Restored pre-SkyMux macOS system proxy settings."
    }

    private func runProxyCommand(_ action: String) {
        guard let bin = discoverSkyMuxBinary() else { return }
        let p = Process()
        p.executableURL = URL(fileURLWithPath: bin)
        p.arguments = ["macos-proxy", action]
        do {
            try p.run()
            p.waitUntilExit()
            if p.terminationStatus != 0 {
                lastError = "macos-proxy \(action) exited with \(p.terminationStatus)"
            }
        } catch {
            lastError = "macos-proxy \(action) failed: \(error.localizedDescription)"
        }
    }

    private func pollStatus() async {
        guard running, let url = URL(string: "http://127.0.0.1:19840/status") else { return }
        do {
            let (data, _) = try await URLSession.shared.data(from: url)
            status = try JSONDecoder().decode(PoolStatus.self, from: data)
        } catch {
            // Daemon may still be warming up
        }
    }

    // MARK: - Zero-PII Anonymous Checkout & Auto-Activation (Zero Copy-Paste!)

    func openZeroPiiCheckout() {
        lastError = nil
        let pendingCode = KeychainStore.load(account: "pending_anon_code") ?? {
            let fresh = KeychainStore.generateAnonCode()
            KeychainStore.save(fresh, account: "pending_anon_code")
            return fresh
        }()
        // Pass code in URL fragment (#code=...) so it NEVER touches server HTTP logs!
        let encoded = pendingCode.addingPercentEncoding(withAllowedCharacters: .urlQueryAllowed) ?? pendingCode
        if let url = URL(string: "https://\(Self.defaultRelayHost)/pricing#code=\(encoded)") {
            NSWorkspace.shared.open(url)
        }
        awaitingCheckout = true
        infoBanner = "Complete checkout in your browser — SkyMux Mac will auto-activate the moment payment clears."
        startCheckoutAutoPoller(code: pendingCode)
    }

    private func startCheckoutAutoPoller(code: String) {
        checkoutTimer?.invalidate()
        var attempts = 0
        checkoutTimer = Timer.scheduledTimer(withTimeInterval: 3.0, repeats: true) { [weak self] t in
            attempts += 1
            if attempts > 120 { // Stop after 6 minutes
                t.invalidate()
                Task { @MainActor in self?.awaitingCheckout = false }
                return
            }
            Task { @MainActor in
                guard let self else { return }
                let activated = await self.verifyAndActivateAnonCode(code, silentIfInactive: true)
                if activated {
                    t.invalidate()
                    self.awaitingCheckout = false
                    KeychainStore.delete(account: "pending_anon_code")
                }
            }
        }
    }

    func refreshStoredPassStatus() async {
        if let pending = KeychainStore.load(account: "pending_anon_code") {
            let activated = await verifyAndActivateAnonCode(pending, silentIfInactive: true)
            if activated {
                KeychainStore.delete(account: "pending_anon_code")
                return
            }
        }
        if let token = KeychainStore.load(account: "relay_auth_token"),
           token.uppercased().hasPrefix("SKYMUX-") {
            _ = await verifyAndActivateAnonCode(token, silentIfInactive: true, autoConnect: false)
        }
    }

    @discardableResult
    func verifyAndActivateAnonCode(
        _ rawCode: String,
        silentIfInactive: Bool = false,
        autoConnect: Bool = true
    ) async -> Bool {
        let code = rawCode.trimmingCharacters(in: .whitespacesAndNewlines)
        guard code.uppercased().hasPrefix("SKYMUX-"), code.count >= 16 else {
            if !silentIfInactive {
                lastError = "Enter a valid SKYMUX-... anonymous code."
            }
            return false
        }
        guard let url = URL(string: "https://\(Self.defaultRelayHost)/api/billing/status") else { return false }
        var req = URLRequest(url: url)
        req.httpMethod = "GET"
        req.timeoutInterval = 10
        req.setValue(code, forHTTPHeaderField: "X-SkyMux-Account")

        do {
            let (data, _) = try await URLSession.shared.data(for: req)
            let resp = try JSONDecoder().decode(BillingStatusResponse.self, from: data)
            if resp.ok && resp.active {
                passActive = true
                passTier = resp.plan_tier ?? "flight_pass"
                passExpiresUnix = resp.active_until_unix
                KeychainStore.save(code, account: "relay_auth_token")
                relayUrl = Self.defaultRelayURL
                relayHost = Self.defaultRelayHost
                mode = .relay
                showSetupSheet = false
                lastError = nil
                infoBanner = "Default Relay activated (\(passTier.uppercased())) · Zero PII stored."
                if autoConnect {
                    stop()
                    start()
                }
                return true
            } else if !silentIfInactive {
                passActive = false
                lastError = "Code recognized (FREE) — finish payment on /pricing to activate."
            }
        } catch {
            if !silentIfInactive {
                lastError = "Could not verify pass: \(error.localizedDescription)"
            }
        }
        return false
    }

    // MARK: - Bring Your Own Relay (6-Digit One-Time Pairing)

    func claimSixDigitPairCode() async {
        let digits = pairCodeInput.filter(\.isNumber)
        guard digits.count == 6 else {
            lastError = "Enter all 6 digits from `skymux pair-code`."
            return
        }
        let host = customRelayHost
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .replacingOccurrences(of: "https://", with: "")
            .replacingOccurrences(of: "wss://", with: "")
            .trimmingCharacters(in: CharacterSet(charactersIn: "/"))
        guard !host.isEmpty, let url = URL(string: "https://\(host)/pair/claim") else {
            lastError = "Enter a valid relay hostname."
            return
        }

        isClaimingPair = true
        lastError = nil
        defer { isClaimingPair = false }

        var req = URLRequest(url: url)
        req.httpMethod = "POST"
        req.timeoutInterval = 10
        req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        req.httpBody = try? JSONSerialization.data(withJSONObject: ["code": digits])

        do {
            let (data, _) = try await URLSession.shared.data(for: req)
            let resp = try JSONDecoder().decode(PairClaimResponse.self, from: data)
            if resp.ok, let token = resp.auth_token, !token.isEmpty {
                let wsPath = (resp.ws_path?.isEmpty == false) ? resp.ws_path! : "/mux"
                KeychainStore.save(token, account: "relay_auth_token")
                relayUrl = "wss://\(host)\(wsPath)"
                relayHost = host
                pairCodeInput = ""
                mode = .relay
                showSetupSheet = false
                infoBanner = "Paired with \(host) (Free Self-Hosted Relay)!"
                stop()
                start()
            } else {
                lastError = resp.error ?? "Invalid or expired 6-digit pairing code."
            }
        } catch {
            lastError = "Pairing failed: \(error.localizedDescription)"
        }
    }

    // MARK: - Live A/B Latency Probe

    func runQuickLatencyProbe() async {
        isRunningSpeedTest = true
        speedTestResult = "Measuring direct vs accelerated RTT..."
        defer { isRunningSpeedTest = false }

        let target = URL(string: "https://1.1.1.1/cdn-cgi/trace")!
        let directMs = await measureHeadLatencyMs(url: target, useLocalProxy: false)
        let accelMs = running ? await measureHeadLatencyMs(url: target, useLocalProxy: true) : nil

        if let d = directMs, let a = accelMs {
            let speedup = d / max(a, 1)
            speedTestResult = String(format: "Direct: %.0f ms  ·  SkyMux: %.0f ms (%.1f× faster)", d, a, speedup)
        } else if let d = directMs {
            speedTestResult = String(format: "Direct: %.0f ms (connect SkyMux to compare)", d)
        } else {
            speedTestResult = "Probe timed out — check cabin Wi-Fi connection."
        }
    }

    private func measureHeadLatencyMs(url: URL, useLocalProxy: Bool) async -> Double? {
        let cfg = URLSessionConfiguration.ephemeral
        cfg.timeoutIntervalForRequest = 8
        if useLocalProxy {
            cfg.connectionProxyDictionary = [
                kCFNetworkProxiesHTTPEnable as String: 1,
                kCFNetworkProxiesHTTPProxy as String: "127.0.0.1",
                kCFNetworkProxiesHTTPPort as String: 8080,
                kCFNetworkProxiesHTTPSEnable as String: 1,
                kCFNetworkProxiesHTTPSProxy as String: "127.0.0.1",
                kCFNetworkProxiesHTTPSPort as String: 8080,
            ]
        }
        let session = URLSession(configuration: cfg)
        var req = URLRequest(url: url)
        req.httpMethod = "HEAD"
        let start = CFAbsoluteTimeGetCurrent()
        do {
            _ = try await session.data(for: req)
            return (CFAbsoluteTimeGetCurrent() - start) * 1000.0
        } catch {
            return nil
        }
    }
}

// MARK: - Flagship Menu Bar UI

@main
struct SkyMuxMenuBarApp: App {
    @StateObject private var ctrl = SkyMuxController()

    var body: some Scene {
        MenuBarExtra {
            SkyMuxPopoverView(ctrl: ctrl)
        } label: {
            HStack(spacing: 4) {
                Image(systemName: ctrl.running ? "airplane.circle.fill" : "airplane")
                if ctrl.running, let s = ctrl.status {
                    Text("\(s.live_carriers)/\(s.target_carriers)")
                        .font(.caption2.monospacedDigit())
                }
            }
        }
        .menuBarExtraStyle(.window)
    }
}

struct SkyMuxPopoverView: View {
    @ObservedObject var ctrl: SkyMuxController

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                headerBar
                heroSwitchCard
                turboBoostToggleCard

                if ctrl.shouldSuggestTurboBoost {
                    smartTurboSuggestBanner
                }

                if ctrl.running {
                    liveTelemetryCard
                }

                if let banner = ctrl.infoBanner {
                    HStack(spacing: 8) {
                        Image(systemName: "checkmark.seal.fill")
                            .foregroundStyle(.green)
                        Text(banner)
                            .font(.caption)
                            .foregroundStyle(.primary)
                    }
                    .padding(10)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(Color.green.opacity(0.12), in: RoundedRectangle(cornerRadius: 10))
                }

                if let err = ctrl.lastError {
                    HStack(spacing: 8) {
                        Image(systemName: "exclamationmark.triangle.fill")
                            .foregroundStyle(.red)
                        Text(err)
                            .font(.caption)
                            .foregroundStyle(.red)
                    }
                    .padding(10)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(Color.red.opacity(0.12), in: RoundedRectangle(cornerRadius: 10))
                }

                if ctrl.showSetupSheet {
                    relaySetupCard
                }

                footerControls
            }
            .padding(16)
        }
        .frame(width: 360)
        .frame(maxHeight: 620)
    }

    // MARK: Header

    private var headerBar: some View {
        HStack {
            HStack(spacing: 8) {
                Image(systemName: "airplane.departure")
                    .font(.title3.bold())
                    .foregroundStyle(ctrl.running ? .blue : .secondary)
                VStack(alignment: .leading, spacing: 1) {
                    Text("SkyMux")
                        .font(.headline.bold())
                    Text(ctrl.isUsingDefaultManagedRelay
                         ? (ctrl.passTimeRemainingText.map { "Default Relay · \($0)" } ?? "Default Relay")
                         : (ctrl.hasConfiguredRelay ? "Relay: \(ctrl.relayHost)" : "Zero-PII Cabin Wi-Fi Accelerator"))
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
            }
            Spacer()
            Button {
                withAnimation(.easeInOut(duration: 0.18)) {
                    ctrl.showSetupSheet.toggle()
                }
            } label: {
                Text(ctrl.hasConfiguredRelay ? "● Relay" : "+ Relay")
                    .font(.caption.bold())
                    .padding(.horizontal, 10)
                    .padding(.vertical, 5)
                    .background(
                        ctrl.hasConfiguredRelay ? Color.green.opacity(0.16) : Color.blue.opacity(0.16),
                        in: Capsule()
                    )
                    .foregroundStyle(ctrl.hasConfiguredRelay ? .green : .blue)
            }
            .buttonStyle(.plain)
        }
    }

    // MARK: WARP-Style Hero Switch

    private var heroSwitchCard: some View {
        VStack(spacing: 12) {
            Button {
                ctrl.toggleAccelerator()
            } label: {
                ZStack(alignment: ctrl.running ? .trailing : .leading) {
                    Capsule()
                        .fill(ctrl.running
                              ? (ctrl.mode == .relay ? Color.blue : Color.green)
                              : Color.secondary.opacity(0.25))
                        .frame(width: 112, height: 54)
                        .overlay(
                            Capsule()
                                .strokeBorder(Color.white.opacity(0.15), lineWidth: 1)
                        )
                    Circle()
                        .fill(.white)
                        .frame(width: 44, height: 44)
                        .shadow(color: .black.opacity(0.25), radius: 4, y: 2)
                        .padding(5)
                }
                .animation(.spring(response: 0.28, dampingFraction: 0.78), value: ctrl.running)
            }
            .buttonStyle(.plain)
            .keyboardShortcut("s")

            VStack(spacing: 3) {
                Text(ctrl.running
                     ? (ctrl.mode == .relay ? "8× Turbo Boost Active" : "Accelerated · Direct Mode")
                     : "Tap to Accelerate")
                    .font(.title3.bold())
                Text(ctrl.running
                     ? (ctrl.mode == .relay
                        ? "8 parallel carriers active · macOS Proxy ready"
                        : "Standalone Direct Mode · No server required")
                     : "Works standalone in Direct Mode (free, zero setup)")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .multilineTextAlignment(.center)
            }

            HStack(spacing: 6) {
                trustPill("Zero-PII")
                trustPill("Pure Rust")
                trustPill("Blackhole Shield")
            }
        }
        .padding(.vertical, 16)
        .padding(.horizontal, 12)
        .frame(maxWidth: .infinity)
        .background(Color.primary.opacity(0.05), in: RoundedRectangle(cornerRadius: 14))
    }

    private func trustPill(_ text: String) -> some View {
        Text(text)
            .font(.system(size: 10, weight: .semibold))
            .foregroundStyle(.secondary)
            .padding(.horizontal, 8)
            .padding(.vertical, 3)
            .background(Color.primary.opacity(0.06), in: Capsule())
    }

    // MARK: Optional 8× Turbo Boost Toggle (Direct-First UX)

    private var turboBoostToggleCard: some View {
        HStack(spacing: 10) {
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 5) {
                    Text("⚡ 8× Turbo Boost")
                        .font(.caption.bold())
                    Text(ctrl.mode == .relay ? "ON" : "OPTIONAL")
                        .font(.system(size: 9, weight: .bold))
                        .padding(.horizontal, 6)
                        .padding(.vertical, 2)
                        .background(
                            ctrl.mode == .relay ? Color.blue.opacity(0.22) : Color.primary.opacity(0.08),
                            in: Capsule()
                        )
                        .foregroundStyle(ctrl.mode == .relay ? .blue : .secondary)
                }
                Text(ctrl.mode == .relay
                     ? "Striping traffic across 8 parallel carriers"
                     : "Optional relay to beat airline per-flow caps & blackholes")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
            }
            Spacer()
            Toggle("", isOn: Binding(
                get: { ctrl.mode == .relay },
                set: { wantTurbo in
                    ctrl.selectMode(wantTurbo ? .relay : .direct)
                }
            ))
            .labelsHidden()
            .toggleStyle(.switch)
            .controlSize(.small)
        }
        .padding(11)
        .background(
            ctrl.mode == .relay ? Color.blue.opacity(0.10) : Color.primary.opacity(0.04),
            in: RoundedRectangle(cornerRadius: 12)
        )
        .overlay(
            RoundedRectangle(cornerRadius: 12)
                .strokeBorder(ctrl.mode == .relay ? Color.blue.opacity(0.45) : Color.clear, lineWidth: 1)
        )
    }

    // MARK: Smart Auto-Suggest Banner (Only appears when Direct Mode sees satellite lag/stalls)

    private var smartTurboSuggestBanner: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("🛰 \(ctrl.turboSuggestReason)")
                .font(.caption.bold())
                .foregroundStyle(.orange)
            Text("Enable 8× Turbo Boost to stripe across 8 parallel carriers and bypass cabin Wi-Fi per-flow throttling.")
                .font(.caption2)
                .foregroundStyle(.secondary)
            HStack(spacing: 8) {
                Button("⚡ Enable 8× Turbo Boost") {
                    ctrl.selectMode(.relay)
                }
                .font(.caption2.bold())
                .padding(.horizontal, 10)
                .padding(.vertical, 5)
                .background(Color.blue, in: RoundedRectangle(cornerRadius: 7))
                .foregroundStyle(.white)
                .buttonStyle(.plain)

                Button("Dismiss") {
                    ctrl.turboPromptDismissed = true
                }
                .font(.caption2)
                .foregroundStyle(.secondary)
                .buttonStyle(.plain)
            }
        }
        .padding(11)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color.orange.opacity(0.12), in: RoundedRectangle(cornerRadius: 11))
        .overlay(
            RoundedRectangle(cornerRadius: 11)
                .strokeBorder(Color.orange.opacity(0.35), lineWidth: 1)
        )
    }

    // MARK: Live 8-Carrier Telemetry Card

    private var liveTelemetryCard: some View {
        VStack(alignment: .leading, spacing: 10) {
            if let s = ctrl.status {
                HStack(spacing: 6) {
                    ForEach(0..<max(s.target_carriers, 1), id: \.self) { i in
                        Circle()
                            .fill(i < s.live_carriers ? Color.green : Color.orange.opacity(0.4))
                            .frame(width: 9, height: 9)
                    }
                    Spacer()
                    Text("\(s.live_carriers)/\(s.target_carriers) carriers")
                        .font(.caption.monospacedDigit().bold())
                        .foregroundStyle(.green)
                }

                HStack {
                    metricBox("RTT", String(format: "%.0f ms", s.avg_rtt_ms))
                    metricBox("Streams", "\(s.total_streams_opened)")
                    metricBox("Evicted", "\(s.blackhole_evictions)")
                    metricBox("Raced", "\(s.hedged_failovers)")
                }
            } else {
                Text("Warming up carriers...")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }

            Button {
                Task { await ctrl.runQuickLatencyProbe() }
            } label: {
                HStack {
                    Image(systemName: "bolt.fill")
                    Text(ctrl.isRunningSpeedTest ? "Running A/B Probe..." : "Run Live A/B Speed Test")
                }
                .font(.caption.bold())
                .frame(maxWidth: .infinity)
                .padding(.vertical, 7)
                .background(Color.primary.opacity(0.08), in: RoundedRectangle(cornerRadius: 8))
            }
            .buttonStyle(.plain)
            .disabled(ctrl.isRunningSpeedTest)

            if let res = ctrl.speedTestResult {
                Text(res)
                    .font(.caption2.monospaced())
                    .foregroundStyle(.blue)
            }
        }
        .padding(12)
        .background(Color.primary.opacity(0.05), in: RoundedRectangle(cornerRadius: 12))
    }

    private func metricBox(_ label: String, _ value: String) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(label)
                .font(.system(size: 10))
                .foregroundStyle(.secondary)
            Text(value)
                .font(.caption.monospacedDigit().bold())
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    // MARK: Phantom-Style 2-Card Relay Setup Sheet

    private var relaySetupCard: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Choose Your 8× Speed Relay")
                .font(.subheadline.bold())

            HStack(spacing: 8) {
                sourceCardButton(
                    title: "⚡ Managed Relay",
                    subtitle: "$4.99 · Zero-PII",
                    selected: ctrl.sourceTab == .managed,
                    accent: .blue
                ) { ctrl.sourceTab = .managed }

                sourceCardButton(
                    title: "🛠 Bring Your Own",
                    subtitle: "Free Forever",
                    selected: ctrl.sourceTab == .byo,
                    accent: .green
                ) { ctrl.sourceTab = .byo }
            }

            if ctrl.sourceTab == .managed {
                VStack(alignment: .leading, spacing: 10) {
                    Text("Instant 8-carrier relay on \(SkyMuxController.defaultRelayHost) with zero email or account. Pay anonymously — this app auto-activates when Stripe clears.")
                        .font(.caption)
                        .foregroundStyle(.secondary)

                    Button {
                        ctrl.openZeroPiiCheckout()
                    } label: {
                        HStack {
                            Spacer()
                            Text(ctrl.awaitingCheckout ? "Waiting for Stripe Confirmation..." : "Get 24h Flight Pass ($4.99) →")
                                .font(.callout.bold())
                            Spacer()
                        }
                        .padding(.vertical, 9)
                        .background(Color.blue, in: RoundedRectangle(cornerRadius: 10))
                        .foregroundStyle(.white)
                    }
                    .buttonStyle(.plain)

                    Divider()

                    Text("Already have an anonymous code?")
                        .font(.caption2.bold())
                        .foregroundStyle(.secondary)

                    HStack(spacing: 6) {
                        TextField("SKYMUX-XXXX-XXXX-...", text: $ctrl.manualAnonCodeInput)
                            .textFieldStyle(.roundedBorder)
                            .font(.caption.monospaced())
                        Button("Paste") {
                            if let clip = NSPasteboard.general.string(forType: .string)?.trimmingCharacters(in: .whitespacesAndNewlines) {
                                ctrl.manualAnonCodeInput = clip
                                if clip.uppercased().hasPrefix("SKYMUX-") {
                                    Task { await ctrl.verifyAndActivateAnonCode(clip) }
                                }
                            }
                        }
                        .font(.caption.bold())
                    }

                    Button {
                        Task { await ctrl.verifyAndActivateAnonCode(ctrl.manualAnonCodeInput) }
                    } label: {
                        Text("Activate & Connect Default Relay")
                            .font(.caption.bold())
                            .frame(maxWidth: .infinity)
                            .padding(.vertical, 8)
                            .background(Color.green, in: RoundedRectangle(cornerRadius: 9))
                            .foregroundStyle(.white)
                    }
                    .buttonStyle(.plain)
                }
            } else {
                VStack(alignment: .leading, spacing: 10) {
                    Text("Run `skymux relay-ws` on your own VPS or Replit for free, then run `skymux pair-code` and enter the 6 digits below.")
                        .font(.caption)
                        .foregroundStyle(.secondary)

                    TextField("482-917", text: $ctrl.pairCodeInput)
                        .textFieldStyle(.roundedBorder)
                        .font(.title3.monospaced())
                        .multilineTextAlignment(.center)

                    TextField("Relay Host (e.g. my-relay.example.com)", text: $ctrl.customRelayHost)
                        .textFieldStyle(.roundedBorder)
                        .font(.caption.monospaced())

                    Button {
                        Task { await ctrl.claimSixDigitPairCode() }
                    } label: {
                        Text(ctrl.isClaimingPair ? "Pairing..." : "Pair & Connect (Free)")
                            .font(.caption.bold())
                            .frame(maxWidth: .infinity)
                            .padding(.vertical, 8)
                            .background(Color.green, in: RoundedRectangle(cornerRadius: 9))
                            .foregroundStyle(.white)
                    }
                    .buttonStyle(.plain)
                    .disabled(ctrl.isClaimingPair)
                }
            }
        }
        .padding(12)
        .background(Color.primary.opacity(0.05), in: RoundedRectangle(cornerRadius: 12))
    }

    private func sourceCardButton(
        title: String,
        subtitle: String,
        selected: Bool,
        accent: Color,
        action: @escaping () -> Void
    ) -> some View {
        Button(action: action) {
            VStack(spacing: 2) {
                Text(title)
                    .font(.caption.bold())
                Text(subtitle)
                    .font(.caption2)
                    .foregroundStyle(selected ? accent : .secondary)
            }
            .frame(maxWidth: .infinity)
            .padding(.vertical, 8)
            .background(selected ? accent.opacity(0.16) : Color.primary.opacity(0.04), in: RoundedRectangle(cornerRadius: 10))
            .overlay(
                RoundedRectangle(cornerRadius: 10)
                    .strokeBorder(selected ? accent : Color.clear, lineWidth: 1)
            )
        }
        .buttonStyle(.plain)
    }

    // MARK: Footer

    private var footerControls: some View {
        VStack(alignment: .leading, spacing: 8) {
            Toggle("Auto-configure macOS System Proxy", isOn: $ctrl.autoSystemProxy)
                .font(.caption)

            HStack {
                Button("Repair Proxy") {
                    ctrl.repairProxy()
                }
                .font(.caption)

                Spacer()

                Button("Pricing & Plans") {
                    ctrl.openZeroPiiCheckout()
                }
                .font(.caption)

                Spacer()

                Button("Quit") {
                    ctrl.stop()
                    NSApplication.shared.terminate(nil)
                }
                .font(.caption)
                .keyboardShortcut("q")
            }
        }
        .padding(.top, 4)
    }
}
