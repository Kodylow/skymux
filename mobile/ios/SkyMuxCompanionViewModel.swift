import Foundation
#if canImport(Combine)
import Combine
#endif

/// Observable state and actions for the SkyMux iOS companion app.
///
/// Coordinates `SkyMuxCredentialStore` (Keychain-backed pairing import and opt-in Edge preference)
/// with `SkyMuxTunnelControlling` (`NETunnelProviderManager` lifecycle) without exposing bearer
/// tokens in `providerConfiguration` or status messages.
public final class SkyMuxCompanionViewModel {
    private let store: SkyMuxCredentialStore
    private let tunnelController: SkyMuxTunnelControlling

    #if canImport(Combine)
    @Published public var pairingJsonInput: String = ""
    @Published public private(set) var edgeEnabled: Bool = false
    @Published public private(set) var savedConfig: SkyMuxPairingConfig?
    @Published public private(set) var tunnelStatus: SkyMuxTunnelStatus = .disconnected
    @Published public private(set) var statusMessage: String = "Not connected yet. Save a pairing bundle, then tap Connect."
    @Published public private(set) var errorMessage: String?
    @Published public private(set) var isBusy: Bool = false
    #else
    public var pairingJsonInput: String = ""
    public private(set) var edgeEnabled: Bool = false
    public private(set) var savedConfig: SkyMuxPairingConfig?
    public private(set) var tunnelStatus: SkyMuxTunnelStatus = .disconnected
    public private(set) var statusMessage: String = "Not connected yet. Save a pairing bundle, then tap Connect."
    public private(set) var errorMessage: String?
    public private(set) var isBusy: Bool = false
    #endif

    public var appGroupIdentifier: String {
        tunnelController.appGroupIdentifier
    }

    public var keychainAccessGroup: String? {
        tunnelController.keychainAccessGroup
    }

    public init(
        store: SkyMuxCredentialStore,
        tunnelController: SkyMuxTunnelControlling
    ) {
        self.store = store
        self.tunnelController = tunnelController
        self.edgeEnabled = store.isEdgeEnabled()
        self.tunnelStatus = tunnelController.status

        self.tunnelController.onStatusChange = { [weak self] newStatus in
            self?.handleTunnelStatusChange(newStatus)
        }
        refreshSavedConfig()
    }

    #if canImport(Security) && canImport(NetworkExtension)
    public static func makeDefault(bundle: Bundle = .main) -> SkyMuxCompanionViewModel {
        let appGroup = SkyMuxAppConstants.resolvedAppGroupIdentifier(bundle: bundle)
        let keychainGroup = SkyMuxAppConstants.resolvedKeychainAccessGroup(bundle: bundle)
        let tunnelBundleId = SkyMuxAppConstants.resolvedTunnelBundleIdentifier(bundle: bundle)
        let store = SkyMuxCredentialStore(
            appGroupIdentifier: appGroup,
            keychainAccessGroup: keychainGroup
        )
        let manager = SkyMuxTunnelManager(
            appGroupIdentifier: appGroup,
            keychainAccessGroup: keychainGroup,
            tunnelBundleIdentifier: tunnelBundleId
        )
        return SkyMuxCompanionViewModel(store: store, tunnelController: manager)
    }
    #endif

    /// Load existing VPN preferences and saved pairing configuration when the view appears.
    public func loadInitialState() {
        refreshSavedConfig()
        tunnelController.loadPreferences { [weak self] result in
            guard let self = self else { return }
            switch result {
            case .success(let status):
                self.handleTunnelStatusChange(status)
            case .failure(let error):
                self.errorMessage = "Failed to load VPN preferences: \(error.localizedDescription)"
            }
        }
    }

    /// Reload saved pairing configuration and Edge preference from `SkyMuxCredentialStore`.
    public func refreshSavedConfig() {
        edgeEnabled = store.isEdgeEnabled()
        do {
            savedConfig = try store.loadConfig()
        } catch {
            savedConfig = nil
            errorMessage = "Stored credentials could not be read: \(error.localizedDescription)"
        }
    }

