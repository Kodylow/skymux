#if canImport(SwiftUI)
import SwiftUI

/// The main screen: one switch, one state, and a sentence only when it changes what to do.
public struct SkyMuxHomeView: View {
    @ObservedObject private var model: SkyMuxCompanionViewModel
    @Environment(\.scenePhase) private var scenePhase
    @Environment(\.openURL) private var openURL
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var isShowingSettings: Bool
    @State private var isShowingPacking: Bool
    @State private var isShowingFix: Bool
    @State private var afterFix: SkyMuxFixSheet.Next?

    public init(
        model: SkyMuxCompanionViewModel, isShowingSettings: Bool = false, isShowingPacking: Bool = false,
        isShowingFix: Bool = false
    ) {
        self.model = model
        _isShowingSettings = State(initialValue: isShowingSettings)
        _isShowingPacking = State(initialValue: isShowingPacking)
        _isShowingFix = State(initialValue: isShowingFix)
    }

    public var body: some View {
        ScrollView {
            VStack(spacing: 24) {
                header
                VStack(spacing: 24) {
                    mainSwitch
                    stateText
                    stateAction
                        .animation(stateChange, value: model.state)
                }
                .padding(.vertical, 32)
                VStack(spacing: 16) {
                    if model.asksToShare {
                        shareQuestion
                    }
                    SkyMuxRows {
                        if let checkup = model.checkup {
                            fixRow(checkup)
                        }
                        if model.state != .slow {
                            boostRow
                        }
                        if model.state == .boost && model.offersExpress {
                            expressRow
                        }
                        if model.offersPacking || !model.savedPages.isEmpty {
                            SkyMuxSavedPagesRow(model: model, isOpen: $isShowingPacking)
                        }
                    }
                }
                .animation(stateChange, value: model.state)
            }
            .padding(24)
            .frame(maxWidth: 480)
            .frame(maxWidth: .infinity)
        }
        .background(SkyColor.bg.ignoresSafeArea())
        .foregroundColor(SkyColor.ink)
        .tint(SkyColor.live)
        .onAppear { model.loadInitialState() }
        .onChange(of: model.state) { SkyMuxFeedback.stateChanged(to: $0) }
        .task(id: isPolling) { await poll() }
        .sheet(isPresented: $model.isExplainingPermission) {
            SkyMuxPermissionSheet(model: model)
        }
        .sheet(isPresented: $isShowingSettings) {
            SkyMuxSettingsSheet(model: model)
        }
        .background(
            // A second sheet on the same view is ignored on iOS 15, so this one has its own host.
            Color.clear.sheet(isPresented: serverSheetFromHome) {
                SkyMuxServerSheet(model: model)
            }
        )
    }

    /// Settings presents the server form itself, because only the top sheet can present another.
    private var serverSheetFromHome: Binding<Bool> {
        Binding(
            get: { model.isConnectingServer && !isShowingSettings },
            set: { model.isConnectingServer = $0 }
        )
    }

    /// Rows and buttons come and go with the state, so they glide to their new place.
    private var stateChange: Animation? {
        reduceMotion ? nil : .easeOut(duration: 0.2)
    }

    private var isPolling: Bool {
        scenePhase == .active && model.isEngineRunning
    }

    private func poll() async {
        model.loadSavedPages()
        model.loadPackList()
        while isPolling && !Task.isCancelled {
            model.refreshEngineStatus()
            // Look often while something is settling, rarely once it works.
            let isSettled = [.on, .boost, .boostAway].contains(model.state)
            try? await Task.sleep(nanoseconds: isSettled ? 3_000_000_000 : 1_000_000_000)
        }
    }

    private var header: some View {
        HStack(spacing: 8) {
            SkyMuxWing().frame(width: 24, height: 24).accessibilityHidden(true)
            Text("SkyMux")
                .font(.title3.weight(.semibold))
                .accessibilityAddTraits(.isHeader)
            Spacer()
            Button {
                isShowingSettings = true
            } label: {
                Image(systemName: "slider.horizontal.3")
                    .font(.title3)
                    .skyMuxTapTarget()
            }
            .foregroundColor(SkyColor.ink)
            .accessibilityLabel("Settings")
        }
    }

