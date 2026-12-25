import Foundation
import XCTest
@testable import SkyMuxIOSCore

/// In-memory stand-in for `SkyMuxKeychainTokenStore` so unit tests can verify
/// Keychain-only auth token semantics without touching the host Keychain.
private final class InMemoryTokenStore: SkyMuxTokenStore {
    var storedToken: String?
    var saveCount = 0
    var loadCount = 0
    var deleteCount = 0
    var forcedError: Error?

    func saveAuthToken(_ token: String) throws {
        if let err = forcedError { throw err }
        saveCount += 1
        storedToken = token
    }

    func loadAuthToken() throws -> String? {
        if let err = forcedError { throw err }
        loadCount += 1
        return storedToken
    }

    func deleteAuthToken() throws {
        if let err = forcedError { throw err }
        deleteCount += 1
        storedToken = nil
    }
}

final class SkyMuxIOSCoreTests: XCTestCase {
    private var suiteName: String!
    private var defaults: UserDefaults!
    private var tokenStore: InMemoryTokenStore!
    private var tempRootURL: URL!
    private var pkiDirURL: URL!
    private var store: SkyMuxCredentialStore!

    private let sampleCaPem = """
    -----BEGIN CERTIFICATE-----
    MIIB+TCCAWSgAwIBAgIUQ2FDZXJ0U2FtcGxl
    -----END CERTIFICATE-----
    """

    private let sampleClientCertPem = """
    -----BEGIN CERTIFICATE-----
    MIIB+TCCAWSgAwIBAgIUQ2xpZW50Q2VydFNhbXBsZQ==
    -----END CERTIFICATE-----
    """

    private let sampleClientKeyPem = """
    -----BEGIN PRIVATE KEY-----
    MC4CAQAwBQYDK2VwBCIEIN0SamplePrivateKeyMaterial
    -----END PRIVATE KEY-----
    """

