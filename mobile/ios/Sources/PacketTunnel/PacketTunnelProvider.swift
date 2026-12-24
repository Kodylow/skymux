import Network
import NetworkExtension
import Foundation
import SkyMuxFFI

/// iOS NetworkExtension tunnel provider that embeds the Rust `libskymux_ffi.a` XCFramework
/// and configures NEProxySettings so Safari and iOS apps route through 127.0.0.1:8080
/// while automatically bypassing airline Wi-Fi captive portals.
///
/// Security defaults:
/// - The local TLS-terminating 1-RTT Edge listener (`accel_listen`) is omitted unless
///   explicitly enabled by user preference (`edge_enabled == true`).
/// - Plaintext `ws://` relay URLs and missing/malformed required fields are rejected
///   before starting the embedded engine.
/// - Relay auth tokens are loaded exclusively from iOS Keychain; plaintext `auth_token`
///   values in `providerConfiguration` or `UserDefaults` are rejected.
/// - Status is answered over `handleAppMessage`, so no control port is opened on the phone.
final class PacketTunnelProvider: NEPacketTunnelProvider {
    private let messageQueue = DispatchQueue(
        label: "dev.skymux.PacketTunnel.messages",
        qos: .userInitiated,
        attributes: .concurrent
    )
    /// Handles choices about sharing one at a time, so that the last one wins.
    private let sharingQueue = DispatchQueue(label: "dev.skymux.PacketTunnel.sharing", qos: .userInitiated)
    private var pathMonitor: NWPathMonitor?
    private var store: SkyMuxCredentialStore?
    private var started: Date?

    /// Only this extension can read the folder, so nothing else learns which pages are in it.
    private static let savedPagesDir = FileManager.default
        .urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
        .appendingPathComponent("pages", isDirectory: true).path

    /// What the relay has learned about the fastest settings.
    private static let lessonFile = FileManager.default
        .urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
        .appendingPathComponent("lesson").path

    override func startTunnel(options: [String: NSObject]?, completionHandler: @escaping (Error?) -> Void) {
        let cfg = (protocolConfiguration as? NETunnelProviderProtocol)?.providerConfiguration ?? [:]
        let store = SkyMuxCredentialStore(
            appGroupIdentifier: Self.trimmed(cfg["app_group"]),
            keychainAccessGroup: Self.trimmed(cfg["keychain_access_group"])
        )

        self.store = store

        do {
            try startEngine(payload: enginePayload(providerConfiguration: cfg, store: store))
        } catch {
            store.recordTunnelFailure(error)
            completionHandler((error as? SkyMuxConfigError)?.asNSError() ?? error)
            return
        }

        setTunnelNetworkSettings(Self.networkSettings()) { [weak self] error in
            if let error = error {
                skymux_stop()
                store.recordTunnelFailure(error)
            } else {
                self?.started = Date()
                self?.watchNetwork()
            }
            completionHandler(error)
        }
    }

    override func stopTunnel(with reason: NEProviderStopReason, completionHandler: @escaping () -> Void) {
        pathMonitor?.cancel()
        pathMonitor = nil
        if let started = started,
           let trip = SkyMuxTrip(started: started, ended: Date(), status: Self.takeString(skymux_status_json())) {
            store?.recordTrip(trip)
        }
        started = nil
        skymux_stop()
        completionHandler()
    }

    override func wake() {
        skymux_network_event(SkyMuxNetworkEvent.usableAgain.rawValue)
    }

    /// Tell the engine about network changes, so it recovers at once and not after a timeout.
    private func watchNetwork() {
        var tracker = SkyMuxNetworkTracker()
        let monitor = NWPathMonitor()
        monitor.pathUpdateHandler = { path in
            // Low Data Mode asks apps to do without what nobody is waiting for.
            skymux_set_metered(path.isExpensive || path.isConstrained ? 1 : 0)
            // Leave out `.other`: that is this tunnel itself.
            let interfaces = path.availableInterfaces.filter { $0.type != .other }.map(\.name)
            let network = "\(interfaces) \(path.gateways)"
            if let event = tracker.event(isUsable: path.status == .satisfied, network: network) {
                skymux_network_event(event.rawValue)
            }
        }
        monitor.start(queue: DispatchQueue(label: "dev.skymux.PacketTunnel.network"))
        pathMonitor = monitor
    }