    private var mainSwitch: some View {
        Toggle("SkyMux", isOn: Binding(get: { model.isSwitchOn }, set: { model.setOn($0) }))
            .toggleStyle(SkyMuxSwitchStyle(isLive: model.state.isLive, icon: stateIcon, iconColor: stateColor))
    }

    private var stateText: some View {
        VStack(spacing: 4) {
            Text(model.state.title).font(.title.bold())
            if let sentence = model.state.sentence {
                Text(sentence)
                    .font(.body)
                    .foregroundColor(SkyColor.inkMuted)
            }
        }
        .multilineTextAlignment(.center)
        .fixedSize(horizontal: false, vertical: true)
        .accessibilityElement(children: .combine)
    }

    private var stateIcon: String? {
        switch model.state {
        case .needsPermission: return "hand.raised"
        case .failed: return "exclamationmark.triangle"
        case .signIn, .slow, .reconnecting, .boostAway: return "wifi.exclamationmark"
        case .noInternet: return "wifi.slash"
        case .boost: return "bolt"
        case .off, .connecting, .on: return nil
        }
    }

    private var stateColor: Color {
        switch model.state {
        case .failed: return SkyColor.danger
        case .needsPermission, .signIn, .noInternet, .slow, .reconnecting, .boostAway: return SkyColor.caution
        case .off, .connecting, .on, .boost: return SkyColor.live
        }
    }

    @ViewBuilder
    private var stateAction: some View {
        switch model.state {
        case .needsPermission:
            Button("Allow") { model.setOn(true) }
                .buttonStyle(SkyMuxButtonStyle(isMain: true))
        case .failed(let issue):
            Button(issue.remedy.label) { model.perform(issue.remedy) }
                .buttonStyle(SkyMuxButtonStyle(isMain: true))
        case .slow:
            Button("Try Boost") { model.setBoost(true) }
                .buttonStyle(SkyMuxButtonStyle(isMain: true))
        case .signIn:
            Button("Open sign-in page") { openURL(SkyMuxNetworkCheck.pageURL) }
                .buttonStyle(SkyMuxButtonStyle(isMain: true))
        case .off, .noInternet, .connecting, .reconnecting, .on, .boost, .boostAway:
            EmptyView()
        }
    }

    private var shareQuestion: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Help make SkyMux faster for everyone?")
                .font(.body.weight(.semibold))
            SkyMuxNote(text: SkyMuxSharing.summary, about: "Help make SkyMux faster", more: SkyMuxSharing.text)
            HStack(spacing: 12) {
                Button("No thanks") { model.chooseSharing(false) }
                Button("Help") { model.chooseSharing(true) }
            }
            .buttonStyle(SkyMuxButtonStyle(isMain: false))
        }
        .fixedSize(horizontal: false, vertical: true)
        .modifier(SkyMuxCard())
    }

    private func fixRow(_ checkup: SkyMuxCheckupModel) -> some View {
        Button {
            isShowingFix = true
        } label: {
            SkyMuxRow(icon: "wifi.exclamationmark", title: "Fix slow internet") {
                SkyMuxArrow()
            }
        }
        .buttonStyle(.plain)
        // The home screen shows its own sheets for what comes next, so it waits until this one is gone.
        .sheet(isPresented: $isShowingFix, onDismiss: continueAfterFix) {
            SkyMuxFixSheet(model: model, checkup: checkup) { next in
                afterFix = next
                isShowingFix = false
            }
        }
    }

    private func continueAfterFix() {
        switch afterFix {
        case .keep(let fix)?: model.keep(fix)
        case .getBoost?: model.isConnectingServer = true
        case nil: break
        }
        afterFix = nil
    }

    private var expressRow: some View {
        Button {
            openURL(SkyMuxExpress.addressBoxURL)
        } label: {
            SkyMuxRow(
                icon: "doc.plaintext",
                title: "Open a page in Express",
                subtitle: "Your server can read it."
            ) {
                SkyMuxArrow(leavesApp: true)
            }
        }
        .buttonStyle(.plain)
        .accessibilityHint("Opens in your browser")
    }

    @ViewBuilder
    private var boostRow: some View {
        if model.savedConfig == nil {
            Button {
                model.isConnectingServer = true
            } label: {
                SkyMuxRow(icon: "bolt", title: "Get Boost", subtitle: "Optional, for slow Wi‑Fi") {
                    SkyMuxArrow()
                }
            }
            .buttonStyle(.plain)
        } else {
            Toggle(isOn: Binding(get: { model.isBoostOn }, set: { model.setBoost($0) })) {
                SkyMuxRowLabel(icon: "bolt", title: "Boost", subtitle: model.savedConfig?.hostLabel)
            }
            .modifier(SkyMuxRowSpace())
        }
    }
}

