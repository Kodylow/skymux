import Foundation
#if canImport(NetworkExtension)
import NetworkExtension
#endif

/// Shared identifiers and Info.plist keys for the SkyMux iOS host app and PacketTunnel extension.
///
/// To customize for your Apple Developer Team, set these keys in the host app's `Info.plist`:
/// - `SkyMuxAppGroupIdentifier`: e.g. `group.dev.skymux.shared`
/// - `SkyMuxKeychainAccessGroup`: e.g. `$(AppIdentifierPrefix)dev.skymux.shared`
/// - `SkyMuxTunnelBundleIdentifier`: e.g. `dev.skymux.app.PacketTunnel`
public enum SkyMuxAppConstants {
    public static let infoKeyAppGroup = "SkyMuxAppGroupIdentifier"
    public static let infoKeyKeychainAccessGroup = "SkyMuxKeychainAccessGroup"
    public static let infoKeyAppIdentifierPrefix = "AppIdentifierPrefix"
    public static let infoKeyTunnelBundleIdentifier = "SkyMuxTunnelBundleIdentifier"

    public static let defaultAppGroupIdentifier = "group.dev.skymux.shared"
    public static let defaultKeychainAccessGroupSuffix = "dev.skymux.shared"
    public static let defaultTunnelBundleIdentifier = "dev.skymux.app.PacketTunnel"
    public static let defaultLocalizedDescription = "SkyMux"

    private static func nonEmptyExpandedInfoValue(_ key: String, bundle: Bundle) -> String? {
        guard let raw = bundle.object(forInfoDictionaryKey: key) as? String else {
            return nil
        }
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, !trimmed.contains("$(") else {
            return nil
        }
        return trimmed
    }

    public static func resolvedAppGroupIdentifier(bundle: Bundle = .main) -> String {
        nonEmptyExpandedInfoValue(infoKeyAppGroup, bundle: bundle) ?? defaultAppGroupIdentifier
    }

    /// Resolve a Team-ID-prefixed shared Keychain Access Group from `Info.plist`.
    ///
    /// Apple Keychain requires shared `kSecAttrAccessGroup` values to include the signed
    /// `$(AppIdentifierPrefix)` and match both targets' `keychain-access-groups` entitlements.
    /// Returns `nil` if no expanded access group is configured so `SkyMuxKeychainTokenStore`
    /// falls back to the app's default signed Keychain group instead of failing with
    /// `errSecMissingEntitlement` (`-34018`).
    public static func resolvedKeychainAccessGroup(bundle: Bundle = .main) -> String? {
        if let explicit = nonEmptyExpandedInfoValue(infoKeyKeychainAccessGroup, bundle: bundle) {
            return explicit
        }
        if let prefix = nonEmptyExpandedInfoValue(infoKeyAppIdentifierPrefix, bundle: bundle) {
            return "\(prefix)\(defaultKeychainAccessGroupSuffix)"
        }
        return nil
    }

    public static func resolvedTunnelBundleIdentifier(bundle: Bundle = .main) -> String {
        nonEmptyExpandedInfoValue(infoKeyTunnelBundleIdentifier, bundle: bundle) ?? defaultTunnelBundleIdentifier
    }
}

/// Platform-independent mirror of `NEVPNStatus` for UI presentation and unit testing.
public enum SkyMuxTunnelStatus: String, Equatable {
    /// No VPN configuration exists yet, so iOS will ask for permission on the first start.
    case invalid
    case disconnected
    case connecting
    case connected
    case reasserting
    case disconnecting

    public var isActiveOrTransitioning: Bool {
        switch self {
        case .connecting, .connected, .reasserting:
            return true
        case .invalid, .disconnected, .disconnecting:
            return false
        }
    }

    #if canImport(NetworkExtension)
    public init(neStatus: NEVPNStatus) {
        switch neStatus {
        case .invalid: self = .invalid
        case .disconnected: self = .disconnected
        case .connecting: self = .connecting
        case .connected: self = .connected
        case .reasserting: self = .reasserting
        case .disconnecting: self = .disconnecting
        @unknown default: self = .disconnected
        }
    }
    #endif
}

