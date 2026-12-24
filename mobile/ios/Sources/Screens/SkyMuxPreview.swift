#if DEBUG && canImport(SwiftUI)
import SwiftUI

/// Puts the real interface into a chosen state without a VPN, for Xcode previews and for the
/// simulator screenshots taken by `simulator-screenshots.sh`. Debug builds only.
enum SkyMuxPreview {
    enum Scene: String, CaseIterable {
        case off, permission, declined, connecting, on, slow, boost, reconnecting, failed
        case boostAway = "boost-away", signIn = "sign-in", noInternet = "no-internet"
        case server, serverError = "server-error", settings
        case savedPages = "saved-pages", packing, lastTrip = "last-trip"
        case shareQuestion = "share-question"
        case fix, fixed
    }

    /// Read `-SkyMuxPreview <scene>`.
    static func modelFromLaunchArguments() -> SkyMuxCompanionViewModel? {
        launchScene.map(model(for:))
    }

    static var launchScene: Scene? {
        UserDefaults.standard.string(forKey: "SkyMuxPreview").flatMap(Scene.init(rawValue:))
    }

    static func model(for scene: Scene) -> SkyMuxCompanionViewModel {
        let suite = "dev.skymux.preview"
        let defaults = UserDefaults(suiteName: suite) ?? .standard
        defaults.removePersistentDomain(forName: suite)
        let store = SkyMuxCredentialStore(
            defaults: defaults,
            tokenStore: PreviewTokenStore(),
            previousTokenStore: PreviewTokenStore(),
            pkiDirURL: FileManager.default.temporaryDirectory
        )
        let usesServer = [.boost, .boostAway, .reconnecting, .failed, .settings, .savedPages, .packing, .shareQuestion, .fix, .fixed].contains(scene)
        if scene != .shareQuestion { store.setSharesLearning(false) }
        if scene == .settings {
            _ = try? store.saveWsPairing(
                relayRaw: "wss://home.example.com/mux", serverNameRaw: "home.example.com", authTokenRaw: "preview"
            )
        }
        if scene == .lastTrip {
            store.recordTrip(SkyMuxTrip(minutes: 130, stuckReplaced: 14, ended: Date()))
        }
        if usesServer {
            _ = try? store.saveWsPairing(
                relayRaw: "wss://relay.example.com/mux",
                serverNameRaw: "relay.example.com",
                authTokenRaw: "preview"
            )
        }

        let tunnel = PreviewTunnel()
        var clock = Date()
        let network = PreviewNetwork()
        let model = SkyMuxCompanionViewModel(
            store: store,
            tunnelController: tunnel,
            networkCheck: network,
            checkExpress: { _, completion in completion(true) },
            causeFinder: PreviewCauseFinder(),
            now: { clock }
        )

        switch scene {
        case .off, .settings, .lastTrip:
            break
        case .fixed:
            model.setBoost(false)
            model.findCause()
        case .permission:
            model.setOn(true)
        case .declined:
            tunnel.connectError = NSError(domain: "NEVPNErrorDomain", code: SkyMuxIssue.permissionErrorCode)
            model.setOn(true)
            model.continueToPermission()
        case .connecting:
            tunnel.move(to: .connecting)
        case .on:
            tunnel.delay = 64
            tunnel.move(to: .connected)
        case .signIn, .noInternet:
            network.condition = scene == .signIn ? .signInNeeded : .offline
            tunnel.move(to: .connected)
        case .slow:
            tunnel.delay = 712
            tunnel.move(to: .connected)
        case .boost, .savedPages, .packing, .shareQuestion, .fix:
            tunnel.delay = 640
            tunnel.healthy = 8
            tunnel.move(to: .connected)
        case .reconnecting, .failed, .boostAway:
            network.pageLoads = scene == .boostAway
            tunnel.healthy = 8
            tunnel.move(to: .connected)
            model.refreshEngineStatus()
            tunnel.healthy = 0
            model.refreshEngineStatus()
            clock += scene == .failed ? SkyMuxHomeInputs.unreachableAfter : SkyMuxHomeInputs.reconnectingAfter
        case .server:
            model.isConnectingServer = true
        case .serverError:
            model.isConnectingServer = true
            model.serverHost = "relay.example.com"
            model.serverCode = "4829"
            model.connectServer()
        }
        model.refreshEngineStatus()
        if scene == .savedPages { model.loadSavedPages() }
        if scene == .packing { model.loadPackList() }
        return model
    }
}

