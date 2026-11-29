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
final class PacketTunnelProvider: NEPacketTunnelProvider {
    override func startTunnel(options: [String: NSObject]?, completionHandler: @escaping (Error?) -> Void) {
        let cfg = (protocolConfiguration as? NETunnelProviderProtocol)?.providerConfiguration ?? [:]

        // Never accept plaintext bearer tokens via providerConfiguration; they must live in Keychain.
        if let rawToken = cfg["auth_token"], !(rawToken is NSNull) {
            if let tokenStr = rawToken as? String {
                if !tokenStr.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                    completionHandler(SkyMuxConfigError.plaintextAuthTokenForbidden.asNSError())
                    return
                }
            } else {
                completionHandler(SkyMuxConfigError.plaintextAuthTokenForbidden.asNSError())
                return
            }
        }

        let appGroup = (cfg["app_group"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
        let keychainAccessGroup = (cfg["keychain_access_group"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
        let store = SkyMuxCredentialStore(
            appGroupIdentifier: appGroup,
            keychainAccessGroup: keychainAccessGroup
        )

        let config: SkyMuxPairingConfig
        do {
            let stored = try store.loadConfig()
            let relay = (cfg["relay"] as? String) ?? stored?.relay ?? ""
            let serverName = (cfg["server_name"] as? String) ?? stored?.serverName ?? ""
            let pkiDir = (cfg["pki_dir"] as? String) ?? stored?.pkiDir ?? store.pkiDirURL.path
            // Edge 1-RTT listener is opt-in and disabled by default unless explicitly enabled.
            let edgeEnabled = (cfg["edge_enabled"] as? Bool) ?? store.isEdgeEnabled()
            // Auth tokens are loaded exclusively from Keychain, never from providerConfiguration or UserDefaults.
            let authToken = try stored?.authToken ?? store.loadAuthTokenFromKeychain()

            guard !relay.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
                throw SkyMuxConfigError.missingConfiguration
            }

            let resolved = SkyMuxPairingConfig(
                relay: relay,
                serverName: serverName,
                authToken: authToken,
                pkiDir: pkiDir,
                edgeEnabled: edgeEnabled
            )
            try store.validateForTunnelStart(resolved)
            config = resolved
        } catch let err as SkyMuxConfigError {
            completionHandler(err.asNSError())
            return
        } catch {
            completionHandler(error)
            return
        }

        let payload: [String: Any]
        do {
            payload = try SkyMuxValidator.buildEnginePayload(config: config)
        } catch let err as SkyMuxConfigError {
            completionHandler(err.asNSError())
            return
        } catch {
            completionHandler(error)
            return
        }

        guard let data = try? JSONSerialization.data(withJSONObject: payload),
              let json = String(data: data, encoding: .utf8) else {
            completionHandler(NSError(
                domain: "dev.skymux.PacketTunnel",
                code: 1,
                userInfo: [NSLocalizedDescriptionKey: "Failed to serialize SkyMux engine configuration."]
            ))
            return
        }

        let rc = json.withCString { skymux_start($0) }
        guard rc == 0 else {
            let detail = Self.lastEngineError() ?? "SkyMux native engine failed to start (rc=\(rc))"
            completionHandler(NSError(
                domain: "dev.skymux.PacketTunnel",
                code: Int(rc),
                userInfo: [NSLocalizedDescriptionKey: detail]
            ))
            return
        }

        let settings = NEPacketTunnelNetworkSettings(tunnelRemoteAddress: "127.0.0.1")
        let proxy = NEProxySettings()
        proxy.httpEnabled = true
        proxy.httpServer = NEProxyServer(address: "127.0.0.1", port: 8080)
        proxy.httpsEnabled = true
        proxy.httpsServer = NEProxyServer(address: "127.0.0.1", port: 8080)
        proxy.matchDomains = [""]
        proxy.exceptionList = [
            "localhost", "127.0.0.1", "*.local",
            "captive.apple.com", "*.gogoinflight.com", "*.viasat.com", "*.panasonic.aero"
        ]
        settings.proxySettings = proxy

        setTunnelNetworkSettings(settings) { err in
            if err != nil {
                skymux_stop()
            }
            completionHandler(err)
        }
    }

    override func stopTunnel(with reason: NEProviderStopReason, completionHandler: @escaping () -> Void) {
        skymux_stop()
        completionHandler()
    }

    private static func lastEngineError() -> String? {
        guard let ptr = skymux_last_error() else { return nil }
        defer { skymux_free_string(ptr) }
        return String(cString: ptr)
    }
}
