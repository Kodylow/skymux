#if canImport(SwiftUI)
import SwiftUI

#if canImport(Security) && canImport(NetworkExtension)
@main
struct SkyMuxApp: App {
    @StateObject private var viewModel = SkyMuxCompanionViewModel.makeDefault()
    @Environment(\.scenePhase) private var scenePhase

    var body: some Scene {
        WindowGroup {
            SkyMuxCompanionView(viewModel: viewModel)
                .onChange(of: scenePhase) { newPhase in
                    if newPhase != .active {
                        viewModel.clearSensitiveInput()
                    }
                }
        }
    }
}
#endif

/// SwiftUI host app view for importing `skymux pair` JSON bundles, toggling the opt-in
/// local 1-RTT Edge listener, and starting/stopping the `NETunnelProviderManager` tunnel.
public struct SkyMuxCompanionView: View {
    @ObservedObject private var viewModel: SkyMuxCompanionViewModel

    public init(viewModel: SkyMuxCompanionViewModel) {
        self.viewModel = viewModel
    }

    private let backgroundColor = Color(red: 0.043, green: 0.067, blue: 0.125) // #0B1120
    private let cardColor = Color(red: 0.067, green: 0.102, blue: 0.180)       // #111A2E
    private let accentTeal = Color(red: 0.176, green: 0.831, blue: 0.749)      // #2DD4BF
    private let mutedText = Color(red: 0.580, green: 0.639, blue: 0.722)       // #94A3B8
    private let primaryText = Color(red: 0.973, green: 0.980, blue: 0.988)     // #F8FAFC