// MARK: - Saved pages

private struct SkyMuxSavedPagesRow: View {
    @ObservedObject var model: SkyMuxCompanionViewModel
    @Binding var isOpen: Bool

    private var subtitle: String {
        switch model.savedPages.count {
        case 0: return "Pack before a flight"
        case 1: return "1 page"
        case let count: return "\(count) pages"
        }
    }

    var body: some View {
        Button {
            isOpen = true
        } label: {
            SkyMuxRow(icon: "bookmark", title: "Saved pages", subtitle: subtitle) {
                SkyMuxArrow()
            }
        }
        .buttonStyle(.plain)
        .sheet(isPresented: $isOpen) {
            SkyMuxPackSheet(model: model) { isOpen = false }
        }
    }
}

// MARK: - Shared pieces

/// The wing on the app's icon and on every SkyMux app and page.
struct SkyMuxWing: Shape {
    func path(in rect: CGRect) -> Path {
        let scale = min(rect.width, rect.height) / 32
        let points = [(1, 5), (31, 3), (17, 30), (15, 17), (5, 19), (11, 14)].map {
            CGPoint(x: rect.minX + CGFloat($0.0) * scale, y: rect.minY + CGFloat($0.1) * scale)
        }
        return Path { path in
            path.addLines(points)
            path.closeSubpath()
        }
    }
}

/// The 128 by 64 switch from the design system. The thumb is where the person put it, and holds the
/// state's icon. The track has its color only while SkyMux works. VoiceOver sees an ordinary switch.
struct SkyMuxSwitchStyle: ToggleStyle {
    let isLive: Bool
    let icon: String?
    let iconColor: Color
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    func makeBody(configuration: Configuration) -> some View {
        Button {
            configuration.isOn.toggle()
        } label: {
            Capsule()
                .fill(isLive ? SkyColor.live : SkyColor.controlLine)
                .frame(width: 128, height: 64)
                .overlay(thumb.padding(8), alignment: configuration.isOn ? .trailing : .leading)
                .contentShape(Capsule())
        }
        .buttonStyle(.plain)
        .animation(reduceMotion ? nil : .spring(response: 0.3, dampingFraction: 0.85), value: configuration.isOn)
        .animation(reduceMotion ? nil : .easeOut(duration: 0.2), value: isLive)
        .accessibilityRepresentation {
            Toggle(isOn: configuration.$isOn) { configuration.label }
        }
    }

    private var thumb: some View {
        Circle()
            .fill(SkyColor.onLive)
            .frame(width: 48, height: 48)
            .overlay {
                if let icon = icon {
                    // The thumb doesn't grow with the text, so its icon doesn't either.
                    Image(systemName: icon)
                        .font(.system(size: 20, weight: .semibold))
                        .foregroundColor(iconColor)
                }
            }
    }
}
#endif
