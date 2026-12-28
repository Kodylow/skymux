#if canImport(SwiftUI)
import SwiftUI

/// Says why iOS is about to ask, before it asks.
struct SkyMuxPermissionSheet: View {
    @ObservedObject var model: SkyMuxCompanionViewModel

    var body: some View {
        SkyMuxSheet(title: "Allow SkyMux to connect") {
            Text("iOS will ask to add a VPN. SkyMux uses it to carry your apps' web traffic while the switch is on.")
            SkyMuxDataNote()
            Button("Continue") { model.continueToPermission() }
                .buttonStyle(SkyMuxButtonStyle(isMain: true))
            Button("Not now") { model.isExplainingPermission = false }
                .buttonStyle(SkyMuxButtonStyle(isMain: false))
        }
    }
}

/// Connects the person's own server with an address and a 6-digit code.
struct SkyMuxServerSheet: View {
    @ObservedObject var model: SkyMuxCompanionViewModel
    @FocusState private var focus: Field?

    private enum Field {
        case host
        case code
    }

    var body: some View {
        SkyMuxSheet(title: "Connect your server", onClose: { model.isConnectingServer = false }) {
            Text("Run skymux pair on your server to get a code.")

            field("Server address") {
                TextField("relay.example.com", text: $model.serverHost)
                    .focused($focus, equals: .host)
                    .submitLabel(.next)
                    .onSubmit { focus = .code }
                    .modifier(SkyMuxPlainTyping(keyboard: .address))
            }
            field("6-digit code") {
                TextField("482917", text: $model.serverCode)
                    .focused($focus, equals: .code)
                    .font(.title3.monospacedDigit())
                    .modifier(SkyMuxPlainTyping(keyboard: .digits))
            }
            Text("Your web traffic goes through this server, so only use one you trust. iOS may ask to add a VPN.")
                .font(.subheadline)
                .foregroundColor(SkyColor.inkMuted)

            if let message = model.serverMessage {
                SkyMuxMessage(text: message)
            }

            Button(model.isPairing ? "Connecting…" : "Connect and turn on") {
                focus = nil
                model.connectServer()
            }
            .buttonStyle(SkyMuxButtonStyle(isMain: true))
            SkyMuxPasteButton { model.pasteServerDetails($0) }
            SkyMuxDataNote()
        }
        .onChange(of: model.serverMessage) { message in
            #if canImport(UIKit)
            if let message = message {
                UIAccessibility.post(notification: .announcement, argument: message)
            }
            #endif
        }
    }

    private func field<Input: View>(_ label: String, @ViewBuilder input: () -> Input) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(label)
                .font(.subheadline)
                .accessibilityHidden(true)
            input()
                .textFieldStyle(.plain)
                .padding(14)
                .background(SkyColor.surface2)
                .clipShape(RoundedRectangle(cornerRadius: 12))
                .overlay(RoundedRectangle(cornerRadius: 12).stroke(SkyColor.controlLine, lineWidth: 1))
                .accessibilityLabel(label)
        }
    }
}

struct SkyMuxSettingsSheet: View {
    @ObservedObject var model: SkyMuxCompanionViewModel
    @Environment(\.dismiss) private var dismiss
    @State private var isConfirmingRemoval = false
    @State private var isAdvancedOpen = false
    @State private var report: SkyMuxReport?
    @State private var reportMessage: String?

    var body: some View {
        SkyMuxSheet(title: "Settings", onClose: { dismiss() }) {
            server
            sharing
            problemReport
            if model.savedConfig != nil {
                advanced
            }
            SkyMuxDetailsRow(model: model)
            SkyMuxPrivacyLink()
            Text("SkyMux \(Self.version)")
                .font(.subheadline)
                .foregroundColor(SkyColor.inkMuted)
        }
        .sheet(isPresented: $model.isConnectingServer) {
            SkyMuxServerSheet(model: model)
        }
        .confirmationDialog(
            "Remove this server?",
            isPresented: $isConfirmingRemoval,
            titleVisibility: .visible
        ) {
            Button("Remove server", role: .destructive) { model.removeServer() }
        } message: {
            Text("You will need a new 6-digit code to connect it again. SkyMux keeps working without Boost.")
        }
        #if os(iOS)
        .background(
            Color.clear.sheet(item: $report) { SkyMuxShareSheet(text: $0.text) }
        )
        #endif
    }