private final class PreviewTokenStore: SkyMuxTokenStore {
    private var token: String?
    func saveAuthToken(_ token: String) throws { self.token = token }
    func loadAuthToken() throws -> String? { token }
    func deleteAuthToken() throws { token = nil }
}

private final class PreviewNetwork: SkyMuxNetworkChecking {
    var condition = SkyMuxNetworkCondition.online
    var pageLoads = false

    func check(completion: @escaping (SkyMuxNetworkCondition) -> Void) {
        completion(condition)
    }

    func loadPageThroughSkyMux(completion: @escaping (Bool) -> Void) {
        completion(pageLoads)
    }
}

private final class PreviewCauseFinder: SkyMuxCauseFinding {
    func find(
        config: [String: Any]?,
        onStep: @escaping (Int) -> Void,
        completion: @escaping (SkyMuxCheckupAnswer) -> Void
    ) {
        completion(SkyMuxCheckupAnswer(json: Data("""
        {"findings":[{"cause":"queue","page_seconds":3.1,"title":"Your router's queue",
        "explanation":"Downloads and uploads fill a long queue, and websites wait in it.",
        "you":"Turn on SQM or Smart Queues in the router's settings. eero, UniFi and GL.iNet have it."}],
        "is_complete":true,"download_mbps":24.6,"upload_mbps":4.8,"wifi_ms":3.2,"internet_ms":24.0,
        "busy_ms":610.0,"tried":"turn_on_boost","boost_may_help":false,"page_without":4.2,
        "page_with":1.4,"is_better":true}
        """.utf8)))
    }

    func stop() {}
}

private final class PreviewTunnel: SkyMuxTunnelControlling {
    let appGroupIdentifier = "preview"
    let keychainAccessGroup: String? = nil
    private(set) var status: SkyMuxTunnelStatus = .invalid
    var onStatusChange: ((SkyMuxTunnelStatus) -> Void)?
    var connectError: Error?
    var delay = 90
    var healthy = 1

    func move(to status: SkyMuxTunnelStatus) {
        self.status = status
        onStatusChange?(status)
    }

    func loadPreferences(completion: @escaping (Result<SkyMuxTunnelStatus, Error>) -> Void) {
        completion(.success(status))
    }

    func connect(to target: SkyMuxTunnelTarget, completion: @escaping (Result<Void, Error>) -> Void) {
        if let error = connectError {
            completion(.failure(error))
            return
        }
        move(to: .connecting)
        move(to: .connected)
        completion(.success(()))
    }

    func disconnect(completion: @escaping (Result<Void, Error>) -> Void) {
        move(to: .disconnected)
        completion(.success(()))
    }

    func send(_ message: SkyMuxProviderMessage, completion: @escaping (Data?) -> Void) {
        if message == .savedPages {
            completion(Data("""
            [{"url": "https://example.com/guide", "title": "City guide", "kind": "picked",
              "saved_at": 1766400000, "is_unchecked": false, "bytes": 48000},
             {"url": "https://example.com/harbor", "title": "The harbor reopens after ten years", "kind": "linked",
              "saved_at": 1766400000, "is_unchecked": false, "bytes": 21000}]
            """.utf8))
            return
        }
        if message == .packList {
            completion(Data("""
            {"is_on": true, "links": true, "sites": false, "mobile_data": false, "packed_at": 1766400000,
             "problem": null, "later": [{"url": "https://example.com/visa", "problem": null}], "bytes": 69000}
            """.utf8))
            return
        }
        guard message == .status else {
            completion(nil)
            return
        }
        completion(Data("""
        {"live_carriers":\(healthy),"healthy_carriers":\(healthy),"target_carriers":8,"avg_rtt_ms":\(delay),
         "hedged_failovers":3,"blackhole_evictions":1,"bytes_tx":412000,"bytes_rx":9830000}
        """.utf8))
    }
}

struct SkyMuxHomeView_Previews: PreviewProvider {
    static var previews: some View {
        ForEach(SkyMuxPreview.Scene.allCases, id: \.self) { scene in
            SkyMuxHomeView(model: SkyMuxPreview.model(for: scene))
                .previewDisplayName(scene.rawValue)
        }
    }
}
#endif