    /// Parse, validate, and persist a JSON pairing bundle emitted by `skymux pair`.
    public func importPairingBundle() {
        let raw = pairingJsonInput.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !raw.isEmpty else {
            errorMessage = "Paste the JSON output of `skymux pair` first."
            return
        }

        do {
            let saved = try store.importPairingBundle(jsonString: raw)
            // Clear sensitive pasted bundle immediately after import.
            pairingJsonInput = ""
            errorMessage = nil
            savedConfig = saved
            edgeEnabled = saved.edgeEnabled

            if saved.isWss {
                statusMessage = "Saved WebSocket relay bundle (\(saved.relay)). Auth token stored in Keychain. Tap Connect."
            } else {
                statusMessage = "Saved mTLS pairing bundle for \(saved.relay) (SNI: \(saved.serverName)). Tap Connect."
            }
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    /// Toggle the opt-in local 1-RTT Edge listener (`127.0.0.1:8081`), defaulting to off.
    public func setEdgeEnabled(_ enabled: Bool) {
        store.setEdgeEnabled(enabled)
        edgeEnabled = store.isEdgeEnabled()
        refreshSavedConfig()

        if tunnelStatus.isActiveOrTransitioning {
            statusMessage = enabled
                ? "1-RTT Edge listener enabled. Reconnect SkyMux VPN to apply."
                : "1-RTT Edge listener disabled. Reconnect SkyMux VPN to apply."
        }
    }

    /// Validate saved credentials and configure + start `NETunnelProviderManager`.
    public func connect() {
        let config: SkyMuxPairingConfig
        do {
            guard let loaded = try store.loadConfig() else {
                errorMessage = "No relay configured yet. Paste and save a `skymux pair` bundle first."
                return
            }
            try store.validateForTunnelStart(loaded)
            config = loaded
        } catch {
            errorMessage = error.localizedDescription
            return
        }

        errorMessage = nil
        isBusy = true
        statusMessage = "Starting SkyMux tunnel to \(config.relay)..."

        tunnelController.connect(config: config) { [weak self] result in
            guard let self = self else { return }
            self.isBusy = false
            switch result {
            case .success:
                self.errorMessage = nil
                self.statusMessage = "SkyMux tunnel starting for \(config.relay)."
            case .failure(let error):
                self.errorMessage = "Failed to start SkyMux VPN: \(error.localizedDescription)"
            }
        }
    }

    /// Stop the active `NETunnelProviderManager` tunnel.
    public func disconnect() {
        isBusy = true
        tunnelController.disconnect { [weak self] result in
            guard let self = self else { return }
            self.isBusy = false
            switch result {
            case .success:
                self.errorMessage = nil
                self.statusMessage = "SkyMux disconnected."
            case .failure(let error):
                self.errorMessage = "Failed to disconnect SkyMux VPN: \(error.localizedDescription)"
            }
        }
    }

    /// Remove saved pairing settings, Keychain token, and mTLS PKI files.
    public func clearPairing() {
        do {
            try store.clearAll()
            pairingJsonInput = ""
            savedConfig = nil
            errorMessage = nil
            statusMessage = "Cleared saved pairing credentials."
        } catch {
            errorMessage = "Failed to clear credentials: \(error.localizedDescription)"
        }
    }

    /// Clear any unimported sensitive pairing text when leaving the foreground.
    public func clearSensitiveInput() {
        pairingJsonInput = ""
    }

    public func dismissError() {
        errorMessage = nil
    }

    private func handleTunnelStatusChange(_ newStatus: SkyMuxTunnelStatus) {
        tunnelStatus = newStatus
        switch newStatus {
        case .connected:
            if let relay = savedConfig?.relay {
                let edgeNote = edgeEnabled ? " (1-RTT Edge enabled)" : " (1-RTT Edge off)"
                statusMessage = "Connected to \(relay)\(edgeNote)."
            } else {
                statusMessage = "Connected to SkyMux relay."
            }
        case .connecting:
            if let relay = savedConfig?.relay {
                statusMessage = "Connecting to \(relay)..."
            } else {
                statusMessage = "Connecting to SkyMux relay..."
            }
        case .reasserting:
            statusMessage = "Reconnecting SkyMux tunnel..."
        case .disconnecting:
            statusMessage = "Disconnecting SkyMux tunnel..."
        case .disconnected, .invalid:
            break
        }
    }
}

#if canImport(Combine)
extension SkyMuxCompanionViewModel: ObservableObject {}
#endif
