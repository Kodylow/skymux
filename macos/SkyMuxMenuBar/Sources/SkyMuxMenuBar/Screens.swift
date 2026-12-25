import SkyMuxKit
import SwiftUI

struct RootView: View {
    @ObservedObject var model: AppModel

    var body: some View {
        Group {
            switch model.page {
            case .welcome: WelcomePage(model: model)
            case .main: MainPage(model: model)
            case .fix: FixPage(model: model)
            case .getBoost: GetBoostPage(model: model)
            case .passCode: PassCodePage(model: model)
            case .ownServer: OwnServerPage(model: model)
            case .details: DetailsPage(model: model)
            case .settings: SettingsPage(model: model)
            }
        }
        .padding(16)
        .frame(width: 320)
        .fixedSize(horizontal: false, vertical: true)
        .tint(SkyColor.accent)
        .background { shortcuts }
    }

    /// Shortcuts that work on every page.
    private var shortcuts: some View {
        Group {
            Button("Quit SkyMux") { NSApp.terminate(nil) }.keyboardShortcut("q")
            Button("Settings") { model.page = .settings }.keyboardShortcut(",")
        }
        .opacity(0)
        .accessibilityHidden(true)
    }
}

// MARK: - First launch

struct WelcomePage: View {
    @ObservedObject var model: AppModel

    var body: some View {
        VStack(spacing: 24) {
            VStack(spacing: 12) {
                WingShape().fill(SkyColor.accent).frame(width: 56, height: 56).accessibilityHidden(true)
                Text("Steadier \(wifi) on the plane").font(.title2.bold())
                Text("Join the cabin \(wifi), then turn SkyMux on. It's free, with no account.")
                    .foregroundStyle(.secondary)
            }
            HStack(spacing: 8) {
                Image(nsImage: WingMark.menuBarImage(.outline)).accessibilityHidden(true)
                Text("SkyMux lives in the menu bar, at the top of your screen.")
            }
            .font(.callout)
            Toggle("Open SkyMux when I log in", isOn: Binding(
                get: { model.opensAtLogin }, set: model.setOpensAtLogin
            ))
            VStack(spacing: 8) {
                Button("Turn on SkyMux") {
                    model.finishWelcome()
                    model.turnOn()
                }
                .buttonStyle(MainButtonStyle())
                .keyboardShortcut(.defaultAction)
                Button("Not now") { model.finishWelcome() }.buttonStyle(TextButtonStyle())
            }
        }
        .multilineTextAlignment(.center)
        .fixedSize(horizontal: false, vertical: true)
        .padding(.top, 16)
    }
}

// MARK: - Main

struct MainPage: View {
    @ObservedObject var model: AppModel

