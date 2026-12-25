import Foundation
#if canImport(Security)
import Security
#endif
#if canImport(Darwin)
import Darwin
#endif

/// Errors thrown while validating, storing, or loading SkyMux iOS tunnel configuration.
public enum SkyMuxConfigError: Error, LocalizedError, Equatable {
    case missingConfiguration
    case plaintextWebSocketDisallowed
    case unsupportedRelayScheme
    case invalidRelay(String)
    case invalidServerName(String)
    case invalidAuthToken(String)
    case invalidSpkiPin(String)
    case plaintextAuthTokenForbidden
    case invalidPemCertificate(String)
    case invalidPemPrivateKey
    case invalidPairingJson(String)
    case missingPkiFile(String)
    case pkiStorageError(String)
    case keychainError(Int32)

    public static let errorDomain = "dev.skymux.PacketTunnel"
    /// Codes below belong to saved settings; anything else came from iOS or the engine.
    public static let codeRange = 1001...1014

    public var errorDescription: String? {
        switch self {
        case .missingConfiguration:
            return "No SkyMux pairing configuration saved."
        case .plaintextWebSocketDisallowed:
            return "Plaintext ws:// relays are not allowed; use wss:// so bearer tokens are encrypted in transit."
        case .unsupportedRelayScheme:
            return "Unsupported relay URL scheme; use wss:// or host:port for mTLS."
        case .invalidRelay(let detail):
            return detail
        case .invalidServerName(let detail):
            return detail
        case .invalidAuthToken(let detail):
            return detail
        case .invalidSpkiPin(let detail):
            return detail
        case .plaintextAuthTokenForbidden:
            return "Plaintext auth_token in providerConfiguration is forbidden; store auth tokens in Keychain."
        case .invalidPemCertificate(let fieldName):
            return "\(fieldName) must be a valid PEM certificate."
        case .invalidPemPrivateKey:
            return "client_key_pem must be a valid PEM private key."
        case .invalidPairingJson(let detail):
            return "Invalid pairing JSON: \(detail)"
        case .missingPkiFile(let detail):
            return detail
        case .pkiStorageError(let detail):
            return detail
        case .keychainError(let status):
            return "iOS Keychain operation failed (OSStatus \(status))."
        }
    }

    public var errorCode: Int {
        switch self {
        case .missingConfiguration: return 1001
        case .plaintextWebSocketDisallowed: return 1002
        case .unsupportedRelayScheme: return 1003
        case .invalidRelay: return 1004
        case .invalidServerName: return 1005
        case .invalidAuthToken: return 1006
        case .plaintextAuthTokenForbidden: return 1007
        case .invalidPemCertificate: return 1008
        case .invalidPemPrivateKey: return 1009
        case .invalidPairingJson: return 1010
        case .missingPkiFile: return 1011
        case .pkiStorageError: return 1012
        case .keychainError: return 1013
        case .invalidSpkiPin: return 1014
        }
    }

    public func asNSError() -> NSError {
        NSError(
            domain: Self.errorDomain,
            code: errorCode,
            userInfo: [NSLocalizedDescriptionKey: errorDescription ?? "SkyMux configuration error"]
        )
    }
}

/// How the tunnel reaches the internet.
public enum SkyMuxConnectionMode: String, Equatable {
    /// Runs entirely on this iPhone. Needs no server.
    case direct
    /// Sends traffic through a paired relay ("Boost" in the interface).
    case relay
}

/// Validated SkyMux tunnel configuration loaded from Keychain + UserDefaults + private PKI directory.
public struct SkyMuxPairingConfig: Equatable {
    public let relay: String
    public let serverName: String
    public let authToken: String?
    public let pkiDir: String
    public let edgeEnabled: Bool
    /// Send sites that are closer than the relay through it too.
    public let alwaysRelay: Bool
    public let relaySpkiPin: String?

    public init(
        relay: String,
        serverName: String,
        authToken: String?,
        pkiDir: String,
        edgeEnabled: Bool = false,
        alwaysRelay: Bool = false,
        relaySpkiPin: String? = nil
    ) {
        self.relay = relay
        self.serverName = serverName
        self.authToken = authToken
        self.pkiDir = pkiDir
        self.edgeEnabled = edgeEnabled
        self.alwaysRelay = alwaysRelay
        self.relaySpkiPin = relaySpkiPin
    }

    public var isWss: Bool {
        relay.lowercased().hasPrefix("wss://")
    }

    /// The server's host name, without scheme, port or path.
    public var hostLabel: String {
        let url = isWss ? relay : "tcp://\(relay)"
        return URLComponents(string: url)?.host ?? relay
    }
}

/// Abstraction over Keychain storage so unit tests can substitute an in-memory store.
public protocol SkyMuxTokenStore {
    func saveAuthToken(_ token: String) throws
    func loadAuthToken() throws -> String?
    func deleteAuthToken() throws
}

#if canImport(Security)
/// iOS Keychain-backed store for SkyMux relay bearer tokens.
///
/// Uses `kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly` so the background
/// `NEPacketTunnelProvider` can reconnect after first device unlock without
/// syncing bearer tokens to iCloud Keychain or unencrypted backups.
public final class SkyMuxKeychainTokenStore: SkyMuxTokenStore {
    public static let defaultService = "dev.skymux.relay"
    public static let defaultAccount = "relay_auth_token"
    public static let previousAccount = "previous_relay_auth_token"

    private let service: String
    private let account: String
    private let accessGroup: String?