    @ViewBuilder
    private var server: some View {
        VStack(alignment: .leading, spacing: 16) {
            SkyMuxRowLabel(
                icon: "bolt.fill",
                title: "Your own server",
                subtitle: model.savedConfig?.hostLabel ?? "Not connected"
            )
            Button(model.savedConfig == nil ? "Connect your server" : "Connect a different server") {
                model.isConnectingServer = true
            }
            .buttonStyle(SkyMuxButtonStyle(isMain: false))
            if let previous = model.previousServer {
                Button("Switch back to \(previous.hostLabel)") { model.usePreviousServer() }
                    .buttonStyle(SkyMuxButtonStyle(isMain: false))
            }
            if model.savedConfig != nil {
                Button {
                    isConfirmingRemoval = true
                } label: {
                    Text("Remove server").frame(maxWidth: .infinity).skyMuxTapTarget()
                }
                .foregroundColor(SkyColor.danger)
            }
        }
        .modifier(SkyMuxCard())
    }

    private var sharing: some View {
        VStack(alignment: .leading, spacing: 4) {
            Toggle(
                "Help make SkyMux faster",
                isOn: Binding(get: { model.sharesLearning == true }, set: { model.chooseSharing($0) })
            )
            SkyMuxNote(text: SkyMuxSharing.summary, about: "Help make SkyMux faster", more: SkyMuxSharing.text)
        }
        .modifier(SkyMuxCard())
    }

    private var problemReport: some View {
        VStack(alignment: .leading, spacing: 12) {
            Button {
                model.loadReport { text in
                    report = text.map(SkyMuxReport.init(text:))
                    reportMessage = text == nil ? "Turn SkyMux on first, so there is something to report." : nil
                }
            } label: {
                SkyMuxRowLabel(
                    icon: "ladybug",
                    title: "Report a problem",
                    subtitle: "You choose who gets it."
                )
                .frame(maxWidth: .infinity, alignment: .leading)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            if let message = reportMessage {
                SkyMuxMessage(text: message)
            }
        }
        .modifier(SkyMuxCard())
    }

    private var advanced: some View {
        DisclosureGroup("Advanced", isExpanded: $isAdvancedOpen) {
            VStack(alignment: .leading, spacing: 4) {
                Toggle(
                    "Use Boost for nearby sites too",
                    isOn: Binding(get: { model.alwaysRelay }, set: { model.setAlwaysRelay($0) })
                )
                SkyMuxNote(
                    text: "Off can be faster, but sites may see your iPhone's internet address.",
                    about: "Use Boost for nearby sites too",
                    more: "Keep this on so that downloads and other connections survive a change between Wi‑Fi and mobile data. Off, sites closer to you than the server open directly. That can be faster on ordinary Wi‑Fi, but those connections break when you change network. SkyMux then tries most sites directly to find the closer ones, so any site may see your iPhone's internet address, and the Wi‑Fi can see which sites you open. While Boost can't be reached, sites open directly either way."
                )
            }
            .padding(.top, 12)
        }
        .foregroundColor(SkyColor.ink)
        .modifier(SkyMuxCard())
    }

    private static var version: String {
        Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? ""
    }
}

/// The numbers behind the main screen, while there are any.
private struct SkyMuxDetailsRow: View {
    @ObservedObject var model: SkyMuxCompanionViewModel
    @State private var isOpen = false

    var body: some View {
        if model.engine != nil || model.lastFailureDetail != nil {
            DisclosureGroup(isExpanded: $isOpen) {
                VStack(alignment: .leading, spacing: 12) {
                    if let engine = model.engine {
                        engineLines(engine)
                    }
                    if let detail = model.lastFailureDetail {
                        SkyMuxValueLine(title: "Last problem", value: detail)
                    }
                }
                .padding(.top, 12)
            } label: {
                SkyMuxRowLabel(icon: "list.bullet", title: "Details")
                    .foregroundColor(SkyColor.ink)
            }
            .modifier(SkyMuxCard())
        }
    }

    @ViewBuilder
    private func engineLines(_ engine: SkyMuxEngineStatus) -> some View {
        if model.isBoostOn {
            SkyMuxValueLine(title: "Connections", value: "\(engine.healthyCarriers) of \(engine.targetCarriers)")
        }
        SkyMuxValueLine(title: "Delay", value: "\(Int(engine.avgRttMs.rounded())) ms")
        SkyMuxValueLine(title: "Backup connection answered first", value: "\(engine.hedgedFailovers)")
        if let replaced = engine.blackholeEvictions {
            SkyMuxValueLine(title: "Stuck connections replaced", value: "\(replaced)")
        }
        SkyMuxValueLine(title: "Received", value: byteCount(engine.bytesRx))
        SkyMuxValueLine(title: "Sent", value: byteCount(engine.bytesTx))
    }