    var body: some View {
        VStack(spacing: 24) {
            header
            VStack(spacing: 16) {
                MainSwitch(isOn: model.state.isSwitchOn, isWaiting: model.state.isWaiting, action: model.toggle)
                    .keyboardShortcut(.defaultAction)
                VStack(spacing: 4) {
                    Text(model.state.title).font(.title2.bold())
                    Text(model.state.sentence)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
                .multilineTextAlignment(.center)
                .accessibilityElement(children: .combine)
                if model.state == .off, let summary = model.lastTrip?.summary(now: Date()) {
                    Text(summary)
                        .font(.callout).foregroundStyle(.secondary)
                        .multilineTextAlignment(.center)
                        .fixedSize(horizontal: false, vertical: true)
                }
                if offersBoost {
                    Button("Try Boost") { model.setBoost(true) }.buttonStyle(MainButtonStyle())
                }
                if model.state == .signIn {
                    Button("Open sign-in page", action: model.openSignInPage).buttonStyle(MainButtonStyle())
                }
                if case .failed = model.state {
                    Button("Try again", action: model.turnOn).buttonStyle(MainButtonStyle())
                }
            }
            if let notice = model.notice { message(notice) }
            if model.asksToShare { shareQuestion }
            rows
        }
    }

    private var offersBoost: Bool { model.state == .slow }

    private var shareQuestion: some View {
        MessageView(text: "Help make SkyMux faster for everyone? \(sharingText)", tone: .accent) {
            Button("Help") { model.chooseSharing(true) }
            Button("No thanks") { model.chooseSharing(false) }
        }
        .buttonStyle(TextButtonStyle())
    }

    private var header: some View {
        HStack(spacing: 8) {
            WingShape().fill(.primary).frame(width: 18, height: 18).accessibilityHidden(true)
            Text("SkyMux").font(.headline)
            Spacer()
            Button { model.page = .settings } label: {
                Image(systemName: "slider.horizontal.3")
                    .frame(width: 28, height: 28)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Settings")
            .help("Settings")
        }
    }

    private var rows: some View {
        VStack(spacing: 0) {
            fixRow
            if !offersBoost { boostRow }
            if model.offersExpress { expressRow }
            if model.offersSavedPages { savedPagesRow }
            speedCheckRow
            RowButton(icon: "list.bullet", title: "Details", action: { model.page = .details }) { Chevron() }
        }
        .padding(.horizontal, -8)
    }

    private var fixRow: some View {
        RowButton(icon: "stethoscope", title: "Fix slow internet", detail: fixDetail) {
            model.page = .fix
        } trailing: { Chevron() }
    }

    /// Only while there is news, because the page has to fit a small laptop screen.
    private var fixDetail: String? {
        if case .checking = model.checkup { return "Checking…" }
        return nil
    }

    @ViewBuilder private var boostRow: some View {
        if let server = model.boostServer {
            HStack {
                RowLabel(
                    icon: "bolt.fill", title: "Boost",
                    detail: model.pass?.timeLeft(now: Date()) ?? server.host
                )
                .accessibilityHidden(true)
                Spacer(minLength: 8)
                Toggle("Boost", isOn: Binding(get: { model.isBoostOn }, set: model.setBoost))
                    .labelsHidden()
                    .toggleStyle(.switch)
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 8)
        } else {
            RowButton(
                icon: "bolt.fill", title: "Get Boost", detail: "For slow \(wifi)",
                action: { model.page = .getBoost }
            ) { Chevron() }
        }
    }

    private var expressRow: some View {
        RowButton(
            icon: "hare", title: "Open a page in Express",
            detail: "A small copy of the page, and the text of stories it links to. Your Boost server can read them.",
            action: model.openExpress
        ) { Image(systemName: "arrow.up.right").foregroundStyle(.secondary).accessibilityHidden(true) }
        .accessibilityHint("Opens in your browser")
    }

    private var savedPagesRow: some View {
        RowButton(icon: "bookmark", title: "Saved pages", detail: "Open without internet.", action: model.openExpress) {
            Image(systemName: "arrow.up.right").foregroundStyle(.secondary).accessibilityHidden(true)
        }
        .accessibilityHint("Opens in your browser")
    }

    private var speedCheckRow: some View {
        RowButton(icon: "speedometer", title: "Speed check", detail: speedCheckDetail) {
            Task { await model.runSpeedCheck() }
        } trailing: {
            if model.speedCheck == .checking {
                ProgressView().controlSize(.small).accessibilityHidden(true)
            }
        }
    }

    private var speedCheckDetail: String? {
        switch model.speedCheck {
        case .idle: return nil
        case .needsSkyMux: return "Turn SkyMux on first, to compare."
        case .checking: return "Checking…"
        case .failed: return "The check couldn't be completed. Try again."
        case .done(let result):
            return "\(result.sentence)\nWithout: \(result.withoutMs) ms. With: \(result.withMs) ms."
        }
    }

    @ViewBuilder private func message(_ notice: Notice) -> some View {
        MessageView(text: notice.text, tone: notice.tone) {
            switch notice {
            case .passEnded:
                Button("Get another") { model.page = .getBoost }
                Button("Continue without Boost", action: model.continueWithoutBoost)
            case .restoreFailed:
                Button("Try again", action: model.restoreNetworkSettings)
            case .noPaymentYet:
                Button("Get Boost") { model.page = .getBoost }
            case .boostReady, .onPlane:
                Button("Turn on", action: model.turnOn)
            case .expressNeedsBoost:
                Button("Turn on Boost", action: model.turnOnBoost)
            case .boostUnavailable, .waitingForPayment, .settingsRestored, .expressNotOffered, .expressNeedsLink:
                Button("OK") { model.notice = nil }
            }
        }
        .buttonStyle(TextButtonStyle())
    }
}

// MARK: - Boost

struct GetBoostPage: View {
    @ObservedObject var model: AppModel

    var body: some View {
        SubPage(title: "Get Boost", back: { model.page = .main }) {
            Text("Sends your traffic over several connections at once. It helps most on slow satellite \(wifi).")
                .fixedSize(horizontal: false, vertical: true)
            VStack(spacing: 8) {
                Button("Flight Pass · $4.99", action: model.buyPass)
                    .buttonStyle(MainButtonStyle())
                    .keyboardShortcut(.defaultAction)
                Button("Monthly · $14.99", action: model.buyPass)
                    .buttonStyle(QuietButtonStyle())
                Button("Use your own server, free") { model.page = .ownServer }
                    .buttonStyle(QuietButtonStyle())
                if let previous = model.previousServer {
                    Button("Switch back to \(previous.name)", action: model.usePreviousServer)
                        .buttonStyle(QuietButtonStyle())
                }
            }
            SetupProblem(model: model)
            Text("A Flight Pass lasts 24 hours. No account. No email.")
                .font(.callout).foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            Button("I have a pass code") { model.page = .passCode }.buttonStyle(TextButtonStyle())
        }
    }
}

struct PassCodePage: View {
    @ObservedObject var model: AppModel
    @FocusState private var isFocused: Bool

    var body: some View {
        SubPage(title: "Enter your pass code", back: { model.page = .getBoost }) {
            HStack(alignment: .bottom, spacing: 8) {
                LabeledField(label: "Pass code", prompt: "SKYMUX-…", text: $model.passCodeDraft, isCode: true)
                    .focused($isFocused)
                PasteButton(model: model)
            }
            SetupProblem(model: model)
            Button(model.isSettingUp ? "Checking…" : "Use this pass") {
                Task { await model.submitPassCode() }
            }
            .buttonStyle(MainButtonStyle())
            .keyboardShortcut(.defaultAction)
            .allowsHitTesting(!model.isSettingUp)
        }
        .onAppear {
            model.fillInSavedPassCode()
            isFocused = true
        }
    }
}

struct OwnServerPage: View {
    @ObservedObject var model: AppModel
    @FocusState private var focus: Field?
    private enum Field { case server, code }

    var body: some View {
        SubPage(title: "Connect your server", back: { model.page = .getBoost }) {
            Text("Run `skymux pair` on your server. It prints a 6-digit code.")
                .fixedSize(horizontal: false, vertical: true)
            LabeledField(label: "Server address", prompt: "relay.example.com", text: $model.serverDraft)
                .focused($focus, equals: .server)
            HStack(alignment: .bottom, spacing: 8) {
                LabeledField(label: "6-digit code", prompt: "000-000", text: $model.codeDraft, isCode: true)
                    .focused($focus, equals: .code)
                PasteButton(model: model)
            }
            SetupProblem(model: model)
            Button(model.isSettingUp ? "Connecting…" : "Connect") {
                Task { await model.connectOwnServer() }
            }
            .buttonStyle(MainButtonStyle())
            .keyboardShortcut(.defaultAction)
            .allowsHitTesting(!model.isSettingUp)
        }
        .onAppear { focus = model.serverDraft.isEmpty ? .server : .code }
    }
}

private struct PasteButton: View {
    let model: AppModel

    var body: some View {
        Button("Paste", action: model.pasteSetup)
            .buttonStyle(TextButtonStyle())
            .padding(.bottom, 2)
    }
}

private struct SetupProblem: View {
    @ObservedObject var model: AppModel

    var body: some View {
        if let problem = model.setupProblem {
            MessageView(text: problem, tone: .danger) {}
        }
    }
}

// MARK: - Details and settings

struct DetailsPage: View {
    @ObservedObject var model: AppModel

    var body: some View {
        SubPage(title: "Details", back: { model.page = .main }) {
            if let status = model.session.status, model.session.isActive {
                VStack(spacing: 12) {
                    row("Connections", "\(status.liveConnections) of \(status.targetConnections)")
                    row("Delay", String(format: "%.0f ms", status.delayMs))
                    row("Backup connection answered first", "\(status.backupFirst)")
                    row("Stuck connections replaced", "\(status.replaced)")
                }
            } else {
                Text("Turn SkyMux on to see how the connection is doing.").foregroundStyle(.secondary)
            }
            if case .failed = model.state, let error = model.helper.lastError {
                Text(error).font(.callout.monospaced()).textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)
            }
            Button("Report a problem") { Task { await model.saveReport() } }.buttonStyle(QuietButtonStyle())
        }
    }

    private func row(_ name: String, _ value: String) -> some View {
        HStack {
            Text(name)
            Spacer()
            Text(value).monospacedDigit().foregroundStyle(.secondary)
        }
        .accessibilityElement(children: .combine)
    }
}

/// Said where people are asked and beside the switch.
private let sharingText = "While you browse with Boost, SkyMux compares two ways of sending and tells the server which was faster, and roughly how fast your network is. After a check of a slow connection, it also tells the server what was slow and whether a fix helped. Never which sites you visit or where you are."

struct SettingsPage: View {
    @ObservedObject var model: AppModel
    @State private var didCopy = false