    public init(
        service: String = SkyMuxKeychainTokenStore.defaultService,
        account: String = SkyMuxKeychainTokenStore.defaultAccount,
        accessGroup: String? = nil
    ) {
        self.service = service
        self.account = account
        self.accessGroup = accessGroup
    }

    private func baseQuery() -> [String: Any] {
        var query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account
        ]
        if let accessGroup = accessGroup, !accessGroup.isEmpty {
            query[kSecAttrAccessGroup as String] = accessGroup
        }
        return query
    }

    public func saveAuthToken(_ token: String) throws {
        guard let data = token.data(using: .utf8) else {
            throw SkyMuxConfigError.invalidAuthToken("auth_token could not be encoded as UTF-8")
        }

        let query = baseQuery()
        let attributesToUpdate: [String: Any] = [
            kSecValueData as String: data,
            kSecAttrAccessible as String: kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
        ]

        let updateStatus = SecItemUpdate(query as CFDictionary, attributesToUpdate as CFDictionary)
        if updateStatus == errSecSuccess {
            return
        }
        if updateStatus != errSecItemNotFound {
            throw SkyMuxConfigError.keychainError(updateStatus)
        }

        var addQuery = query
        addQuery[kSecValueData as String] = data
        addQuery[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly

        let addStatus = SecItemAdd(addQuery as CFDictionary, nil)
        guard addStatus == errSecSuccess else {
            throw SkyMuxConfigError.keychainError(addStatus)
        }
    }

    public func loadAuthToken() throws -> String? {
        var query = baseQuery()
        query[kSecReturnData as String] = kCFBooleanTrue
        query[kSecMatchLimit as String] = kSecMatchLimitOne

        var item: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &item)
        if status == errSecItemNotFound {
            return nil
        }
        guard status == errSecSuccess else {
            throw SkyMuxConfigError.keychainError(status)
        }
        guard let data = item as? Data,
              let token = String(data: data, encoding: .utf8) else {
            throw SkyMuxConfigError.invalidAuthToken("Stored Keychain auth_token is not valid UTF-8")
        }
        return token
    }

    public func deleteAuthToken() throws {
        let status = SecItemDelete(baseQuery() as CFDictionary)
        guard status == errSecSuccess || status == errSecItemNotFound else {
            throw SkyMuxConfigError.keychainError(status)
        }
    }
}
#endif

/// Pure validation and FFI payload builder shared by iOS pairing and PacketTunnelProvider startup.
public enum SkyMuxValidator {
    public static let defaultServerName = "localhost"
    public static let defaultCarriers = 8
    public static let defaultSocksListen = "127.0.0.1:1080"
    public static let defaultHttpListen = "127.0.0.1:8080"
    public static let defaultAccelListen = "127.0.0.1:8081"

    public static let fileCaCert = "ca.crt"
    public static let fileClientCert = "client.crt"
    public static let fileClientKey = "client.key"