/// Builds `NETunnelProviderProtocol.providerConfiguration` dictionaries without ever including
/// plaintext bearer tokens (`auth_token`) or private key material.
public enum SkyMuxProviderConfigurationBuilder {
    public static let keyMode = "mode"

    public static func buildDirectProviderConfiguration(appGroupIdentifier: String?) -> [String: Any] {
        var providerConfig: [String: Any] = [keyMode: SkyMuxConnectionMode.direct.rawValue]
        if let appGroup = appGroupIdentifier?.trimmingCharacters(in: .whitespacesAndNewlines),
           !appGroup.isEmpty {
            providerConfig["app_group"] = appGroup
        }
        return providerConfig
    }

    public static func buildProviderConfiguration(
        config: SkyMuxPairingConfig,
        appGroupIdentifier: String?,
        keychainAccessGroup: String?
    ) throws -> [String: Any] {
        let relay = try SkyMuxValidator.validateRelay(config.relay)
        let serverName = try SkyMuxValidator.validateServerName(config.serverName)

        var providerConfig: [String: Any] = [
            keyMode: SkyMuxConnectionMode.relay.rawValue,
            "relay": relay,
            "server_name": serverName,
            "pki_dir": config.pkiDir,
            "edge_enabled": config.edgeEnabled,
            SkyMuxCredentialStore.keyAlwaysRelay: config.alwaysRelay
        ]

        if let appGroup = appGroupIdentifier?.trimmingCharacters(in: .whitespacesAndNewlines),
           !appGroup.isEmpty {
            providerConfig["app_group"] = appGroup
        }

        if let keychainGroup = keychainAccessGroup?.trimmingCharacters(in: .whitespacesAndNewlines),
           !keychainGroup.isEmpty {
            providerConfig["keychain_access_group"] = keychainGroup
        }

        if let pin = try SkyMuxValidator.validateSpkiPin(config.relaySpkiPin) {
            providerConfig[SkyMuxCredentialStore.keySpkiPin] = pin
        }

        // Security invariant: never place auth_token in providerConfiguration;
        // PacketTunnelProvider loads relay bearer tokens exclusively from Keychain.
        return providerConfig
    }
}

/// What the tunnel should start with.
public enum SkyMuxTunnelTarget: Equatable {
    case direct
    case relay(SkyMuxPairingConfig)

    /// Shown by iOS in Settings > VPN.
    var serverAddress: String {
        switch self {
        case .direct: return "On this iPhone"
        case .relay(let config): return config.hostLabel
        }
    }
}

/// Questions the app can ask the running tunnel extension.
public enum SkyMuxProviderMessage: Hashable {
    case status
    case diagnostics
    case speedCheck
    case savedPages
    /// Answered with the pages that are left.
    case removePage(String)
    /// Write a saved page, or all that the person saved if there is no address, to
    /// `SkyMuxSentPages.outgoing`. Answered with "sent" once it is there.
    case sendPages(String?)
    /// Add the pages in `SkyMuxSentPages.incoming`. Answered with `SkyMuxReceivedPages`.
    case receivePages
    /// What SkyMux packs for a flight by itself.
    case packList
    /// JSON for `skymux_pack_change` in skymux.h. Answered with the list as it is then.
    case changePackList(String)
    /// Start or stop sharing which way of sending was faster. Answered with "done".
    case shareLearning(Bool)

    private static let removePrefix = "remove-page "
    private static let sendPrefix = "send-pages "
    private static let changePrefix = "change-pack-list "

    public var text: String {
        switch self {
        case .status: return "status"
        case .diagnostics: return "diagnostics"
        case .speedCheck: return "speed-check"
        case .savedPages: return "saved-pages"
        case .removePage(let url): return Self.removePrefix + url
        case .sendPages(let url): return Self.sendPrefix + (url ?? "")
        case .receivePages: return "receive-pages"
        case .packList: return "pack-list"
        case .changePackList(let json): return Self.changePrefix + json
        case .shareLearning(let share): return share ? "share-on" : "share-off"
        }
    }

