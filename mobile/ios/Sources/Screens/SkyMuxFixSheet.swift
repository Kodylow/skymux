#if canImport(SwiftUI)
import SwiftUI

/// Names what slows the internet down, and offers to keep what helped.
struct SkyMuxFixSheet: View {
    /// What to do on the home screen once this sheet is gone.
    enum Next {
        case keep(SkyMuxCheckup.Fix)
        case getBoost
    }

    @ObservedObject var model: SkyMuxCompanionViewModel
    @ObservedObject var checkup: SkyMuxCheckupModel
    /// Closes the sheet.
    let onClose: (Next?) -> Void
    @Environment(\.scenePhase) private var scenePhase

    var body: some View {
        SkyMuxSheet(title: "Fix slow internet", onClose: { onClose(nil) }) {
            switch checkup.state {
            case .idle:
                sentence("Finds out what slows you down: the Wi‑Fi, the router, the provider or something else. Then SkyMux tries a fix and shows whether it helped. It takes about half a minute and uses up to 60 MB.")
                muted("iPhone may ask whether SkyMux can find devices on your local network. SkyMux only talks to your router, to tell the Wi‑Fi from the line behind it.")
                start("Find the cause")
            case .left:
                sentence("The check stopped because you left this screen. Start again, and keep SkyMux open.")
                start("Check again")
            case .failed:
                sentence("The check didn't finish. Try again.")
                start("Check again")
            case .checking(let step):
                HStack(spacing: 12) {
                    ProgressView().accessibilityHidden(true)
                    sentence(step)
                }
                muted("This takes about half a minute, or longer on slow Wi‑Fi. Keep this screen open.")
                Button("Stop") { checkup.stop() }
                    .buttonStyle(SkyMuxButtonStyle(isMain: false))
            case .done(let found, let before, let isRouterHidden):
                result(found, before: before, isRouterHidden: isRouterHidden)
            }
            if model.state == .boost && !isChecking {
                SkyMuxSpeedCheckRow(model: model)
            }
        }
        // Not on `.inactive`: iOS passes through it for its own question.
        .onChange(of: scenePhase) { if $0 == .background { checkup.leaveScreen() } }
        .onChange(of: checkup.state) { SkyMuxFeedback.checkupChanged(to: $0) }
        .onDisappear { checkup.stop() }
    }

    private var isChecking: Bool {
        if case .checking = checkup.state { return true }
        return false
    }

    @ViewBuilder
    private func result(_ found: SkyMuxCheckup, before: Double?, isRouterHidden: Bool) -> some View {
        if let summary = found.summary { sentence(summary) }
        ForEach(Array(found.findings.enumerated()), id: \.offset) { _, part in
            VStack(alignment: .leading, spacing: 8) {
                heading(part.title)
                muted(part.explanation)
                sentence(part.you)
            }
            .modifier(SkyMuxCard())
        }
        if let verdict = found.verdict {
            VStack(alignment: .leading, spacing: 8) {
                heading(verdict)
                if let without = found.pageWithout, let with = found.pageWith {
                    muted("Without: \(SkyMuxCheckup.seconds(without)). With: \(SkyMuxCheckup.seconds(with)).")
                }
                if let before = before, let now = found.pageWithout {
                    muted("Last check: \(SkyMuxCheckup.seconds(before)) without SkyMux. Now: \(SkyMuxCheckup.seconds(now)).")
                }
            }
            .modifier(SkyMuxCard())
        }
        if found.tried == .fastNames && found.isBetter {
            nameServerSteps
        }
        if isRouterHidden {
            muted("SkyMux couldn't reach your router, so it can't tell the Wi‑Fi from the line behind it. To allow that, open Settings › Privacy & Security › Local Network and turn on SkyMux.")
        }
        numbers(found)
        actions(found)
    }

    /// iOS doesn't tell apps whether another one looks websites up, so SkyMux leaves this to the person.
    private var nameServerSteps: some View {
        VStack(alignment: .leading, spacing: 8) {
            heading("Keep the faster lookup")
            sentence("Open Settings › Wi‑Fi and tap the ⓘ beside this network. Under Configure DNS, choose Manual and leave only 1.1.1.1.")
            muted("Cloudflare can then see which sites you open, and filters in your router are skipped. If a sign-in page doesn't open, switch back to Automatic.")
        }
        .modifier(SkyMuxCard())
    }

    private func numbers(_ found: SkyMuxCheckup) -> some View {
        DisclosureGroup {
            VStack(alignment: .leading, spacing: 12) {
                number("Delay to the router", found.wifiMs, "%.0f ms")
                number("Delay to the internet", found.internetMs, "%.0f ms")
                number("Delay when busy", found.busyMs, "%.0f ms")
                number("Download", found.downloadMbps, "%.1f Mbps")
                number("Upload", found.uploadMbps, "%.1f Mbps")
            }
            .padding(.top, 12)
        } label: {
            Text("Numbers").foregroundColor(SkyColor.ink)
        }
        .modifier(SkyMuxCard())
    }

    @ViewBuilder
    private func actions(_ found: SkyMuxCheckup) -> some View {
        if let fix = model.offeredFix {
            Button(Self.label(fix)) { onClose(.keep(fix)) }
                .buttonStyle(SkyMuxButtonStyle(isMain: true))
            start("Check again", isMain: false)
        } else if found.boostMayHelp && model.savedConfig == nil {
            muted("Boost may help with this. SkyMux couldn't try it here.")
            Button("Get Boost") { onClose(.getBoost) }
                .buttonStyle(SkyMuxButtonStyle(isMain: true))
            start("Check again", isMain: false)
        } else {
            start("Check again")
        }
    }

    private static func label(_ fix: SkyMuxCheckup.Fix) -> String {
        switch fix {
        case .turnOnBoost: return "Turn on Boost"
        case .turnOffBoost: return "Turn off Boost"
        case .turnOn, .fastNames: return "Turn on SkyMux"
        }
    }

    private func start(_ title: String, isMain: Bool = true) -> some View {
        Button(title) { model.findCause() }
            .buttonStyle(SkyMuxButtonStyle(isMain: isMain))
            // With the speed check at the same time, each would slow the other down.
            .disabled(model.isCheckingSpeed)
            .opacity(model.isCheckingSpeed ? 0.45 : 1)
    }

    private func heading(_ text: String) -> some View {
        sentence(text)
            .font(.body.weight(.semibold))
            .accessibilityAddTraits(.isHeader)
    }

    private func muted(_ text: String) -> some View {
        sentence(text)
            .font(.subheadline)
            .foregroundColor(SkyColor.inkMuted)
    }

    private func sentence(_ text: String) -> some View {
        Text(text).fixedSize(horizontal: false, vertical: true)
    }

    private func number(_ title: String, _ value: Double?, _ format: String) -> some View {
        SkyMuxValueLine(title: title, value: value.map { String(format: format, $0) } ?? "Not measured")
    }
}

/// Compares this connection with and without SkyMux, without looking for causes.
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
#endif
