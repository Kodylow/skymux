#if canImport(SwiftUI)
import SwiftUI

/// The main screen: one switch, one state, one sentence.
public struct SkyMuxHomeView: View {
    @ObservedObject private var model: SkyMuxCompanionViewModel
    @Environment(\.scenePhase) private var scenePhase
    @Environment(\.openURL) private var openURL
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
                    if let summary = model.lastTripSummary {
                        Text(summary)
                            .font(.subheadline)
                            .foregroundColor(SkyColor.inkMuted)
                            .multilineTextAlignment(.center)
                    }
                    stateAction
                }
                .padding(.vertical, 32)
                VStack(spacing: 12) {
                    if model.asksToShare {
                        shareQuestion
                    }
                    if let checkup = model.checkup {
                        fixRow(checkup)
                    }
                    if model.state != .slow {
                        boostRow
                    }
                    if model.state == .boost && model.offersExpress {
                        expressRow
                    }
                    if model.savedPages.contains(where: { !$0.isPacked }) {
                        SkyMuxSavedPagesRow(model: model)
                    }
                    if let message = model.sentPagesMessage {
                        Text(message)
                            .font(.subheadline)
                            .foregroundColor(SkyColor.inkMuted)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    if model.offersPacking {
                        SkyMuxPackRow(model: model, isOpen: $isShowingPacking)
                    }
                    if model.state == .boost {
                        SkyMuxSpeedCheckRow(model: model)
                    }
                    SkyMuxDetailsRow(model: model)
                }
            }
            .padding(24)
            .frame(maxWidth: 480)
            .frame(maxWidth: .infinity)
        }
        .background(SkyColor.bg.ignoresSafeArea())
        .foregroundColor(SkyColor.ink)
        .tint(SkyColor.accent)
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

    private var isPolling: Bool {
        scenePhase == .active && model.isEngineRunning
    }

    private func poll() async {
        model.addReceivedPages()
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
        HStack {
            Text("SkyMux")
                .font(.title3.weight(.semibold))
                .accessibilityAddTraits(.isHeader)
            Spacer()
            Button {
                isShowingSettings = true
            } label: {
                Image(systemName: "slider.horizontal.3")
                    .font(.title3)
                    .frame(minWidth: 44, minHeight: 44)
            }
            .foregroundColor(SkyColor.ink)
            .accessibilityLabel("Settings")
        }
    }

    private var mainSwitch: some View {
        Toggle("SkyMux", isOn: Binding(get: { model.isSwitchOn }, set: { model.setOn($0) }))
            .toggleStyle(SkyMuxSwitchStyle(isWaiting: model.state.isWaiting))
    }

    private var stateText: some View {
        VStack(spacing: 8) {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                if let icon = stateIcon {
                    Image(systemName: icon)
                        .foregroundColor(stateColor)
                        .accessibilityHidden(true)
                }
                Text(model.state.title)
            }
            .font(.title.bold())
            Text(model.state.sentence)
                .font(.body)
                .foregroundColor(SkyColor.inkMuted)
        }
        .multilineTextAlignment(.center)
        .fixedSize(horizontal: false, vertical: true)
        .accessibilityElement(children: .combine)
    }

    private var stateIcon: String? {
        switch model.state {
        case .needsPermission: return "hand.raised.fill"
        case .failed: return "exclamationmark.triangle.fill"
        case .signIn, .slow, .reconnecting, .boostAway: return "wifi.exclamationmark"
        case .noInternet: return "wifi.slash"
        case .boost: return "bolt.fill"
        case .off, .connecting, .on: return nil
        }
    }

    private var stateColor: Color {
        switch model.state {
        case .failed: return SkyColor.danger
        case .needsPermission, .signIn, .noInternet, .slow, .reconnecting, .boostAway: return SkyColor.caution
        case .off, .connecting, .on, .boost: return SkyColor.accent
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
            Text(SkyMuxSharing.text)
                .font(.subheadline)
                .foregroundColor(SkyColor.inkMuted)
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
            SkyMuxRow(
                icon: "stethoscope", title: "Fix slow internet", subtitle: "Find the cause and try a fix"
            ) {
                Image(systemName: "chevron.right")
                    .foregroundColor(SkyColor.inkMuted)
                    .accessibilityHidden(true)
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
                subtitle: "A lighter copy you can also save for the flight. Your server can read it."
            ) {
                Image(systemName: "arrow.up.right")
                    .foregroundColor(SkyColor.inkMuted)
                    .accessibilityHidden(true)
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
                SkyMuxRow(icon: "bolt.fill", title: "Get Boost", subtitle: "Uses several connections at once") {
                    Image(systemName: "chevron.right")
                        .foregroundColor(SkyColor.inkMuted)
                        .accessibilityHidden(true)
                }
            }
            .buttonStyle(.plain)
        } else {
            Toggle(isOn: Binding(get: { model.isBoostOn }, set: { model.setBoost($0) })) {
                SkyMuxRowLabel(icon: "bolt.fill", title: "Boost", subtitle: model.savedConfig?.hostLabel)
            }
            .modifier(SkyMuxCard())
        }
    }
}