    var body: some View {
        SubPage(title: "Settings", back: { model.page = .main }) {
            VStack(alignment: .leading, spacing: 4) {
                Toggle("Open SkyMux when I log in", isOn: Binding(
                    get: { model.opensAtLogin }, set: model.setOpensAtLogin
                ))
                if model.loginNeedsApproval {
                    Button("Allow it in System Settings", action: model.openLoginItemSettings)
                        .buttonStyle(TextButtonStyle())
                }
            }
            Toggle("Tell me when I'm on plane \(wifi)", isOn: $model.offersOnFlights)
                .help("Each time your Mac joins \(wifi) while SkyMux is off, it asks five airline pages whether this is a flight.")
            VStack(alignment: .leading, spacing: 4) {
                Toggle("Help make SkyMux faster", isOn: Binding(
                    get: { model.sharesLearning == true }, set: model.chooseSharing
                ))
                Text(sharingText)
                    .font(.callout).foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            Button("Add SkyMux to Chrome or Edge", action: model.openExtensionPage)
                .buttonStyle(TextButtonStyle())
                .help("Shows how to install the extension, which shows pages sooner on slow \(wifi)")
            if let server = model.boostServer { boost(server) }
            DisclosureGroup("Advanced") {
                VStack(alignment: .leading, spacing: 8) {
                    if model.boostServer != nil {
                        Toggle("Use Boost for nearby sites too", isOn: $model.alwaysRelay)
                        Text("Sites closer to you than the server open directly, because that is faster. SkyMux tries most sites directly to find those, so any site may see your Mac's internet address, and the \(wifi) can see which sites you open. Turn this on to send them through Boost. Applies the next time you turn SkyMux on.")
                            .font(.callout).foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    Toggle("Faster website lookup", isOn: $model.fastNames)
                    Text("\(fastNamesText) Applies the next time you turn SkyMux on.")
                        .font(.callout).foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                    Toggle("Use SkyMux for this Mac's traffic", isOn: $model.managesNetworkSettings)
                    if !model.managesNetworkSettings {
                        Text("Set each app's proxy yourself. SOCKS5 127.0.0.1:\(port(model.helper.ports.socks)), HTTP 127.0.0.1:\(port(model.helper.ports.http)). Applies the next time you turn SkyMux on.")
                            .font(.callout).foregroundStyle(.secondary).textSelection(.enabled)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    Button("Restore my network settings", action: model.restoreNetworkSettings)
                        .buttonStyle(TextButtonStyle())
                        .help("Turns SkyMux off and puts your own proxy settings back")
                }
                .padding(.top, 8)
                .frame(maxWidth: .infinity, alignment: .leading)
            }
            Divider()
            HStack {
                Button("Quit SkyMux") { NSApp.terminate(nil) }.buttonStyle(TextButtonStyle())
                Spacer()
                Text("Version \(AppModel.version)").font(.callout).foregroundStyle(.secondary)
            }
        }
    }

    /// Without the thousands separator that SwiftUI adds to numbers.
    private func port(_ number: UInt16) -> String { String(number) }

    @ViewBuilder private func boost(_ server: BoostServer) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text("Boost").font(.headline)
            Text(server.kind == .pass
                 ? "Pass · \(model.pass?.timeLeft(now: Date()) ?? "Active")"
                 : "Your own server · \(server.host)")
                .foregroundStyle(.secondary)
            HStack(spacing: 16) {
                if let code = model.passCode {
                    Button(didCopy ? "Copied" : "Copy pass code") {
                        NSPasteboard.general.clearContents()
                        NSPasteboard.general.setString(code, forType: .string)
                        didCopy = true
                    }
                    .buttonStyle(TextButtonStyle())
                    .help("Keep a copy. It is the only way to use this pass on another device.")
                }
                Button(server.kind == .pass ? "Use another server" : "Remove") {
                    if server.kind == .pass { model.page = .getBoost } else { model.forgetBoost() }
                }
                .buttonStyle(TextButtonStyle(color: server.kind == .pass ? SkyColor.accent : SkyColor.danger))
            }
            if let previous = model.previousServer {
                Button("Switch back to \(previous.name)", action: model.usePreviousServer)
                    .buttonStyle(TextButtonStyle())
            }
        }
    }
}