    private func byteCount(_ bytes: Int) -> String {
        ByteCountFormatter.string(fromByteCount: Int64(bytes), countStyle: .file)
    }
}

// MARK: - Shared pieces

struct SkyMuxSheet<Content: View>: View {
    let title: String
    var onClose: (() -> Void)?
    @ViewBuilder let content: () -> Content
    @Environment(\.dynamicTypeSize) private var dynamicTypeSize

    private var heading: some View {
        Text(title)
            .font(.title3.weight(.semibold))
            .fixedSize(horizontal: false, vertical: true)
            .accessibilityAddTraits(.isHeader)
    }

    @ViewBuilder private var closeButton: some View {
        if let onClose = onClose {
            Button(action: onClose) { Text("Close").skyMuxTapTarget() }
                .font(.body)
                .foregroundColor(SkyColor.accent)
        }
    }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                if dynamicTypeSize.isAccessibilitySize {
                    // Side by side, "Close" would squeeze a large title into a narrow column.
                    closeButton.frame(maxWidth: .infinity, alignment: .trailing)
                    heading
                } else {
                    HStack(alignment: .top) {
                        heading
                        Spacer()
                        closeButton
                    }
                }
                content()
            }
            .font(.body)
            .padding(24)
            .frame(maxWidth: 480)
            .frame(maxWidth: .infinity)
        }
        .background(SkyColor.bg.ignoresSafeArea())
        .foregroundColor(SkyColor.ink)
        .tint(SkyColor.accent)
    }
}

/// What happens to browsing data. App Review guideline 5.4 wants this on screen before the VPN is
/// first used, so it is on both sheets that can start it.
private struct SkyMuxDataNote: View {
    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("Without Boost, SkyMux connects straight to each site and sends us nothing about your browsing.")
            Text("With Boost, your server can see which sites you connect to, but not what is on secure pages, unless you open one in Express.")
            SkyMuxPrivacyLink()
        }
        .font(.subheadline)
        .foregroundColor(SkyColor.inkMuted)
    }
}

private struct SkyMuxPrivacyLink: View {
    var body: some View {
        Link(destination: URL(string: "https://skymux.replit.app/privacy")!) {
            Text("Privacy policy").skyMuxTapTarget()
        }
        .font(.subheadline)
        .foregroundColor(SkyColor.accent)
    }
}

/// Said where people are asked and beside the switch.
enum SkyMuxSharing {
    /// The part people decide on. `text` opens from the info button.
    static let summary = "Sends speed results to the server. Never which sites you visit or where you are."
    static let text = "While you browse with Boost, SkyMux compares two ways of sending and tells the server which was faster, and roughly how fast your network is. Never which sites you visit or where you are."
}

struct SkyMuxMessage: View {
    let text: String

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 12) {
            Image(systemName: "exclamationmark.triangle.fill")
                .foregroundColor(SkyColor.caution)
                .accessibilityHidden(true)
            Text(text).fixedSize(horizontal: false, vertical: true)
        }
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(SkyColor.cautionSoft)
        .clipShape(RoundedRectangle(cornerRadius: 12))
    }
}

/// Uses the system paste button where it exists, which avoids the "Allow Paste" prompt.
private struct SkyMuxPasteButton: View {
    let onPaste: (String) -> Void

    var body: some View {
        #if os(iOS)
        if #available(iOS 16.0, *) {
            HStack {
                Text("Have a link or setup bundle?")
                    .font(.subheadline)
                    .foregroundColor(SkyColor.inkMuted)
                Spacer()
                PasteButton(payloadType: String.self) { strings in
                    guard let text = strings.first else { return }
                    DispatchQueue.main.async { onPaste(text) }
                }
            }
        } else {
            Button("Paste a link or setup bundle") {
                onPaste(UIPasteboard.general.string ?? "")
            }
            .buttonStyle(SkyMuxButtonStyle(isMain: false))
        }
        #endif
    }
}

private struct SkyMuxPlainTyping: ViewModifier {
    enum Keyboard {
        case address
        case digits
    }

    let keyboard: Keyboard

    func body(content: Content) -> some View {
        #if os(iOS)
        content
            .autocorrectionDisabled(true)
            .textInputAutocapitalization(.never)
            .keyboardType(keyboard == .address ? .URL : .numberPad)
            .textContentType(keyboard == .address ? .URL : .oneTimeCode)
        #else
        content
        #endif
    }
}

private struct SkyMuxReport: Identifiable {
    let id = UUID()
    let text: String
}

#if os(iOS)
private struct SkyMuxShareSheet: UIViewControllerRepresentable {
    let text: String

    func makeUIViewController(context: Context) -> UIActivityViewController {
        UIActivityViewController(activityItems: [text], applicationActivities: nil)
    }

    func updateUIViewController(_ controller: UIActivityViewController, context: Context) {}
}
#endif
#endif