    private static func trim(_ raw: String) -> String {
        raw.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private static func containsControlOrWhitespace(_ value: String) -> Bool {
        for scalar in value.unicodeScalars {
            if scalar.value < 0x20 || scalar.value == 0x7F {
                return true
            }
            if scalar.properties.isWhitespace {
                return true
            }
        }
        return false
    }

    private static func parsePort(_ raw: Substring) -> Int? {
        guard !raw.isEmpty, raw.allSatisfy({ $0.isASCII && $0.isNumber }),
              let port = Int(raw), (1...65535).contains(port) else {
            return nil
        }
        return port
    }

    /// Validate a relay endpoint: accepts `wss://host[:port][/path]` or mTLS `host:port` / `[ipv6]:port`.
    /// Rejects plaintext `ws://`, other URL schemes, empty/malformed hosts, invalid ports, and control chars.
    public static func validateRelay(_ raw: String) throws -> String {
        let relay = trim(raw)
        guard !relay.isEmpty else {
            throw SkyMuxConfigError.invalidRelay("relay is required")
        }
        guard !containsControlOrWhitespace(relay) else {
            throw SkyMuxConfigError.invalidRelay("relay contains invalid whitespace or control characters")
        }

        let lower = relay.lowercased()
        if lower.hasPrefix("ws://") {
            throw SkyMuxConfigError.plaintextWebSocketDisallowed
        }

        if lower.hasPrefix("wss://") {
            let afterScheme = relay.dropFirst("wss://".count)
            let authorityEnd = afterScheme.firstIndex(where: { $0 == "/" || $0 == "?" || $0 == "#" }) ?? afterScheme.endIndex
            let authority = afterScheme[..<authorityEnd]
            guard !authority.isEmpty else {
                throw SkyMuxConfigError.invalidRelay("wss:// relay URL must include a valid host")
            }
            // Strip optional userinfo if present (disallow empty host after '@')
            let hostPort: Substring
            if let atIdx = authority.lastIndex(of: "@") {
                hostPort = authority[authority.index(after: atIdx)...]
            } else {
                hostPort = authority
            }
            guard !hostPort.isEmpty else {
                throw SkyMuxConfigError.invalidRelay("wss:// relay URL must include a valid host")
            }

            if hostPort.hasPrefix("[") {
                guard let closeBracket = hostPort.firstIndex(of: "]") else {
                    throw SkyMuxConfigError.invalidRelay("Invalid IPv6 wss:// relay URL")
                }
                let host = hostPort[hostPort.index(after: hostPort.startIndex)..<closeBracket]
                guard !host.isEmpty else {
                    throw SkyMuxConfigError.invalidRelay("wss:// relay URL must include a valid host")
                }
                let remainder = hostPort[hostPort.index(after: closeBracket)...]
                if !remainder.isEmpty {
                    guard remainder.hasPrefix(":"), parsePort(remainder.dropFirst()) != nil else {
                        throw SkyMuxConfigError.invalidRelay("wss:// relay port must be between 1 and 65535")
                    }
                }
            } else if let colonIdx = hostPort.lastIndex(of: ":") {
                let host = hostPort[..<colonIdx]
                let portStr = hostPort[hostPort.index(after: colonIdx)...]
                guard !host.isEmpty, !host.contains(":") else {
                    throw SkyMuxConfigError.invalidRelay("Invalid wss:// relay host; wrap IPv6 addresses in brackets")
                }
                guard parsePort(portStr) != nil else {
                    throw SkyMuxConfigError.invalidRelay("wss:// relay port must be between 1 and 65535")
                }
            }

            guard let components = URLComponents(string: relay),
                  components.scheme?.lowercased() == "wss",
                  let host = components.host, !host.isEmpty else {
                throw SkyMuxConfigError.invalidRelay("Invalid wss:// relay URL")
            }
            if let port = components.port, !(1...65535).contains(port) {
                throw SkyMuxConfigError.invalidRelay("wss:// relay port must be between 1 and 65535")
            }
            return relay
        }

        if relay.contains("://") {
            throw SkyMuxConfigError.unsupportedRelayScheme
        }

        // mTLS relay address: host:port or [ipv6]:port
        if relay.hasPrefix("[") {
            guard let closeRange = relay.range(of: "]:") else {
                throw SkyMuxConfigError.invalidRelay("Invalid IPv6 relay address; expected [host]:port")
            }
            let hostStart = relay.index(after: relay.startIndex)
            let host = relay[hostStart..<closeRange.lowerBound]
            let portStr = relay[closeRange.upperBound...]
            guard !host.isEmpty else {
                throw SkyMuxConfigError.invalidRelay("Relay host must not be empty")
            }
            guard parsePort(portStr) != nil else {
                throw SkyMuxConfigError.invalidRelay("Relay port must be between 1 and 65535")
            }
        } else {
            guard let colonIdx = relay.lastIndex(of: ":"),
                  colonIdx > relay.startIndex,
                  relay.index(after: colonIdx) < relay.endIndex else {
                throw SkyMuxConfigError.invalidRelay("Invalid mTLS relay address; expected host:port")
            }
            let host = relay[..<colonIdx]
            let portStr = relay[relay.index(after: colonIdx)...]
            guard !host.isEmpty, !host.contains(":") else {
                throw SkyMuxConfigError.invalidRelay("Invalid mTLS relay host; wrap IPv6 addresses in brackets")
            }
            guard parsePort(portStr) != nil else {
                throw SkyMuxConfigError.invalidRelay("Relay port must be between 1 and 65535")
            }
        }

        return relay
    }

    public static func validateServerName(_ raw: String) throws -> String {
        let name = trim(raw)
        guard !name.isEmpty else {
            throw SkyMuxConfigError.invalidServerName("server_name is required")
        }
        guard !containsControlOrWhitespace(name) else {
            throw SkyMuxConfigError.invalidServerName("server_name contains invalid whitespace or control characters")
        }
        return name
    }

    public static func validateAuthToken(_ raw: String) throws -> String {
        let token = trim(raw)
        guard !token.isEmpty else {
            throw SkyMuxConfigError.invalidAuthToken("auth_token is required for wss:// relays")
        }
        guard !containsControlOrWhitespace(token) else {
            throw SkyMuxConfigError.invalidAuthToken("auth_token contains invalid whitespace or control characters")
        }
        return token
    }

    public static func validatePemCert(_ raw: String, fieldName: String) throws -> String {
        let pem = trim(raw)
        guard pem.contains("-----BEGIN CERTIFICATE-----"),
              pem.contains("-----END CERTIFICATE-----") else {
            throw SkyMuxConfigError.invalidPemCertificate(fieldName)
        }
        return pem
    }

    public static func validatePemPrivateKey(_ raw: String) throws -> String {
        let pem = trim(raw)
        guard pem.contains("-----BEGIN "),
              pem.contains("PRIVATE KEY-----"),
              pem.contains("-----END ") else {
            throw SkyMuxConfigError.invalidPemPrivateKey
        }
        return pem
    }

    /// Normalize a relay certificate pin to `sha256/<base64>`. Returns `nil` when no pin is given.
    public static func validateSpkiPin(_ raw: String?) throws -> String? {
        let pin = trim(raw ?? "")
        guard !pin.isEmpty else { return nil }
        let lower = pin.lowercased()
        let encoded = lower.hasPrefix("sha256/") || lower.hasPrefix("sha256:") ? String(pin.dropFirst(7)) : pin
        guard !containsControlOrWhitespace(pin),
              let digest = Data(base64Encoded: encoded), digest.count == 32 else {
            throw SkyMuxConfigError.invalidSpkiPin("relay_spki_pin_sha256 must be sha256/ followed by a base64 SHA-256 digest")
        }
        return "sha256/\(digest.base64EncodedString())"
    }

    /// Build the `skymux_start` payload for Direct Mode, which needs no relay or credentials.
    public static func buildDirectEnginePayload() -> [String: Any] {
        [
            "mode": SkyMuxConnectionMode.direct.rawValue,
            "socks_listen": defaultSocksListen,
            "http_listen": defaultHttpListen
        ]
    }

    /// Build the JSON payload dictionary for `skymux_start`.
    ///
    /// Never opens the control listener: it has no authentication, and any app on the phone could
    /// reach it. The app reads status through `NETunnelProviderSession` messages instead.
    /// Omits `accel_listen` unless `config.edgeEnabled` is explicitly `true`.
    public static func buildEnginePayload(config: SkyMuxPairingConfig) throws -> [String: Any] {
        let relay = try validateRelay(config.relay)
        let serverName = try validateServerName(config.serverName)

        var payload: [String: Any] = [
            "relay": relay,
            "server_name": serverName,
            "carriers": defaultCarriers,
            "socks_listen": defaultSocksListen,
            "http_listen": defaultHttpListen,
            "always_relay": config.alwaysRelay
        ]

        if relay.lowercased().hasPrefix("wss://") {
            let token = try validateAuthToken(config.authToken ?? "")
            payload["auth_token"] = token
            if let pin = try validateSpkiPin(config.relaySpkiPin) {
                payload["relay_spki_pin_sha256"] = pin
            }
        } else {
            let pkiDir = trim(config.pkiDir)
            guard !pkiDir.isEmpty else {
                throw SkyMuxConfigError.missingPkiFile("pki_dir is required for mTLS relays")
            }
            payload["ca_cert_path"] = "\(pkiDir)/\(fileCaCert)"
            payload["cert_path"] = "\(pkiDir)/\(fileClientCert)"
            payload["key_path"] = "\(pkiDir)/\(fileClientKey)"
        }

        if config.edgeEnabled {
            payload["accel_listen"] = defaultAccelListen
        }

        return payload
    }

    /// Reject any non-empty or non-null plaintext `auth_token` in `providerConfiguration`.
    ///
    /// Relay bearer tokens must live exclusively in Keychain and never be passed through
    /// `NETunnelProviderProtocol.providerConfiguration`.
    public static func validateProviderConfiguration(_ providerConfiguration: [String: Any]) throws {
        if let rawToken = providerConfiguration[SkyMuxCredentialStore.keyAuthToken], !(rawToken is NSNull) {
            if let tokenStr = rawToken as? String {
                if !tokenStr.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                    throw SkyMuxConfigError.plaintextAuthTokenForbidden
                }
            } else {
                throw SkyMuxConfigError.plaintextAuthTokenForbidden
            }
        }
    }
}