    override func setUpWithError() throws {
        try super.setUpWithError()
        suiteName = "dev.skymux.ios.tests.\(UUID().uuidString)"
        defaults = UserDefaults(suiteName: suiteName)!
        defaults.removePersistentDomain(forName: suiteName)
        tokenStore = InMemoryTokenStore()
        tempRootURL = FileManager.default.temporaryDirectory
            .appendingPathComponent("skymux-ios-tests-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tempRootURL, withIntermediateDirectories: true)
        pkiDirURL = tempRootURL.appendingPathComponent("pki", isDirectory: true)
        store = SkyMuxCredentialStore(defaults: defaults, tokenStore: tokenStore, pkiDirURL: pkiDirURL)
    }

    override func tearDownWithError() throws {
        if let suiteName = suiteName {
            defaults?.removePersistentDomain(forName: suiteName)
        }
        if let tempRootURL = tempRootURL, FileManager.default.fileExists(atPath: tempRootURL.path) {
            try? FileManager.default.removeItem(at: tempRootURL)
        }
        store = nil
        tokenStore = nil
        defaults = nil
        suiteName = nil
        tempRootURL = nil
        pkiDirURL = nil
        try super.tearDownWithError()
    }

    // MARK: - Helpers

    private func assertThrowsConfigError(
        _ expected: SkyMuxConfigError,
        file: StaticString = #filePath,
        line: UInt = #line,
        _ expression: () throws -> Void
    ) {
        XCTAssertThrowsError(try expression(), file: file, line: line) { error in
            XCTAssertEqual(error as? SkyMuxConfigError, expected, file: file, line: line)
        }
    }

    private func posixPermissions(of url: URL) throws -> Int {
        let attrs = try FileManager.default.attributesOfItem(atPath: url.path)
        let perms = try XCTUnwrap(attrs[.posixPermissions] as? NSNumber)
        return perms.intValue & 0o777
    }

    // MARK: - SkyMuxValidator: Relay validation

    func testValidateRelayAcceptsValidWssUrls() throws {
        XCTAssertEqual(
            try SkyMuxValidator.validateRelay("wss://relay.example.com"),
            "wss://relay.example.com"
        )
        XCTAssertEqual(
            try SkyMuxValidator.validateRelay("  wss://relay.example.com:443/ws  "),
            "wss://relay.example.com:443/ws"
        )
        XCTAssertEqual(
            try SkyMuxValidator.validateRelay("wss://relay.example.com:8443/skymux?v=1"),
            "wss://relay.example.com:8443/skymux?v=1"
        )
        XCTAssertEqual(
            try SkyMuxValidator.validateRelay("WSS://relay.example.com:443"),
            "WSS://relay.example.com:443"
        )
        XCTAssertEqual(
            try SkyMuxValidator.validateRelay("wss://[::1]:8443/ws"),
            "wss://[::1]:8443/ws"
        )
    }

    func testValidateRelayAcceptsValidMtlsHostPort() throws {
        XCTAssertEqual(
            try SkyMuxValidator.validateRelay("relay.example.com:4433"),
            "relay.example.com:4433"
        )
        XCTAssertEqual(
            try SkyMuxValidator.validateRelay("  203.0.113.10:4433  "),
            "203.0.113.10:4433"
        )
        XCTAssertEqual(
            try SkyMuxValidator.validateRelay("[2001:db8::1]:4433"),
            "[2001:db8::1]:4433"
        )
        XCTAssertEqual(
            try SkyMuxValidator.validateRelay("relay.example.com:1"),
            "relay.example.com:1"
        )
        XCTAssertEqual(
            try SkyMuxValidator.validateRelay("relay.example.com:65535"),
            "relay.example.com:65535"
        )
    }

    func testValidateRelayRejectsPlaintextWsScheme() {
        let plaintextCases = [
            "ws://relay.example.com",
            "ws://relay.example.com:8080/ws",
            "WS://relay.example.com/ws",
            "  wS://relay.example.com:443/ws  ",
        ]
        for candidate in plaintextCases {
            assertThrowsConfigError(.plaintextWebSocketDisallowed) {
                _ = try SkyMuxValidator.validateRelay(candidate)
            }
        }
    }

    func testValidateRelayRejectsUnsupportedSchemes() {
        let unsupported = [
            "http://relay.example.com",
            "https://relay.example.com",
            "tcp://relay.example.com:4433",
            "ftp://relay.example.com:21",
        ]
        for candidate in unsupported {
            assertThrowsConfigError(.unsupportedRelayScheme) {
                _ = try SkyMuxValidator.validateRelay(candidate)
            }
        }
    }

    func testValidateRelayRejectsEmptyMalformedAndControlChars() {
        let invalid = [
            "",
            "   ",
            "\t\n",
            "relay.example.com",
            "relay.example.com:",
            ":4433",
            "relay.example.com:0",
            "relay.example.com:65536",
            "relay.example.com:99999",
            "relay.example.com:-1",
            "relay.example.com:abc",
            "2001:db8::1:4433",
            "[2001:db8::1:4433",
            "[2001:db8::1]4433",
            "[]:4433",
            "[::1]:0",
            "[::1]:65536",
            "[::1]:abc",
            "wss://",
            "wss:///ws",
            "wss://relay.example.com:0",
            "wss://relay.example.com:65536",
            "wss://relay.example.com:abc",
            "wss://relay.example.com:-1",
            "wss://relay.example.com/ws\nInjected: true",
            "wss://relay.example.com/ws\r\nX-Injected: 1",
            "wss://relay.example.com/w s",
            "wss://relay.example.com\t/ws",
            "wss://relay.example.com/\u{0000}ws",
            "wss://relay.example.com/\u{007F}ws",
            "relay.example.com :4433",
            "relay.example.com:4433\u{0007}",
        ]
        for candidate in invalid {
            XCTAssertThrowsError(try SkyMuxValidator.validateRelay(candidate), "Expected rejection for \(candidate.debugDescription)") { error in
                guard case .invalidRelay = error as? SkyMuxConfigError else {
                    XCTFail("Expected .invalidRelay for \(candidate.debugDescription), got \(error)")
                    return
                }
            }
        }
    }

    // MARK: - SkyMuxValidator: Server name & auth token

    func testValidateServerNameAcceptsValidAndRejectsEmptyOrControlChars() throws {
        XCTAssertEqual(try SkyMuxValidator.validateServerName("localhost"), "localhost")
        XCTAssertEqual(try SkyMuxValidator.validateServerName("  relay.skymux.dev  "), "relay.skymux.dev")

        for bad in ["", "   ", "relay skymux.dev", "relay\n.skymux.dev", "relay\r\n.skymux.dev", "relay\t.skymux.dev", "relay\u{0000}.dev", "relay\u{007F}.dev"] {
            XCTAssertThrowsError(try SkyMuxValidator.validateServerName(bad)) { error in
                guard case .invalidServerName = error as? SkyMuxConfigError else {
                    XCTFail("Expected .invalidServerName for \(bad.debugDescription), got \(error)")
                    return
                }
            }
        }
    }

    func testValidateAuthTokenAcceptsValidAndRejectsEmptyOrControlChars() throws {
        XCTAssertEqual(try SkyMuxValidator.validateAuthToken("tok_abc123-XYZ_789"), "tok_abc123-XYZ_789")
        XCTAssertEqual(try SkyMuxValidator.validateAuthToken("  secret.jwt.token\r\n"), "secret.jwt.token")

        for bad in ["", "   ", "Bearer token-with-space", "tok\nX-Injected: 1", "tok\r\nX-Injected: 1", "tok\t123", "tok\u{0000}123", "tok\u{007F}123"] {
            XCTAssertThrowsError(try SkyMuxValidator.validateAuthToken(bad)) { error in
                guard case .invalidAuthToken = error as? SkyMuxConfigError else {
                    XCTFail("Expected .invalidAuthToken for \(bad.debugDescription), got \(error)")
                    return
                }
            }
        }
    }

    // MARK: - SkyMuxValidator: PEM validation

    func testValidatePemCertAcceptsValidAndRejectsMalformedWithFieldName() throws {
        let padded = "\n\(sampleCaPem)\n"
        XCTAssertEqual(try SkyMuxValidator.validatePemCert(padded, fieldName: "ca_cert_pem"), sampleCaPem)

        let badCerts = [
            "",
            "   ",
            "not a pem",
            "-----BEGIN CERTIFICATE-----\nMIIB",
            "MIIB\n-----END CERTIFICATE-----",
            sampleClientKeyPem,
        ]
        for candidate in badCerts {
            assertThrowsConfigError(.invalidPemCertificate("client_cert_pem")) {
                _ = try SkyMuxValidator.validatePemCert(candidate, fieldName: "client_cert_pem")
            }
        }
    }

    func testValidatePemPrivateKeyAcceptsPkcs8RsaAndEcAndRejectsMalformed() throws {
        let pkcs8 = sampleClientKeyPem
        let rsa = "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA\n-----END RSA PRIVATE KEY-----"
        let ec = "  -----BEGIN EC PRIVATE KEY-----\nMHcCAQEEIA==\n-----END EC PRIVATE KEY-----  "

        XCTAssertEqual(try SkyMuxValidator.validatePemPrivateKey(pkcs8), pkcs8)
        XCTAssertEqual(try SkyMuxValidator.validatePemPrivateKey(rsa), rsa)
        XCTAssertEqual(try SkyMuxValidator.validatePemPrivateKey(ec), ec.trimmingCharacters(in: .whitespacesAndNewlines))

        let badKeys = [
            "",
            "   ",
            "not a key",
            sampleCaPem,
            "-----BEGIN PRIVATE KEY-----\nMIIB",
            "MIIB\n-----END PRIVATE KEY-----",
            "-----BEGIN PUBLIC KEY-----\nMIIB\n-----END PUBLIC KEY-----",
        ]
        for candidate in badKeys {
            assertThrowsConfigError(.invalidPemPrivateKey) {
                _ = try SkyMuxValidator.validatePemPrivateKey(candidate)
            }
        }
    }

    // MARK: - SkyMuxValidator: Engine payload & accel_listen opt-in

    func testBuildEnginePayloadOmitsAccelListenByDefault() throws {
        let config = SkyMuxPairingConfig(
            relay: "wss://relay.example.com:443/ws",
            serverName: "relay.example.com",
            authToken: "secret-token-123",
            pkiDir: pkiDirURL.path
        )
        XCTAssertFalse(config.edgeEnabled)
        XCTAssertTrue(config.isWss)

        let payload = try SkyMuxValidator.buildEnginePayload(config: config)
        XCTAssertEqual(payload["relay"] as? String, "wss://relay.example.com:443/ws")
        XCTAssertEqual(payload["server_name"] as? String, "relay.example.com")
        XCTAssertEqual(payload["auth_token"] as? String, "secret-token-123")
        XCTAssertEqual(payload["carriers"] as? Int, SkyMuxValidator.defaultCarriers)
        XCTAssertEqual(payload["socks_listen"] as? String, SkyMuxValidator.defaultSocksListen)
        XCTAssertEqual(payload["http_listen"] as? String, SkyMuxValidator.defaultHttpListen)
        XCTAssertNil(payload["control_listen"], "the unauthenticated control port must stay closed on iPhone")
        XCTAssertNil(payload["accel_listen"], "accel_listen must be omitted when edgeEnabled is false")
        XCTAssertEqual(payload["always_relay"] as? Bool, false)
        XCTAssertNil(payload["ca_cert_path"])
        XCTAssertNil(payload["cert_path"])
        XCTAssertNil(payload["key_path"])
    }

    func testBuildEnginePayloadIncludesAccelListenWhenOptedIn() throws {
        let config = SkyMuxPairingConfig(
            relay: "wss://relay.example.com:443/ws",
            serverName: "relay.example.com",
            authToken: "secret-token-123",
            pkiDir: pkiDirURL.path,
            edgeEnabled: true
        )
        let payload = try SkyMuxValidator.buildEnginePayload(config: config)
        XCTAssertEqual(payload["accel_listen"] as? String, SkyMuxValidator.defaultAccelListen)
    }

    func testBuildEnginePayloadForMtlsIncludesPkiPathsAndRejectsMissingPkiDir() throws {
        let config = SkyMuxPairingConfig(
            relay: "relay.example.com:4433",
            serverName: "relay.example.com",
            authToken: nil,
            pkiDir: pkiDirURL.path,
            edgeEnabled: false
        )
        XCTAssertFalse(config.isWss)

        let payload = try SkyMuxValidator.buildEnginePayload(config: config)
        XCTAssertEqual(payload["ca_cert_path"] as? String, "\(pkiDirURL.path)/ca.crt")
        XCTAssertEqual(payload["cert_path"] as? String, "\(pkiDirURL.path)/client.crt")
        XCTAssertEqual(payload["key_path"] as? String, "\(pkiDirURL.path)/client.key")
        XCTAssertNil(payload["auth_token"])
        XCTAssertNil(payload["accel_listen"])

        let missingPki = SkyMuxPairingConfig(
            relay: "relay.example.com:4433",
            serverName: "relay.example.com",
            authToken: nil,
            pkiDir: "   "
        )
        XCTAssertThrowsError(try SkyMuxValidator.buildEnginePayload(config: missingPki)) { error in
            guard case .missingPkiFile = error as? SkyMuxConfigError else {
                XCTFail("Expected .missingPkiFile, got \(error)")
                return
            }
        }
    }

    func testBuildEnginePayloadRejectsMissingRequiredFieldsAndPlaintextWs() {
        assertThrowsConfigError(.plaintextWebSocketDisallowed) {
            _ = try SkyMuxValidator.buildEnginePayload(config: SkyMuxPairingConfig(
                relay: "ws://relay.example.com/ws",
                serverName: "relay.example.com",
                authToken: "tok",
                pkiDir: pkiDirURL.path
            ))
        }

        XCTAssertThrowsError(try SkyMuxValidator.buildEnginePayload(config: SkyMuxPairingConfig(
            relay: "wss://relay.example.com/ws",
            serverName: "relay.example.com",
            authToken: nil,
            pkiDir: pkiDirURL.path
        ))) { error in
            guard case .invalidAuthToken = error as? SkyMuxConfigError else {
                XCTFail("Expected .invalidAuthToken, got \(error)")
                return
            }
        }

        XCTAssertThrowsError(try SkyMuxValidator.buildEnginePayload(config: SkyMuxPairingConfig(
            relay: "wss://relay.example.com/ws",
            serverName: "   ",
            authToken: "tok",
            pkiDir: pkiDirURL.path
        ))) { error in
            guard case .invalidServerName = error as? SkyMuxConfigError else {
                XCTFail("Expected .invalidServerName, got \(error)")
                return
            }
        }
    }

    // MARK: - providerConfiguration plaintext auth_token rejection

    func testValidateProviderConfigurationRejectsPlaintextAuthToken() {
        let forbiddenConfigs: [[String: Any]] = [
            ["auth_token": "secret-bearer-token"],
            ["auth_token": "  padded-secret  "],
            ["auth_token": Data("secret".utf8)],
            ["auth_token": 12345],
            ["auth_token": true],
            ["auth_token": ["secret"]],
        ]

        for cfg in forbiddenConfigs {
            assertThrowsConfigError(.plaintextAuthTokenForbidden) {
                try SkyMuxValidator.validateProviderConfiguration(cfg)
            }
        }

        let nsError = SkyMuxConfigError.plaintextAuthTokenForbidden.asNSError()
        XCTAssertEqual(nsError.domain, "dev.skymux.PacketTunnel")
        XCTAssertEqual(nsError.code, 1007)
    }

    func testValidateProviderConfigurationAllowsAbsentNullOrEmptyAuthToken() throws {
        try SkyMuxValidator.validateProviderConfiguration([:])
        try SkyMuxValidator.validateProviderConfiguration(["relay": "wss://relay.example.com/ws"])
        try SkyMuxValidator.validateProviderConfiguration(["auth_token": NSNull()])
        try SkyMuxValidator.validateProviderConfiguration(["auth_token": ""])
        try SkyMuxValidator.validateProviderConfiguration(["auth_token": "   \t\n  "])
    }

    // MARK: - SkyMuxCredentialStore: Keychain-only WSS storage

    func testSaveWsPairingStoresTokenOnlyInTokenStoreNeverUserDefaults() throws {
        let saved = try store.saveWsPairing(
            relayRaw: "wss://relay.example.com:443/ws",
            serverNameRaw: "relay.example.com",
            authTokenRaw: "keychain-only-token"
        )

        XCTAssertEqual(saved.relay, "wss://relay.example.com:443/ws")
        XCTAssertEqual(saved.serverName, "relay.example.com")
        XCTAssertEqual(saved.authToken, "keychain-only-token")
        XCTAssertFalse(saved.edgeEnabled)

        XCTAssertEqual(tokenStore.storedToken, "keychain-only-token")
        XCTAssertEqual(tokenStore.saveCount, 1)
        XCTAssertNil(defaults.object(forKey: SkyMuxCredentialStore.keyAuthToken))
        XCTAssertEqual(defaults.string(forKey: SkyMuxCredentialStore.keyRelay), "wss://relay.example.com:443/ws")
        XCTAssertEqual(defaults.string(forKey: SkyMuxCredentialStore.keyServerName), "relay.example.com")

        let loaded = try XCTUnwrap(try store.loadConfig())
        XCTAssertEqual(loaded, saved)
    }

    func testImportPairingBundleWssAndValidationErrors() throws {
        let validJson = """
        {
          "relay": "wss://relay.example.com:8443/ws",
          "server_name": "relay.example.com",
          "auth_token": "bundle-token-xyz"
        }
        """
        let config = try store.importPairingBundle(jsonString: validJson)
        XCTAssertEqual(config.relay, "wss://relay.example.com:8443/ws")
        XCTAssertEqual(config.authToken, "bundle-token-xyz")
        XCTAssertEqual(tokenStore.storedToken, "bundle-token-xyz")
        XCTAssertNil(defaults.object(forKey: SkyMuxCredentialStore.keyAuthToken))

        // Reject plaintext ws:// bundle
        assertThrowsConfigError(.plaintextWebSocketDisallowed) {
            try store.importPairingBundle(jsonString: """
            {"relay": "ws://relay.example.com/ws", "auth_token": "tok"}
            """)
        }

        // Reject missing relay
        XCTAssertThrowsError(try store.importPairingBundle(jsonString: """
        {"server_name": "relay.example.com", "auth_token": "tok"}
        """)) { error in
            guard case .invalidRelay = error as? SkyMuxConfigError else {
                XCTFail("Expected .invalidRelay, got \(error)")
                return
            }
        }

        // Reject missing auth_token for wss://
        XCTAssertThrowsError(try store.importPairingBundle(jsonString: """
        {"relay": "wss://relay.example.com/ws", "server_name": "relay.example.com"}
        """)) { error in
            guard case .invalidAuthToken = error as? SkyMuxConfigError else {
                XCTFail("Expected .invalidAuthToken, got \(error)")
                return
            }
        }

        // Reject empty and malformed JSON
        for badJson in ["", "   ", "{not json", "[\"array\"]"] {
            XCTAssertThrowsError(try store.importPairingBundle(jsonString: badJson)) { error in
                guard case .invalidPairingJson = error as? SkyMuxConfigError else {
                    XCTFail("Expected .invalidPairingJson for \(badJson.debugDescription), got \(error)")
                    return
                }
            }
        }
    }

    // MARK: - SkyMuxCredentialStore: mTLS PEM storage & 0600 permissions

    func testSaveMtlsPairingWritesOwnerOnlyFilesAndDeletesKeychainToken() throws {
        // Pre-populate a Keychain token to ensure switching to mTLS deletes it.
        tokenStore.storedToken = "stale-ws-token"

        let saved = try store.saveMtlsPairing(
            relayRaw: "relay.example.com:4433",
            serverNameRaw: "relay.example.com",
            caCertPemRaw: sampleCaPem,
            clientCertPemRaw: sampleClientCertPem,
            clientKeyPemRaw: sampleClientKeyPem
        )

        XCTAssertEqual(saved.relay, "relay.example.com:4433")
        XCTAssertNil(saved.authToken)
        XCTAssertNil(tokenStore.storedToken, "Switching to mTLS must delete stale Keychain auth token")
        XCTAssertEqual(tokenStore.deleteCount, 1)

        // Verify directory is 0700 and all three PEM files are 0600
        XCTAssertEqual(try posixPermissions(of: pkiDirURL), 0o700)
        for fileName in [SkyMuxValidator.fileCaCert, SkyMuxValidator.fileClientCert, SkyMuxValidator.fileClientKey] {
            let fileURL = pkiDirURL.appendingPathComponent(fileName)
            XCTAssertTrue(FileManager.default.fileExists(atPath: fileURL.path), "Expected \(fileName) to exist")
            XCTAssertEqual(
                try posixPermissions(of: fileURL),
                0o600,
                "Expected \(fileName) to have 0600 owner-only permissions"
            )
        }

        // Validate for tunnel start succeeds
        try store.validateForTunnelStart(saved)

        // Loosen permissions on client.key and pkiDir, then verify validateForTunnelStart tightens them back
        let clientKeyURL = pkiDirURL.appendingPathComponent(SkyMuxValidator.fileClientKey)
        try FileManager.default.setAttributes([.posixPermissions: NSNumber(value: 0o644)], ofItemAtPath: clientKeyURL.path)
        try FileManager.default.setAttributes([.posixPermissions: NSNumber(value: 0o755)], ofItemAtPath: pkiDirURL.path)
        XCTAssertEqual(try posixPermissions(of: clientKeyURL), 0o644)
        XCTAssertEqual(try posixPermissions(of: pkiDirURL), 0o755)

        try store.validateForTunnelStart(saved)
        XCTAssertEqual(try posixPermissions(of: clientKeyURL), 0o600)
        XCTAssertEqual(try posixPermissions(of: pkiDirURL), 0o700)
    }

    func testImportPairingBundleMtlsValidatesRequiredPems() throws {
        let validBundleObj: [String: String] = [
            "relay": "relay.example.com:4433",
            "server_name": "relay.example.com",
            "ca_cert_pem": sampleCaPem,
            "client_cert_pem": sampleClientCertPem,
            "client_key_pem": sampleClientKeyPem,
        ]
        let validData = try JSONSerialization.data(withJSONObject: validBundleObj)
        let validJson = try XCTUnwrap(String(data: validData, encoding: .utf8))

        let saved = try store.importPairingBundle(jsonString: validJson)
        XCTAssertEqual(saved.relay, "relay.example.com:4433")
        XCTAssertEqual(
            try posixPermissions(of: pkiDirURL.appendingPathComponent(SkyMuxValidator.fileClientKey)),
            0o600
        )

        // Missing ca_cert_pem
        assertThrowsConfigError(.invalidPemCertificate("ca_cert_pem")) {
            try store.importPairingBundle(jsonString: """
            {"relay": "relay.example.com:4433", "client_cert_pem": "x", "client_key_pem": "y"}
            """)
        }

        // Missing client_cert_pem
        assertThrowsConfigError(.invalidPemCertificate("client_cert_pem")) {
            let obj: [String: String] = [
                "relay": "relay.example.com:4433",
                "ca_cert_pem": sampleCaPem,
                "client_key_pem": sampleClientKeyPem,
            ]
            let data = try JSONSerialization.data(withJSONObject: obj)
            try store.importPairingBundle(jsonString: String(data: data, encoding: .utf8)!)
        }

        // Missing client_key_pem
        assertThrowsConfigError(.invalidPemPrivateKey) {
            let obj: [String: String] = [
                "relay": "relay.example.com:4433",
                "ca_cert_pem": sampleCaPem,
                "client_cert_pem": sampleClientCertPem,
            ]
            let data = try JSONSerialization.data(withJSONObject: obj)
            try store.importPairingBundle(jsonString: String(data: data, encoding: .utf8)!)
        }
    }

    func testValidateForTunnelStartRejectsMissingOrEmptyMtlsFiles() throws {
        let config = SkyMuxPairingConfig(
            relay: "relay.example.com:4433",
            serverName: "relay.example.com",
            authToken: nil,
            pkiDir: pkiDirURL.path
        )
        try FileManager.default.createDirectory(at: pkiDirURL, withIntermediateDirectories: true)

        // Missing ca.crt
        XCTAssertThrowsError(try store.validateForTunnelStart(config)) { error in
            guard case .missingPkiFile = error as? SkyMuxConfigError else {
                XCTFail("Expected .missingPkiFile, got \(error)")
                return
            }
        }

        // Create ca.crt, missing client.crt
        try sampleCaPem.write(to: pkiDirURL.appendingPathComponent(SkyMuxValidator.fileCaCert), atomically: true, encoding: .utf8)
        XCTAssertThrowsError(try store.validateForTunnelStart(config)) { error in
            guard case .missingPkiFile = error as? SkyMuxConfigError else {
                XCTFail("Expected .missingPkiFile, got \(error)")
                return
            }
        }

        // Create client.crt and an empty client.key
        try sampleClientCertPem.write(to: pkiDirURL.appendingPathComponent(SkyMuxValidator.fileClientCert), atomically: true, encoding: .utf8)
        try "".write(to: pkiDirURL.appendingPathComponent(SkyMuxValidator.fileClientKey), atomically: true, encoding: .utf8)
        XCTAssertThrowsError(try store.validateForTunnelStart(config)) { error in
            guard case .missingPkiFile = error as? SkyMuxConfigError else {
                XCTFail("Expected .missingPkiFile for empty client.key, got \(error)")
                return
            }
        }
    }

    func testSwitchingFromMtlsToWssClearsMtlsKeyMaterialAndClearAllWipesEverything() throws {
        try store.saveMtlsPairing(
            relayRaw: "relay.example.com:4433",
            serverNameRaw: "relay.example.com",
            caCertPemRaw: sampleCaPem,
            clientCertPemRaw: sampleClientCertPem,
            clientKeyPemRaw: sampleClientKeyPem
        )
        XCTAssertTrue(FileManager.default.fileExists(atPath: pkiDirURL.appendingPathComponent(SkyMuxValidator.fileClientKey).path))

        try store.saveWsPairing(
            relayRaw: "wss://relay.example.com/ws",
            serverNameRaw: "relay.example.com",
            authTokenRaw: "fresh-ws-token"
        )
        for name in [SkyMuxValidator.fileCaCert, SkyMuxValidator.fileClientCert, SkyMuxValidator.fileClientKey] {
            XCTAssertFalse(FileManager.default.fileExists(atPath: pkiDirURL.appendingPathComponent(name).path))
        }
        XCTAssertEqual(tokenStore.storedToken, "fresh-ws-token")

        try store.clearAll()
        XCTAssertNil(try store.loadConfig())
        XCTAssertNil(tokenStore.storedToken)
    }

    // MARK: - Tunnel startup resolution (PacketTunnelProvider path)

    func testResolveTunnelStartConfigRejectsPlaintextAuthTokenInProviderConfiguration() throws {
        try store.saveWsPairing(
            relayRaw: "wss://relay.example.com/ws",
            serverNameRaw: "relay.example.com",
            authTokenRaw: "keychain-token"
        )

        assertThrowsConfigError(.plaintextAuthTokenForbidden) {
            _ = try store.resolveTunnelStartConfig(providerConfiguration: [
                "relay": "wss://relay.example.com/ws",
                "auth_token": "plaintext-token-should-fail",
            ])
        }
    }

    func testResolveTunnelStartConfigUsesKeychainTokenAndDefaultsEdgeOff() throws {
        try store.saveWsPairing(
            relayRaw: "wss://relay.example.com/ws",
            serverNameRaw: "relay.example.com",
            authTokenRaw: "keychain-token-abc"
        )

        let resolved = try store.resolveTunnelStartConfig(providerConfiguration: [:])
        XCTAssertEqual(resolved.relay, "wss://relay.example.com/ws")
        XCTAssertEqual(resolved.authToken, "keychain-token-abc")
        XCTAssertFalse(resolved.edgeEnabled)

        let payload = try SkyMuxValidator.buildEnginePayload(config: resolved)
        XCTAssertEqual(payload["auth_token"] as? String, "keychain-token-abc")
        XCTAssertNil(payload["accel_listen"])
    }

    func testResolveTunnelStartConfigHonorsEdgeOptInFromStoreAndProviderConfiguration() throws {
        try store.saveWsPairing(
            relayRaw: "wss://relay.example.com/ws",
            serverNameRaw: "relay.example.com",
            authTokenRaw: "keychain-token-abc"
        )

        // Opt-in via stored preference
        XCTAssertFalse(store.isEdgeEnabled())
        store.setEdgeEnabled(true)
        XCTAssertTrue(store.isEdgeEnabled())

        let fromStore = try store.resolveTunnelStartConfig(providerConfiguration: [:])
        XCTAssertTrue(fromStore.edgeEnabled)
        let storePayload = try SkyMuxValidator.buildEnginePayload(config: fromStore)
        XCTAssertEqual(storePayload["accel_listen"] as? String, SkyMuxValidator.defaultAccelListen)

        // Explicit providerConfiguration false overrides stored true
        let disabledOverride = try store.resolveTunnelStartConfig(providerConfiguration: ["edge_enabled": false])
        XCTAssertFalse(disabledOverride.edgeEnabled)
        let disabledPayload = try SkyMuxValidator.buildEnginePayload(config: disabledOverride)
        XCTAssertNil(disabledPayload["accel_listen"])

        // Explicit providerConfiguration true overrides stored false
        store.setEdgeEnabled(false)
        let enabledOverride = try store.resolveTunnelStartConfig(providerConfiguration: ["edge_enabled": true])
        XCTAssertTrue(enabledOverride.edgeEnabled)
        let enabledPayload = try SkyMuxValidator.buildEnginePayload(config: enabledOverride)
        XCTAssertEqual(enabledPayload["accel_listen"] as? String, SkyMuxValidator.defaultAccelListen)
    }

    func testResolveTunnelStartConfigRejectsMissingConfigAndPlaintextWsOverride() {
        assertThrowsConfigError(.missingConfiguration) {
            _ = try store.resolveTunnelStartConfig(providerConfiguration: [:])
        }

        assertThrowsConfigError(.plaintextWebSocketDisallowed) {
            _ = try store.resolveTunnelStartConfig(providerConfiguration: [
                "relay": "ws://relay.example.com/ws",
                "server_name": "relay.example.com",
            ])
        }
    }

    // MARK: - Modes, certificate pin and tunnel failures

    func testModeFollowsTheSavedServer() throws {
        XCTAssertEqual(store.connectionMode(), .direct)
        store.setConnectionMode(.relay)
        XCTAssertEqual(store.connectionMode(), .direct, "Boost needs a server")

        try store.saveWsPairing(relayRaw: "wss://relay.example.com", serverNameRaw: "relay.example.com", authTokenRaw: "t")
        XCTAssertEqual(store.connectionMode(), .relay)
        store.setConnectionMode(.direct)
        XCTAssertEqual(store.connectionMode(), .direct)
        try store.clearAll()
        XCTAssertEqual(store.connectionMode(), .direct)
    }

    func testDirectPayloadCarriesNoServerOrControlPort() {
        let payload = SkyMuxValidator.buildDirectEnginePayload()
        XCTAssertEqual(Set(payload.keys), ["mode", "socks_listen", "http_listen"])
        XCTAssertEqual(payload["mode"] as? String, "direct")
    }

    func testCertificatePinReachesTheEngineAndIsNeverSilentlyDropped() throws {
        let digest = Data(repeating: 7, count: 32).base64EncodedString()
        try store.importPairingBundle(jsonString: """
        {"relay":"wss://relay.example.com/mux","auth_token":"t","relay_spki_pin_sha256":"SHA256:\(digest)"}
        """)
        let config = try XCTUnwrap(try store.loadConfig())
        XCTAssertEqual(config.serverName, "relay.example.com")
        let provider = try SkyMuxProviderConfigurationBuilder.buildProviderConfiguration(
            config: config, appGroupIdentifier: nil, keychainAccessGroup: nil
        )
        XCTAssertNil(provider["auth_token"])
        let payload = try SkyMuxValidator.buildEnginePayload(
            config: store.resolveTunnelStartConfig(providerConfiguration: provider)
        )
        XCTAssertEqual(payload["relay_spki_pin_sha256"] as? String, "sha256/\(digest)")

        XCTAssertThrowsError(try store.importPairingBundle(jsonString: """
        {"relay":"wss://other.example.com/mux","auth_token":"t","relay_spki_pin_sha256":"sha256/short"}
        """))
        XCTAssertEqual(try store.loadConfig()?.relay, "wss://relay.example.com/mux", "a bad pin must change nothing")
    }

    func testChoiceToAlwaysUseTheRelayReachesTheEngine() throws {
        try store.importPairingBundle(jsonString: #"{"relay":"wss://relay.example.com/mux","auth_token":"t"}"#)
        func provider() throws -> [String: Any] {
            try SkyMuxProviderConfigurationBuilder.buildProviderConfiguration(
                config: XCTUnwrap(try store.loadConfig()), appGroupIdentifier: nil, keychainAccessGroup: nil
            )
        }
        func engineAlwaysUsesRelay(_ provider: [String: Any]) throws -> Bool? {
            let config = try store.resolveTunnelStartConfig(providerConfiguration: provider)
            return try SkyMuxValidator.buildEnginePayload(config: config)["always_relay"] as? Bool
        }

        let before = try provider()
        XCTAssertEqual(before["always_relay"] as? Bool, false)
        XCTAssertEqual(try engineAlwaysUsesRelay(before), false)
        XCTAssertEqual(try engineAlwaysUsesRelay(["always_relay": true]), true)

        store.setAlwaysRelay(true)
        XCTAssertEqual(try provider()["always_relay"] as? Bool, true)
        XCTAssertEqual(try engineAlwaysUsesRelay(before), true, "iOS Settings may start with the older configuration")
    }

    func testTunnelFailureCrossesFromExtensionToApp() {
        XCTAssertNil(store.takeTunnelFailure())
        store.recordTunnelFailure(SkyMuxConfigError.missingConfiguration)
        let failure = store.takeTunnelFailure()
        XCTAssertEqual(failure?.code, 1001)
        XCTAssertEqual(failure.map { SkyMuxIssue.startFailure($0).remedy }, .connectServer)
        XCTAssertNil(store.takeTunnelFailure())
    }
}