    public var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 20) {
                headerSection

                if let errorMessage = viewModel.errorMessage {
                    errorBanner(message: errorMessage)
                }

                pairingSection
                vpnControlsSection
                statusSection
            }
            .padding(20)
        }
        .background(backgroundColor.ignoresSafeArea())
        .preferredColorScheme(.dark)
        .onAppear {
            viewModel.loadInitialState()
        }
    }

    private var headerSection: some View {
        HStack(alignment: .center) {
            VStack(alignment: .leading, spacing: 4) {
                Text("SkyMux")
                    .font(.title.bold())
                    .foregroundColor(accentTeal)
                Text("Satellite Wi-Fi Accelerator")
                    .font(.subheadline)
                    .foregroundColor(mutedText)
            }
            Spacer()
            Text(viewModel.tunnelStatus.displayLabel)
                .font(.caption.weight(.semibold))
                .padding(.horizontal, 10)
                .padding(.vertical, 6)
                .background(statusBadgeColor.opacity(0.2))
                .foregroundColor(statusBadgeColor)
                .clipShape(Capsule())
        }
    }

    private var statusBadgeColor: Color {
        switch viewModel.tunnelStatus {
        case .connected:
            return Color.green
        case .connecting, .reasserting:
            return Color.orange
        case .disconnecting:
            return Color.yellow
        case .disconnected, .invalid:
            return mutedText
        }
    }

    private func errorBanner(message: String) -> some View {
        HStack(alignment: .top, spacing: 10) {
            Image(systemName: "exclamationmark.triangle.fill")
                .foregroundColor(.red)
                .padding(.top, 2)
            Text(message)
                .font(.footnote)
                .foregroundColor(primaryText)
                .fixedSize(horizontal: false, vertical: true)
            Spacer()
            Button(action: { viewModel.dismissError() }) {
                Image(systemName: "xmark")
                    .font(.caption.bold())
                    .foregroundColor(mutedText)
            }
            .accessibilityLabel("Dismiss error")
        }
        .padding(14)
        .background(Color.red.opacity(0.18))
        .overlay(
            RoundedRectangle(cornerRadius: 10)
                .stroke(Color.red.opacity(0.5), lineWidth: 1)
        )
        .cornerRadius(10)
    }

    private var pairingSection: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("1. Pairing Bundle")
                .font(.headline)
                .foregroundColor(primaryText)

            Text("Paste the JSON output from `skymux pair` on your relay. Bearer tokens are stored in iOS Keychain.")
                .font(.caption)
                .foregroundColor(mutedText)

            ZStack(alignment: .topLeading) {
                if viewModel.pairingJsonInput.isEmpty {
                    Text("{\"relay\":\"wss://relay.example.com:443\",\"auth_token\":\"...\"}")
                        .font(.system(.caption, design: .monospaced))
                        .foregroundColor(mutedText.opacity(0.6))
                        .padding(.horizontal, 12)
                        .padding(.vertical, 12)
                        .allowsHitTesting(false)
                }

                TextEditor(text: $viewModel.pairingJsonInput)
                    .font(.system(.caption, design: .monospaced))
                    .foregroundColor(primaryText)
                    .frame(minHeight: 110, maxHeight: 160)
                    .padding(6)
                    .autocorrectionDisabled(true)
                    #if os(iOS)
                    .textInputAutocapitalization(.never)
                    #endif
                    .modifier(HiddenScrollBackgroundModifier())
            }
            .background(cardColor)
            .overlay(
                RoundedRectangle(cornerRadius: 10)
                    .stroke(Color.white.opacity(0.12), lineWidth: 1)
            )
            .cornerRadius(10)

            Button(action: { viewModel.importPairingBundle() }) {
                Text("Save Pairing Bundle")
                    .font(.subheadline.weight(.semibold))
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 12)
                    .background(Color(red: 0.118, green: 0.251, blue: 0.686)) // #1E40AF
                    .foregroundColor(.white)
                    .cornerRadius(10)
            }

            if let config = viewModel.savedConfig {
                VStack(alignment: .leading, spacing: 6) {
                    Text("Saved Relay: \(config.relay)")
                        .font(.system(.caption, design: .monospaced))
                        .foregroundColor(primaryText)
                    Text("Mode: \(config.isWss ? "WSS (Keychain bearer token)" : "mTLS (App Group PKI)")  •  SNI: \(config.serverName)")
                        .font(.system(.caption2, design: .monospaced))
                        .foregroundColor(mutedText)

                    Button(role: .destructive, action: { viewModel.clearPairing() }) {
                        Text("Clear Saved Credentials")
                            .font(.caption.weight(.semibold))
                    }
                    .padding(.top, 4)
                }
                .padding(12)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(cardColor)
                .cornerRadius(10)
            }
        }
    }

    private var vpnControlsSection: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("2. VPN Accelerator")
                .font(.headline)
                .foregroundColor(primaryText)

            VStack(alignment: .leading, spacing: 6) {
                Toggle(
                    isOn: Binding(
                        get: { viewModel.edgeEnabled },
                        set: { viewModel.setEdgeEnabled($0) }
                    )
                ) {
                    Text("Enable local 1-RTT Edge listener (127.0.0.1:8081)")
                        .font(.subheadline)
                        .foregroundColor(primaryText)
                }
                .tint(accentTeal)

                Text("Opt-in (off by default). Enables local TLS-terminating 1-RTT acceleration on loopback.")
                    .font(.caption)
                    .foregroundColor(mutedText)
            }
            .padding(12)
            .background(cardColor)
            .cornerRadius(10)

            HStack(spacing: 12) {
                Button(action: { viewModel.connect() }) {
                    Text(viewModel.isBusy ? "Working..." : "Connect SkyMux VPN")
                        .font(.subheadline.weight(.semibold))
                        .frame(maxWidth: .infinity)
                        .padding(.vertical, 12)
                        .background(Color(red: 0.020, green: 0.588, blue: 0.412)) // #059669
                        .foregroundColor(.white)
                        .cornerRadius(10)
                }
                .disabled(viewModel.isBusy || viewModel.savedConfig == nil || viewModel.tunnelStatus.isActiveOrTransitioning)
                .opacity((viewModel.isBusy || viewModel.savedConfig == nil || viewModel.tunnelStatus.isActiveOrTransitioning) ? 0.5 : 1.0)

                Button(action: { viewModel.disconnect() }) {
                    Text("Disconnect")
                        .font(.subheadline.weight(.semibold))
                        .frame(maxWidth: .infinity)
                        .padding(.vertical, 12)
                        .background(Color(red: 0.600, green: 0.106, blue: 0.106)) // #991B1B
                        .foregroundColor(.white)
                        .cornerRadius(10)
                }
                .disabled(viewModel.isBusy || !viewModel.tunnelStatus.isActiveOrTransitioning)
                .opacity((viewModel.isBusy || !viewModel.tunnelStatus.isActiveOrTransitioning) ? 0.5 : 1.0)
            }
        }
    }

    private var statusSection: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text("3. Tunnel Status")
                .font(.headline)
                .foregroundColor(primaryText)

            VStack(alignment: .leading, spacing: 6) {
                Text(viewModel.statusMessage)
                    .font(.system(.caption, design: .monospaced))
                    .foregroundColor(primaryText)
                    .fixedSize(horizontal: false, vertical: true)

                Divider()
                    .background(Color.white.opacity(0.1))

                Text("App Group: \(viewModel.appGroupIdentifier)")
                    .font(.system(.caption2, design: .monospaced))
                    .foregroundColor(mutedText)
                Text("Keychain Group: \(viewModel.keychainAccessGroup ?? "App Default (set SkyMuxKeychainAccessGroup in Info.plist)")")
                    .font(.system(.caption2, design: .monospaced))
                    .foregroundColor(mutedText)
            }
            .padding(12)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(cardColor)
            .cornerRadius(10)
        }
    }
}

private struct HiddenScrollBackgroundModifier: ViewModifier {
    func body(content: Content) -> some View {
        if #available(iOS 16.0, macOS 13.0, *) {
            content.scrollContentBackground(.hidden)
        } else {
            content
        }
    }
}
#endif