    public init?(text: String) {
        let plain: [SkyMuxProviderMessage] = [
            .status, .diagnostics, .speedCheck, .savedPages, .receivePages, .packList,
            .shareLearning(true), .shareLearning(false),
        ]
        if let message = plain.first(where: { $0.text == text }) {
            self = message
        } else if text.hasPrefix(Self.removePrefix) {
            self = .removePage(String(text.dropFirst(Self.removePrefix.count)))
        } else if text.hasPrefix(Self.sendPrefix) {
            let url = String(text.dropFirst(Self.sendPrefix.count))
            self = .sendPages(url.isEmpty ? nil : url)
        } else if text.hasPrefix(Self.changePrefix) {
            self = .changePackList(String(text.dropFirst(Self.changePrefix.count)))
        } else {
            return nil
        }
    }
}

/// Abstraction over `NETunnelProviderManager` lifecycle for the host app UI and tests.
public protocol SkyMuxTunnelControlling: AnyObject {
    var appGroupIdentifier: String { get }
    var keychainAccessGroup: String? { get }
    var status: SkyMuxTunnelStatus { get }
    var onStatusChange: ((SkyMuxTunnelStatus) -> Void)? { get set }

    func loadPreferences(completion: @escaping (Result<SkyMuxTunnelStatus, Error>) -> Void)
    func connect(to target: SkyMuxTunnelTarget, completion: @escaping (Result<Void, Error>) -> Void)
    func disconnect(completion: @escaping (Result<Void, Error>) -> Void)
    /// Ask the running extension a question. Completes with `nil` when it does not answer.
    func send(_ message: SkyMuxProviderMessage, completion: @escaping (Data?) -> Void)
}

#if canImport(NetworkExtension)
/// Manages `NETunnelProviderManager` configuration, preference persistence, status observation,
/// and start/stop lifecycle for the SkyMux `PacketTunnelProvider`.
public final class SkyMuxTunnelManager: SkyMuxTunnelControlling {
    public let appGroupIdentifier: String
    public let keychainAccessGroup: String?
    public let tunnelBundleIdentifier: String
    public let localizedDescription: String

    public private(set) var status: SkyMuxTunnelStatus = .disconnected {
        didSet {
            if oldValue != status {
                onStatusChange?(status)
            }
        }
    }

    public var onStatusChange: ((SkyMuxTunnelStatus) -> Void)?

    private var activeManager: NETunnelProviderManager?
    private var statusObserver: NSObjectProtocol?

    public init(
        appGroupIdentifier: String = SkyMuxAppConstants.resolvedAppGroupIdentifier(),
        keychainAccessGroup: String? = SkyMuxAppConstants.resolvedKeychainAccessGroup(),
        tunnelBundleIdentifier: String = SkyMuxAppConstants.resolvedTunnelBundleIdentifier(),
        localizedDescription: String = SkyMuxAppConstants.defaultLocalizedDescription
    ) {
        self.appGroupIdentifier = appGroupIdentifier
        self.keychainAccessGroup = keychainAccessGroup
        self.tunnelBundleIdentifier = tunnelBundleIdentifier
        self.localizedDescription = localizedDescription
    }

    deinit {
        if let observer = statusObserver {
            NotificationCenter.default.removeObserver(observer)
        }
    }

    public func loadPreferences(completion: @escaping (Result<SkyMuxTunnelStatus, Error>) -> Void) {
        NETunnelProviderManager.loadAllFromPreferences { [weak self] managers, error in
            guard let self = self else { return }
            if let error = error {
                DispatchQueue.main.async {
                    completion(.failure(error))
                }
                return
            }

            let matched = self.selectManager(from: managers ?? [])
            DispatchQueue.main.async {
                if let manager = matched {
                    self.attach(manager: manager)
                    completion(.success(self.status))
                } else {
                    self.status = .invalid
                    completion(.success(.invalid))
                }
            }
        }
    }