/// Keychain-backed credential and pairing configuration store for iOS app and NetworkExtension.
///
/// - Relay bearer tokens are stored exclusively in iOS Keychain, never in UserDefaults or
///   `NETunnelProviderProtocol.providerConfiguration`.
/// - The local TLS-terminating 1-RTT Edge listener (`accel_listen`) is disabled by default
///   unless explicitly enabled via `setEdgeEnabled(true)`.
/// - Plaintext `ws://` relay URLs and malformed pairing bundles are rejected before storage
///   and again before embedded engine startup.
public final class SkyMuxCredentialStore {
    public static let keyRelay = "relay"
    public static let keyServerName = "server_name"
    public static let keyEdgeEnabled = "edge_enabled"
    public static let keyAlwaysRelay = "always_relay"
    public static let keyAuthToken = "auth_token"
    public static let keySpkiPin = "relay_spki_pin_sha256"
    public static let keyMode = "connection_mode"
    static let keyPreviousRelay = "previous_relay"
    static let keyPreviousServerName = "previous_server_name"
    static let keyPreviousSpkiPin = "previous_relay_spki_pin_sha256"
    static let keyLastTrip = "last_trip"
    static let keySharesLearning = "shares_learning"
    public static let keyTunnelFailureCode = "tunnel_failure_code"
    public static let keyTunnelFailureDetail = "tunnel_failure_detail"

    private let defaults: UserDefaults
    private let tokenStore: SkyMuxTokenStore
    private let previousTokenStore: SkyMuxTokenStore?
    public let pkiDirURL: URL

    public init(
        defaults: UserDefaults = .standard,
        tokenStore: SkyMuxTokenStore,
        previousTokenStore: SkyMuxTokenStore? = nil,
        pkiDirURL: URL
    ) {
        self.defaults = defaults
        self.tokenStore = tokenStore
        self.previousTokenStore = previousTokenStore
        self.pkiDirURL = pkiDirURL
    }

    #if canImport(Security)
    public convenience init(
        appGroupIdentifier: String? = nil,
        keychainAccessGroup: String? = nil
    ) {
        let resolvedDefaults: UserDefaults
        if let appGroup = appGroupIdentifier, !appGroup.isEmpty,
           let suite = UserDefaults(suiteName: appGroup) {
            resolvedDefaults = suite
        } else {
            resolvedDefaults = .standard
        }

        let baseDir: URL
        if let appGroup = appGroupIdentifier, !appGroup.isEmpty,
           let groupURL = FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: appGroup) {
            baseDir = groupURL.appendingPathComponent("SkyMux", isDirectory: true)
        } else {
            let appSupport = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
                ?? URL(fileURLWithPath: NSHomeDirectory()).appendingPathComponent("Library/Application Support", isDirectory: true)
            baseDir = appSupport.appendingPathComponent("SkyMux", isDirectory: true)
        }

