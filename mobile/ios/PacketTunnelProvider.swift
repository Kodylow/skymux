import NetworkExtension
import Foundation
import SkyMuxFFI

/// iOS NetworkExtension tunnel provider that embeds the Rust `libskymux_ffi.a` XCFramework
/// and configures NEProxySettings so Safari and iOS apps route through 127.0.0.1:8080
/// while automatically bypassing airline Wi-Fi captive portals.
final class PacketTunnelProvider: NEPacketTunnelProvider {
    override func startTunnel(options: [String: NSObject]?, completionHandler: @escaping (Error?) -> Void) {
        let cfg = (protocolConfiguration as? NETunnelProviderProtocol)?.providerConfiguration ?? [:]
        let relay = (cfg["relay"] as? String) ?? "relay.example.com:443"
        let serverName = (cfg["server_name"] as? String) ?? "relay.example.com"
        let pkiDir = (cfg["pki_dir"] as? String) ?? FileManager.default.temporaryDirectory.path

        let payload: [String: Any] = [
            "relay": relay,
            "server_name": serverName,
            "ca_cert_path": "\(pkiDir)/ca.crt",
            "cert_path": "\(pkiDir)/client.crt",
            "key_path": "\(pkiDir)/client.key",
            "carriers": 8,
            "socks_listen": "127.0.0.1:1080",
            "http_listen": "127.0.0.1:8080",
            "accel_listen": "127.0.0.1:8081",
            "control_listen": "127.0.0.1:19840"
        ]

        guard let data = try? JSONSerialization.data(withJSONObject: payload),
              let json = String(data: data, encoding: .utf8) else {
            completionHandler(NSError(domain: "SkyMux", code: 1))
            return
        }

        let rc = json.withCString { skymux_start($0) }
        guard rc == 0 else {
            completionHandler(NSError(domain: "SkyMux", code: Int(rc)))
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
            completionHandler(err)
        }
    }

    override func stopTunnel(with reason: NEProviderStopReason, completionHandler: @escaping () -> Void) {
        skymux_stop()
        completionHandler()
    }
}