    override func handleAppMessage(_ messageData: Data, completionHandler: ((Data?) -> Void)?) {
        guard let completionHandler = completionHandler else { return }
        let message = String(data: messageData, encoding: .utf8).flatMap(SkyMuxProviderMessage.init(text:))
        let queue: DispatchQueue
        if case .shareLearning = message {
            queue = sharingQueue
        } else {
            // A speed check takes many seconds, so it must not hold up status answers.
            queue = messageQueue
        }
        queue.async {
            let answer: String?
            switch message {
            case .status: answer = Self.takeString(skymux_status_json())
            case .diagnostics: answer = Self.takeString(skymux_diagnostics_json())
            case .speedCheck: answer = Self.takeString(skymux_run_ab_probe(nil, 3))
            case .savedPages: answer = Self.savedPages()
            case .removePage(let url):
                _ = skymux_remove_saved_page(Self.savedPagesDir, url)
                answer = Self.savedPages()
            case .sendPages(let url): answer = self.sendPages(url)
            case .receivePages: answer = self.receivePages()
            case .packList: answer = Self.packList()
            case .changePackList(let json):
                _ = skymux_pack_change(Self.savedPagesDir, json)
                answer = Self.packList()
            case .shareLearning(let share):
                skymux_share_learning(share ? 1 : 0)
                answer = "done"
            case nil: answer = nil
            }
            completionHandler(answer.map { Data($0.utf8) })
        }
    }

    private static func savedPages() -> String? {
        takeString(skymux_saved_pages_json(savedPagesDir))
    }

    /// The folder that the app can open too.
    private var sharedFolder: URL? {
        let cfg = (protocolConfiguration as? NETunnelProviderProtocol)?.providerConfiguration
        return Self.trimmed(cfg?["app_group"]).flatMap(SkyMuxSentPages.folder(appGroup:))
    }

    private func sendPages(_ url: String?) -> String? {
        guard let file = sharedFolder.map(SkyMuxSentPages.outgoing(in:)) else { return nil }
        return skymux_send_pages(Self.savedPagesDir, url, file.path) == 0 ? "sent" : nil
    }

    private func receivePages() -> String? {
        guard let file = sharedFolder.map(SkyMuxSentPages.incoming(in:)) else { return nil }
        // Removes the file first, so one that ends the extension isn't tried again.
        return Self.takeString(skymux_receive_pages(Self.savedPagesDir, file.path))
    }

    private static func packList() -> String? {
        takeString(skymux_pack_json(savedPagesDir))
    }

    private func enginePayload(
        providerConfiguration cfg: [String: Any],
        store: SkyMuxCredentialStore
    ) throws -> [String: Any] {
        // Never accept plaintext bearer tokens via providerConfiguration; they must live in Keychain.
        try SkyMuxValidator.validateProviderConfiguration(cfg)
        let mode = (cfg[SkyMuxProviderConfigurationBuilder.keyMode] as? String).flatMap(SkyMuxConnectionMode.init(rawValue:))
        switch mode {
        case .direct:
            return SkyMuxValidator.buildDirectEnginePayload()
        case .relay:
            return try SkyMuxValidator.buildEnginePayload(
                config: store.resolveTunnelStartConfig(providerConfiguration: cfg)
            )
        case nil:
            throw SkyMuxConfigError.missingConfiguration
        }
    }

    private func startEngine(payload: [String: Any]) throws {
        var payload = payload
        payload["saved_pages_dir"] = Self.savedPagesDir
        payload["lesson_file"] = Self.lessonFile
        payload["share_learning"] = store?.sharesLearning() ?? false
        let json = String(decoding: try JSONSerialization.data(withJSONObject: payload), as: UTF8.self)
        let rc = json.withCString { skymux_start($0) }
        guard rc == 0 else {
            let detail = Self.takeString(skymux_last_error()) ?? "SkyMux native engine failed to start (rc=\(rc))"
            throw NSError(
                domain: SkyMuxConfigError.errorDomain,
                code: Int(rc),
                userInfo: [NSLocalizedDescriptionKey: detail]
            )
        }
    }

    private static func networkSettings() -> NEPacketTunnelNetworkSettings {
        let settings = NEPacketTunnelNetworkSettings(tunnelRemoteAddress: "127.0.0.1")
        let proxy = NEProxySettings()
        proxy.httpEnabled = true
        proxy.httpServer = NEProxyServer(address: "127.0.0.1", port: 8080)
        proxy.httpsEnabled = true
        proxy.httpsServer = NEProxyServer(address: "127.0.0.1", port: 8080)
        proxy.matchDomains = [""]
        proxy.exceptionList = SkyMuxTunnelSettings.bypassHosts
        settings.proxySettings = proxy
        return settings
    }

    private static func trimmed(_ value: Any?) -> String? {
        (value as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private static func takeString(_ pointer: UnsafeMutablePointer<CChar>?) -> String? {
        guard let pointer = pointer else { return nil }
        defer { skymux_free_string(pointer) }
        return String(cString: pointer)
    }
}