        let pkiURL = baseDir.appendingPathComponent("pki", isDirectory: true)
        let keychain = SkyMuxKeychainTokenStore(accessGroup: keychainAccessGroup)
        let previous = SkyMuxKeychainTokenStore(
            account: SkyMuxKeychainTokenStore.previousAccount,
            accessGroup: keychainAccessGroup
        )
        self.init(
            defaults: resolvedDefaults,
            tokenStore: keychain,
            previousTokenStore: previous,
            pkiDirURL: pkiURL
        )
    }
    #endif

    public func isEdgeEnabled() -> Bool {
        defaults.bool(forKey: Self.keyEdgeEnabled)
    }

    public func setEdgeEnabled(_ enabled: Bool) {
        defaults.set(enabled, forKey: Self.keyEdgeEnabled)
    }

    /// Whether Boost also carries sites that are closer than the relay.
    public func isAlwaysRelay() -> Bool {
        defaults.bool(forKey: Self.keyAlwaysRelay)
    }

    public func setAlwaysRelay(_ always: Bool) {
        defaults.set(always, forKey: Self.keyAlwaysRelay)
    }

    /// Whether SkyMux may compare ways of sending and tell the server which was faster. `nil` until
    /// this person has chosen.
    public func sharesLearning() -> Bool? {
        defaults.object(forKey: Self.keySharesLearning) as? Bool
    }

    public func setSharesLearning(_ shares: Bool) {
        defaults.set(shares, forKey: Self.keySharesLearning)
    }

    /// The chosen mode. Falls back to Direct Mode whenever no relay is saved.
    public func connectionMode() -> SkyMuxConnectionMode {
        guard hasRelay else { return .direct }
        return defaults.string(forKey: Self.keyMode) == SkyMuxConnectionMode.direct.rawValue ? .direct : .relay
    }

    public func setConnectionMode(_ mode: SkyMuxConnectionMode) {
        defaults.set(mode.rawValue, forKey: Self.keyMode)
    }

    private var hasRelay: Bool {
        !(defaults.string(forKey: Self.keyRelay) ?? "").trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    /// Record why the tunnel extension could not start. iOS only tells the app that the tunnel
    /// stopped, so the extension leaves the reason in the shared App Group.
    public func recordTunnelFailure(_ error: Error) {
        let error = (error as? SkyMuxConfigError)?.asNSError() ?? error as NSError
        defaults.set(error.code, forKey: Self.keyTunnelFailureCode)
        defaults.set(error.localizedDescription, forKey: Self.keyTunnelFailureDetail)
    }

    /// Return and clear the failure recorded by the tunnel extension.
    public func takeTunnelFailure() -> NSError? {
        guard let detail = defaults.string(forKey: Self.keyTunnelFailureDetail) else { return nil }
        let code = defaults.integer(forKey: Self.keyTunnelFailureCode)
        defaults.removeObject(forKey: Self.keyTunnelFailureCode)
        defaults.removeObject(forKey: Self.keyTunnelFailureDetail)
        return NSError(
            domain: SkyMuxConfigError.errorDomain,
            code: code,
            userInfo: [NSLocalizedDescriptionKey: detail]
        )
    }

    /// Parse and persist a JSON pairing bundle emitted by `skymux pair --bundle`.
    @discardableResult
    public func importPairingBundle(jsonString: String) throws -> SkyMuxPairingConfig {
        let trimmed = jsonString.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, let data = trimmed.data(using: .utf8) else {
            throw SkyMuxConfigError.invalidPairingJson("empty bundle")
        }
        let parsed: Any
        do {
            parsed = try JSONSerialization.jsonObject(with: data, options: [])
        } catch {
            throw SkyMuxConfigError.invalidPairingJson(error.localizedDescription)
        }
        guard let obj = parsed as? [String: Any] else {
            throw SkyMuxConfigError.invalidPairingJson("root value must be a JSON object")
        }
        guard let relayRaw = obj["relay"] as? String else {
            throw SkyMuxConfigError.invalidRelay("relay is required")
        }
        let relay = try SkyMuxValidator.validateRelay(relayRaw)
        let isWss = relay.lowercased().hasPrefix("wss://")
        let serverNameRaw = (obj["server_name"] as? String)
            ?? (isWss ? URLComponents(string: relay)?.host : nil)
            ?? SkyMuxValidator.defaultServerName

        if isWss {
            let authTokenRaw = (obj["auth_token"] as? String) ?? ""
            let pinRaw = (obj[Self.keySpkiPin] as? String)
            return try saveWsPairing(
                relayRaw: relay,
                serverNameRaw: serverNameRaw,
                authTokenRaw: authTokenRaw,
                spkiPinRaw: pinRaw
            )
        } else {
            guard let caCertPem = obj["ca_cert_pem"] as? String else {
                throw SkyMuxConfigError.invalidPemCertificate("ca_cert_pem")
            }
            guard let clientCertPem = obj["client_cert_pem"] as? String else {
                throw SkyMuxConfigError.invalidPemCertificate("client_cert_pem")
            }
            guard let clientKeyPem = obj["client_key_pem"] as? String else {
                throw SkyMuxConfigError.invalidPemPrivateKey
            }
            return try saveMtlsPairing(
                relayRaw: relay,
                serverNameRaw: serverNameRaw,
                caCertPemRaw: caCertPem,
                clientCertPemRaw: clientCertPem,
                clientKeyPemRaw: clientKeyPem
            )
        }
    }

    @discardableResult
    public func saveWsPairing(
        relayRaw: String,
        serverNameRaw: String,
        authTokenRaw: String,
        spkiPinRaw: String? = nil
    ) throws -> SkyMuxPairingConfig {
        let relay = try SkyMuxValidator.validateRelay(relayRaw)
        guard relay.lowercased().hasPrefix("wss://") else {
            throw SkyMuxConfigError.invalidRelay("WebSocket pairing requires a wss:// relay URL")
        }
        let serverName = try SkyMuxValidator.validateServerName(serverNameRaw)
        let authToken = try SkyMuxValidator.validateAuthToken(authTokenRaw)
        let spkiPin = try SkyMuxValidator.validateSpkiPin(spkiPinRaw)

        try keepCurrentServer(replacedBy: relay)
        try tokenStore.saveAuthToken(authToken)
        defaults.set(relay, forKey: Self.keyRelay)
        defaults.set(serverName, forKey: Self.keyServerName)
        if let spkiPin = spkiPin {
            defaults.set(spkiPin, forKey: Self.keySpkiPin)
        } else {
            defaults.removeObject(forKey: Self.keySpkiPin)
        }
        setConnectionMode(.relay)
        clearMtlsKeyMaterial()

        return SkyMuxPairingConfig(
            relay: relay,
            serverName: serverName,
            authToken: authToken,
            pkiDir: pkiDirURL.path,
            edgeEnabled: isEdgeEnabled(),
            alwaysRelay: isAlwaysRelay(),
            relaySpkiPin: spkiPin
        )
    }

    @discardableResult
    public func saveMtlsPairing(
        relayRaw: String,
        serverNameRaw: String,
        caCertPemRaw: String,
        clientCertPemRaw: String,
        clientKeyPemRaw: String
    ) throws -> SkyMuxPairingConfig {
        let relay = try SkyMuxValidator.validateRelay(relayRaw)
        guard !relay.lowercased().hasPrefix("wss://") else {
            throw SkyMuxConfigError.invalidRelay("mTLS pairing requires a host:port relay address, not a WebSocket URL")
        }
        let serverName = try SkyMuxValidator.validateServerName(serverNameRaw)
        let caCertPem = try SkyMuxValidator.validatePemCert(caCertPemRaw, fieldName: "ca_cert_pem")
        let clientCertPem = try SkyMuxValidator.validatePemCert(clientCertPemRaw, fieldName: "client_cert_pem")
        let clientKeyPem = try SkyMuxValidator.validatePemPrivateKey(clientKeyPemRaw)

        try keepCurrentServer(replacedBy: relay)
        try ensurePrivatePkiDir(pkiDirURL)
        try writeOwnerOnlyFile(pkiDirURL.appendingPathComponent(SkyMuxValidator.fileCaCert), content: caCertPem)
        try writeOwnerOnlyFile(pkiDirURL.appendingPathComponent(SkyMuxValidator.fileClientCert), content: clientCertPem)
        try writeOwnerOnlyFile(pkiDirURL.appendingPathComponent(SkyMuxValidator.fileClientKey), content: clientKeyPem)

        try tokenStore.deleteAuthToken()
        defaults.set(relay, forKey: Self.keyRelay)
        defaults.set(serverName, forKey: Self.keyServerName)
        defaults.removeObject(forKey: Self.keySpkiPin)
        setConnectionMode(.relay)

        return SkyMuxPairingConfig(
            relay: relay,
            serverName: serverName,
            authToken: nil,
            pkiDir: pkiDirURL.path,
            edgeEnabled: isEdgeEnabled(),
            alwaysRelay: isAlwaysRelay()
        )
    }

    /// Load the saved configuration. Auth tokens are read exclusively from Keychain.
    public func loadConfig() throws -> SkyMuxPairingConfig? {
        guard let rawRelay = defaults.string(forKey: Self.keyRelay)?.trimmingCharacters(in: .whitespacesAndNewlines),
              !rawRelay.isEmpty else {
            return nil
        }

        let rawServerName = defaults.string(forKey: Self.keyServerName)?.trimmingCharacters(in: .whitespacesAndNewlines)
        let serverName = (rawServerName?.isEmpty == false) ? rawServerName! : SkyMuxValidator.defaultServerName
        let authToken = try tokenStore.loadAuthToken()

        return SkyMuxPairingConfig(
            relay: rawRelay,
            serverName: serverName,
            authToken: authToken,
            pkiDir: pkiDirURL.path,
            edgeEnabled: isEdgeEnabled(),
            alwaysRelay: isAlwaysRelay(),
            relaySpkiPin: defaults.string(forKey: Self.keySpkiPin)
        )
    }

    /// Validate all required fields and credential material before starting the embedded engine.
    public func validateForTunnelStart(_ config: SkyMuxPairingConfig) throws {
        let relay = try SkyMuxValidator.validateRelay(config.relay)
        _ = try SkyMuxValidator.validateServerName(config.serverName)

        if relay.lowercased().hasPrefix("wss://") {
            _ = try SkyMuxValidator.validateAuthToken(config.authToken ?? "")
            _ = try SkyMuxValidator.validateSpkiPin(config.relaySpkiPin)
        } else {
            let pkiDir = config.pkiDir.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !pkiDir.isEmpty else {
                throw SkyMuxConfigError.missingPkiFile("Missing mTLS PKI directory")
            }
            let dirURL = URL(fileURLWithPath: pkiDir, isDirectory: true)
            let requiredFiles: [(String, String)] = [
                (SkyMuxValidator.fileCaCert, "Missing mTLS CA certificate"),
                (SkyMuxValidator.fileClientCert, "Missing mTLS client certificate"),
                (SkyMuxValidator.fileClientKey, "Missing mTLS client private key")
            ]
            for (fileName, message) in requiredFiles {
                let fileURL = dirURL.appendingPathComponent(fileName)
                var isDir: ObjCBool = false
                guard FileManager.default.fileExists(atPath: fileURL.path, isDirectory: &isDir),
                      !isDir.boolValue,
                      let attrs = try? FileManager.default.attributesOfItem(atPath: fileURL.path),
                      let size = attrs[.size] as? NSNumber,
                      size.int64Value > 0 else {
                    throw SkyMuxConfigError.missingPkiFile(message)
                }
            }
            try ensurePrivatePkiDir(dirURL)
            try enforceOwnerOnlyFilePermissions(dirURL.appendingPathComponent(SkyMuxValidator.fileClientKey))
        }
    }

    /// Resolve and validate tunnel startup configuration from `providerConfiguration` and Keychain.
    ///
    /// - Rejects any plaintext `auth_token` in `providerConfiguration`.
    /// - Loads bearer tokens exclusively from `SkyMuxTokenStore` (Keychain), never from
    ///   `providerConfiguration` or `UserDefaults`.
    /// - Keeps `edgeEnabled` off by default unless explicitly opted in.
    public func resolveTunnelStartConfig(
        providerConfiguration: [String: Any]
    ) throws -> SkyMuxPairingConfig {
        try SkyMuxValidator.validateProviderConfiguration(providerConfiguration)

        let stored = try loadConfig()
        let relay = (providerConfiguration[Self.keyRelay] as? String) ?? stored?.relay ?? ""
        let serverName = (providerConfiguration[Self.keyServerName] as? String) ?? stored?.serverName ?? ""
        let pkiDir = (providerConfiguration["pki_dir"] as? String) ?? stored?.pkiDir ?? pkiDirURL.path
        // Edge 1-RTT listener is opt-in and disabled by default unless explicitly enabled.
        let edgeEnabled = (providerConfiguration[Self.keyEdgeEnabled] as? Bool) ?? isEdgeEnabled()
        // The saved choice comes first: iOS Settings can start the tunnel with an older
        // providerConfiguration, which would show nearby sites this iPhone's address.
        let alwaysRelay = (defaults.object(forKey: Self.keyAlwaysRelay) as? Bool)
            ?? (providerConfiguration[Self.keyAlwaysRelay] as? Bool)
            ?? false
        // Auth tokens are loaded exclusively from Keychain, never from providerConfiguration or UserDefaults.
        let authToken = try stored?.authToken ?? tokenStore.loadAuthToken()

        guard !relay.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            throw SkyMuxConfigError.missingConfiguration
        }

        let resolved = SkyMuxPairingConfig(
            relay: relay,
            serverName: serverName,
            authToken: authToken,
            pkiDir: pkiDir,
            edgeEnabled: edgeEnabled,
            alwaysRelay: alwaysRelay,
            relaySpkiPin: (providerConfiguration[Self.keySpkiPin] as? String) ?? stored?.relaySpkiPin
        )
        try validateForTunnelStart(resolved)
        return resolved
    }

    public func clearAll() throws {
        defaults.removeObject(forKey: Self.keyRelay)
        defaults.removeObject(forKey: Self.keyServerName)
        defaults.removeObject(forKey: Self.keySpkiPin)
        defaults.removeObject(forKey: Self.keyMode)
        try tokenStore.deleteAuthToken()
        clearMtlsKeyMaterial()
        try forgetPreviousServer()
    }

    // MARK: - The server before this one

    /// The server used before this one, which can be used again without a new code.
    public func previousServer() -> SkyMuxPairingConfig? {
        guard let relay = defaults.string(forKey: Self.keyPreviousRelay),
              let token = try? previousTokenStore?.loadAuthToken() else {
            return nil
        }
        return SkyMuxPairingConfig(
            relay: relay,
            serverName: defaults.string(forKey: Self.keyPreviousServerName) ?? SkyMuxValidator.defaultServerName,
            authToken: token,
            pkiDir: pkiDirURL.path,
            relaySpkiPin: defaults.string(forKey: Self.keyPreviousSpkiPin)
        )
    }

    /// Switch to the earlier server. The one in use becomes the earlier one.
    @discardableResult
    public func usePreviousServer() throws -> SkyMuxPairingConfig {
        guard let previous = previousServer() else { throw SkyMuxConfigError.missingConfiguration }
        return try saveWsPairing(
            relayRaw: previous.relay,
            serverNameRaw: previous.serverName,
            authTokenRaw: previous.authToken ?? "",
            spkiPinRaw: previous.relaySpkiPin
        )
    }

    /// Only a server with a token can come back: certificates are replaced on disk.
    private func keepCurrentServer(replacedBy relay: String) throws {
        guard let previousTokenStore = previousTokenStore, let current = try loadConfig(), current.relay != relay else {
            return
        }
        guard current.isWss, let token = current.authToken else { return try forgetPreviousServer() }
        try previousTokenStore.saveAuthToken(token)
        defaults.set(current.relay, forKey: Self.keyPreviousRelay)
        defaults.set(current.serverName, forKey: Self.keyPreviousServerName)
        defaults.set(current.relaySpkiPin, forKey: Self.keyPreviousSpkiPin)
    }

    private func forgetPreviousServer() throws {
        for key in [Self.keyPreviousRelay, Self.keyPreviousServerName, Self.keyPreviousSpkiPin] {
            defaults.removeObject(forKey: key)
        }
        try previousTokenStore?.deleteAuthToken()
    }

    // MARK: - The last trip

    /// Left by the tunnel extension when it stops, because the app may not be running then.
    public func recordTrip(_ trip: SkyMuxTrip) {
        defaults.set(try? JSONEncoder().encode(trip), forKey: Self.keyLastTrip)
    }

    public func lastTrip() -> SkyMuxTrip? {
        defaults.data(forKey: Self.keyLastTrip).flatMap { try? JSONDecoder().decode(SkyMuxTrip.self, from: $0) }
    }

    private func clearMtlsKeyMaterial() {
        let fm = FileManager.default
        for name in [SkyMuxValidator.fileClientKey, SkyMuxValidator.fileClientCert, SkyMuxValidator.fileCaCert] {
            let path = pkiDirURL.appendingPathComponent(name).path
            if fm.fileExists(atPath: path) {
                try? fm.removeItem(atPath: path)
            }
        }
    }

    private func ensurePrivatePkiDir(_ dirURL: URL) throws {
        let fm = FileManager.default
        do {
            try fm.createDirectory(
                at: dirURL,
                withIntermediateDirectories: true,
                attributes: [.posixPermissions: NSNumber(value: 0o700)]
            )
            try fm.setAttributes([.posixPermissions: NSNumber(value: 0o700)], ofItemAtPath: dirURL.path)
        } catch {
            throw SkyMuxConfigError.pkiStorageError("Failed to prepare private PKI directory: \(error.localizedDescription)")
        }
    }

    private func enforceOwnerOnlyFilePermissions(_ fileURL: URL) throws {
        var attrs: [FileAttributeKey: Any] = [.posixPermissions: NSNumber(value: 0o600)]
        #if os(iOS)
        attrs[.protectionKey] = FileProtectionType.completeUntilFirstUserAuthentication
        #endif
        do {
            try FileManager.default.setAttributes(attrs, ofItemAtPath: fileURL.path)
        } catch {
            throw SkyMuxConfigError.pkiStorageError("Failed to enforce owner-only permissions on \(fileURL.lastPathComponent): \(error.localizedDescription)")
        }
    }

    private func writeOwnerOnlyFile(_ targetURL: URL, content: String) throws {
        guard let data = content.data(using: .utf8) else {
            throw SkyMuxConfigError.pkiStorageError("Failed to encode \(targetURL.lastPathComponent) as UTF-8")
        }
        let tmpURL = targetURL.deletingLastPathComponent().appendingPathComponent("\(targetURL.lastPathComponent).tmp")

        #if canImport(Darwin)
        let fd = Darwin.open(tmpURL.path, O_WRONLY | O_CREAT | O_TRUNC, mode_t(0o600))
        guard fd >= 0 else {
            throw SkyMuxConfigError.pkiStorageError("Failed to open temporary file for \(targetURL.lastPathComponent) (errno \(errno))")
        }
        defer {
            // If rename failed before closing, clean up temp file.
            if FileManager.default.fileExists(atPath: tmpURL.path) {
                try? FileManager.default.removeItem(at: tmpURL)
            }
        }
        _ = Darwin.fchmod(fd, mode_t(0o600))
        let writeOK = data.withUnsafeBytes { rawBuf -> Bool in
            guard let base = rawBuf.baseAddress else { return true }
            var remaining = rawBuf.count
            var offset = 0
            while remaining > 0 {
                let written = Darwin.write(fd, base.advanced(by: offset), remaining)
                if written < 0 {
                    if errno == EINTR { continue }
                    return false
                }
                remaining -= written
                offset += written
            }
            return true
        }
        let syncOK = writeOK && (Darwin.fsync(fd) == 0)
        _ = Darwin.close(fd)
        guard syncOK else {
            throw SkyMuxConfigError.pkiStorageError("Failed to write \(targetURL.lastPathComponent)")
        }
        guard Darwin.rename(tmpURL.path, targetURL.path) == 0 else {
            throw SkyMuxConfigError.pkiStorageError("Failed to atomically install \(targetURL.lastPathComponent) (errno \(errno))")
        }
        try enforceOwnerOnlyFilePermissions(targetURL)
        #else
        var attrs: [FileAttributeKey: Any] = [.posixPermissions: NSNumber(value: 0o600)]
        #if os(iOS)
        attrs[.protectionKey] = FileProtectionType.completeUntilFirstUserAuthentication
        #endif
        guard FileManager.default.createFile(atPath: tmpURL.path, contents: data, attributes: attrs) else {
            throw SkyMuxConfigError.pkiStorageError("Failed to create temporary file for \(targetURL.lastPathComponent)")
        }
        do {
            if FileManager.default.fileExists(atPath: targetURL.path) {
                try FileManager.default.removeItem(at: targetURL)
            }
            try FileManager.default.moveItem(at: tmpURL, to: targetURL)
            try enforceOwnerOnlyFilePermissions(targetURL)
        } catch {
            try? FileManager.default.removeItem(at: tmpURL)
            throw SkyMuxConfigError.pkiStorageError("Failed to install \(targetURL.lastPathComponent): \(error.localizedDescription)")
        }
        #endif
    }
}