    public func connect(to target: SkyMuxTunnelTarget, completion: @escaping (Result<Void, Error>) -> Void) {
        let providerConfig: [String: Any]
        do {
            switch target {
            case .direct:
                providerConfig = SkyMuxProviderConfigurationBuilder.buildDirectProviderConfiguration(
                    appGroupIdentifier: appGroupIdentifier
                )
            case .relay(let config):
                providerConfig = try SkyMuxProviderConfigurationBuilder.buildProviderConfiguration(
                    config: config,
                    appGroupIdentifier: appGroupIdentifier,
                    keychainAccessGroup: keychainAccessGroup
                )
            }
        } catch {
            DispatchQueue.main.async {
                completion(.failure(error))
            }
            return
        }

        NETunnelProviderManager.loadAllFromPreferences { [weak self] managers, loadError in
            guard let self = self else { return }
            if let loadError = loadError {
                DispatchQueue.main.async {
                    completion(.failure(loadError))
                }
                return
            }

            let manager = self.selectManager(from: managers ?? []) ?? NETunnelProviderManager()
            let proto = (manager.protocolConfiguration as? NETunnelProviderProtocol) ?? NETunnelProviderProtocol()
            proto.providerBundleIdentifier = self.tunnelBundleIdentifier
            proto.serverAddress = target.serverAddress
            proto.providerConfiguration = providerConfig

            manager.protocolConfiguration = proto
            manager.localizedDescription = self.localizedDescription
            manager.isEnabled = true

            manager.saveToPreferences { saveError in
                if let saveError = saveError {
                    DispatchQueue.main.async {
                        completion(.failure(saveError))
                    }
                    return
                }

                // Reload after saving so iOS activates the newly persisted VPN configuration
                // before startVPNTunnel() is invoked.
                manager.loadFromPreferences { reloadError in
                    if let reloadError = reloadError {
                        DispatchQueue.main.async {
                            completion(.failure(reloadError))
                        }
                        return
                    }

                    DispatchQueue.main.async {
                        self.attach(manager: manager)
                        do {
                            try manager.connection.startVPNTunnel()
                            self.status = SkyMuxTunnelStatus(neStatus: manager.connection.status)
                            completion(.success(()))
                        } catch {
                            completion(.failure(error))
                        }
                    }
                }
            }
        }
    }

    public func disconnect(completion: @escaping (Result<Void, Error>) -> Void) {
        if let manager = activeManager {
            DispatchQueue.main.async {
                manager.connection.stopVPNTunnel()
                self.status = SkyMuxTunnelStatus(neStatus: manager.connection.status)
                completion(.success(()))
            }
            return
        }

        NETunnelProviderManager.loadAllFromPreferences { [weak self] managers, error in
            guard let self = self else { return }
            if let error = error {
                DispatchQueue.main.async {
                    completion(.failure(error))
                }
                return
            }

            DispatchQueue.main.async {
                if let manager = self.selectManager(from: managers ?? []) {
                    self.attach(manager: manager)
                    manager.connection.stopVPNTunnel()
                    self.status = SkyMuxTunnelStatus(neStatus: manager.connection.status)
                } else {
                    self.status = .disconnected
                }
                completion(.success(()))
            }
        }
    }

    public func send(_ message: SkyMuxProviderMessage, completion: @escaping (Data?) -> Void) {
        guard let session = activeManager?.connection as? NETunnelProviderSession else {
            completion(nil)
            return
        }
        do {
            try session.sendProviderMessage(Data(message.text.utf8)) { response in
                DispatchQueue.main.async {
                    completion(response)
                }
            }
        } catch {
            completion(nil)
        }
    }

    private func selectManager(from managers: [NETunnelProviderManager]) -> NETunnelProviderManager? {
        if let exact = managers.first(where: {
            ($0.protocolConfiguration as? NETunnelProviderProtocol)?.providerBundleIdentifier == tunnelBundleIdentifier
        }) {
            return exact
        }
        return managers.first
    }

    private func attach(manager: NETunnelProviderManager) {
        if let observer = statusObserver {
            NotificationCenter.default.removeObserver(observer)
            statusObserver = nil
        }

        activeManager = manager
        status = SkyMuxTunnelStatus(neStatus: manager.connection.status)

        statusObserver = NotificationCenter.default.addObserver(
            forName: .NEVPNStatusDidChange,
            object: manager.connection,
            queue: .main
        ) { [weak self] notification in
            guard let self = self,
                  let connection = notification.object as? NEVPNConnection else {
                return
            }
            self.status = SkyMuxTunnelStatus(neStatus: connection.status)
        }
    }
}
#endif