// MARK: - Saved pages

private struct SkyMuxSavedPagesRow: View {
    @ObservedObject var model: SkyMuxCompanionViewModel
    @State private var isOpen = false

    var body: some View {
        DisclosureGroup(isExpanded: $isOpen) {
            VStack(alignment: .leading, spacing: 12) {
                SkyMuxSavedPageList(model: model, pages: model.savedPages.filter { !$0.isPacked })
                Button("Send all to another device") { model.sendPages() }
                    .buttonStyle(SkyMuxButtonStyle(isMain: false))
            }
            .padding(.top, 12)
            .sheet(isPresented: Binding(get: { model.fileToSend != nil }, set: { if !$0 { model.fileToSend = nil } })) {
                if let file = model.fileToSend { SkyMuxSendPagesSheet(file: file) }
            }
        } label: {
            SkyMuxRowLabel(icon: "bookmark", title: "Saved pages", subtitle: "Open without internet")
                .foregroundColor(SkyColor.ink)
        }
        .modifier(SkyMuxCard())
    }
}

private struct SkyMuxPackRow: View {
    @ObservedObject var model: SkyMuxCompanionViewModel
    @Binding var isOpen: Bool

    private var subtitle: String {
        guard model.packList?.choices.isOn == true else { return "Pages that load themselves on good Wi‑Fi" }
        let count = model.savedPages.filter(\.isPacked).count
        return count == 1 ? "On · 1 page packed" : "On · \(count) pages packed"
    }

    var body: some View {
        Button {
            isOpen = true
        } label: {
            SkyMuxRow(icon: "suitcase", title: "Pack before a flight", subtitle: subtitle) {
                Image(systemName: "chevron.right")
                    .foregroundColor(SkyColor.inkMuted)
                    .accessibilityHidden(true)
            }
        }
        .buttonStyle(.plain)
        .sheet(isPresented: $isOpen) {
            SkyMuxPackSheet(model: model) { isOpen = false }
        }
    }
}

// MARK: - Speed check and details

private struct SkyMuxSpeedCheckRow: View {
    @ObservedObject var model: SkyMuxCompanionViewModel

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Button {
                model.checkSpeed()
            } label: {
                SkyMuxRowLabel(icon: "speedometer", title: model.isCheckingSpeed ? "Checking…" : "Speed check")
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            if let check = model.speedCheck {
                Text(check.headline)
                    .font(.body)
                    .fixedSize(horizontal: false, vertical: true)
                SkyMuxValueLine(title: "Without SkyMux", value: SkyMuxSpeedCheck.timeLabel(check.baselineDirect))
                SkyMuxValueLine(title: "With SkyMux", value: SkyMuxSpeedCheck.timeLabel(check.withSkyMux))
            } else if model.speedCheckFailed {
                Text("The check couldn't be completed. Try again in a moment.")
                    .font(.subheadline)
                    .foregroundColor(SkyColor.inkMuted)
            }
        }
        .modifier(SkyMuxCard())
    }
}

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

/// The 120 by 64 switch from the design system. VoiceOver sees an ordinary switch.
struct SkyMuxSwitchStyle: ToggleStyle {
    let isWaiting: Bool
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var isFaded = false

    func makeBody(configuration: Configuration) -> some View {
        Button {
            configuration.isOn.toggle()
        } label: {
            Capsule()
                .fill(configuration.isOn ? SkyColor.accent : SkyColor.controlLine)
                .opacity(isFaded ? 0.45 : 1)
                .frame(width: 120, height: 64)
                .overlay(
                    Circle()
                        .fill(configuration.isOn ? SkyColor.onAccent : SkyColor.surface)
                        .frame(width: 52, height: 52)
                        .padding(6),
                    alignment: configuration.isOn ? .trailing : .leading
                )
                .contentShape(Capsule())
        }
        .buttonStyle(.plain)
        .animation(reduceMotion ? nil : .spring(response: 0.3, dampingFraction: 0.85), value: configuration.isOn)
        .onAppear { updateFade(isWaiting) }
        .onChange(of: isWaiting) { updateFade($0) }
        .accessibilityRepresentation {
            Toggle(isOn: configuration.$isOn) { configuration.label }
        }
    }

    private func updateFade(_ waiting: Bool) {
        if waiting && !reduceMotion {
            withAnimation(.easeInOut(duration: 0.8).repeatForever(autoreverses: true)) { isFaded = true }
        } else {
            withAnimation(.easeOut(duration: 0.2)) { isFaded = false }
        }
    }
}
#endif
